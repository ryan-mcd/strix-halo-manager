#!/usr/bin/env python3
"""Qualify a precommissioned, isolated Strix Halo deployment."""
import argparse
import datetime
import json
import os
from pathlib import Path
import re
import secrets
import stat
import subprocess
import time
import urllib.error
import urllib.request
from http.cookiejar import CookieJar


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        raise ValueError('qualification refuses redirects')


def input_file(name):
    with Path(os.environ[name]).open() as source:
        value = source.read(513).strip()
    if not 32 <= len(value) <= 512:
        raise ValueError('invalid fixture credential length')
    return value


def http(opener, origin, path, body=None, authorize=None, *, key=None, expected=200, extra_headers=None):
    headers = {}
    if body is not None:
        headers.update({'Content-Type':'application/json', 'Origin':origin})
    if authorize:
        headers['Authorization'] = 'Bearer ' + authorize
    if key:
        headers['Idempotency-Key'] = key
    headers.update(extra_headers or {})
    request = urllib.request.Request(origin + path, data=json.dumps(body).encode() if body is not None else None, headers=headers)
    try:
        try:
            response = opener.open(request, timeout=60)
        except urllib.error.HTTPError as error:
            response = error
        with response:
            status = response.status
            payload = response.read(2_000_001)
    except Exception as error:
        raise RuntimeError('qualification API request failed at ' + path) from error
    if len(payload) > 2_000_000 or status != expected:
        raise RuntimeError(f'qualification API returned HTTP {status} at {path}, expected {expected}')
    return json.loads(payload) if payload else None


def session(*, cookies=None, tls=None):
    if cookies is None:
        cookies = CookieJar()
    return urllib.request.build_opener(urllib.request.ProxyHandler({}),
                                      urllib.request.HTTPCookieProcessor(cookies),
                                      urllib.request.HTTPSHandler(context=tls), NoRedirect())


def verify_console_ingress(origin, viewer_token, *, tls=None):
    assert origin.startswith('https://') and not origin.endswith('/')
    cookies = CookieJar()
    opener = session(cookies=cookies, tls=tls)
    status_path = '/api/v1/status'
    asserted_identity = {'X-Forwarded-User': 'operator', 'X-Remote-User': 'operator'}
    anonymous = http(opener, origin, status_path, expected=401, extra_headers=asserted_identity)
    assert anonymous == {'error':'sign_in_required'}
    login = http(opener, origin, '/api/v1/login', {'token':viewer_token})
    assert login['role'] == 'viewer'
    [cookie] = [candidate for candidate in cookies if candidate.name == '__Host-strix']
    assert cookie.secure and cookie.path == '/' and not cookie.domain_specified
    assert cookie.has_nonstandard_attr('HttpOnly')
    assert cookie.get_nonstandard_attr('SameSite') == 'Strict'
    state = http(opener, origin, status_path)
    assert state['role'] == 'viewer' and not state['simulated']
    absent_profile = 'qualification-denial-' + secrets.token_hex(8)
    action = {'action':'stage', 'profile':absent_profile}
    denied = http(opener, origin, '/api/v1/jobs', action, expected=403,
                  key=secrets.token_hex(16), extra_headers=asserted_identity)
    assert denied == {'error':'operator_required'}
    csrf = http(opener, origin, '/api/v1/jobs', action, expected=403,
                key=secrets.token_hex(16), extra_headers={'Origin':'https://outside.invalid'})
    assert csrf == {'error':'origin_mismatch'}
    with opener.open(origin + '/api/v1/events', timeout=10) as events:
        assert events.headers.get_content_type() == 'text/event-stream'
        assert events.readline(256).strip() == b'event: changed'
        assert re.fullmatch(rb'data: [0-9]+\r?\n', events.readline(256))
    http(opener, origin, '/api/v1/logout', {}, expected=204)
    stale_cookie = {'Cookie':f'{cookie.name}={cookie.value}'}
    assert http(opener, origin, status_path, expected=401, extra_headers=stale_cookie) == {'error':'sign_in_required'}
    return state


def current_sample(state):
    assert not state['simulated']
    sample = state['history'][-1] if state['history'] else {}
    return sample if 0 <= state['now'] - sample.get('timestamp', 0) <= 30 else {}


def has_completion(answer):
    choices = answer.get('choices')
    if not isinstance(choices, list):
        return False
    for choice in choices:
        message = choice.get('message') if isinstance(choice, dict) else None
        content = message.get('content') if isinstance(message, dict) else None
        if isinstance(content, str) and content.strip():
            return True
    return False


def run_job(opener, origin, action, timeout):
    job = http(opener, origin, '/api/v1/jobs', action, key=secrets.token_hex(16), expected=202)['job_id']
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        state = http(opener, origin, '/api/v1/status')
        record = next((entry for entry in state['jobs'] if entry['id'] == job), {})
        phase = record.get('phase')
        if phase == 'succeeded':
            return job, state
        if phase in ('failed', 'cancelled'):
            raise RuntimeError(f"qualification job {job} ended {phase} ({record.get('error')})")
        time.sleep(2)
    raise RuntimeError(f'qualification job {job} exceeded its deadline')


def exercise_profile(origin, profile_path):
    profile = json.loads(profile_path.read_text())
    profile_id = profile['id']
    assert re.fullmatch('[a-z0-9][a-z0-9_-]{0,63}', profile_id)
    operator = session()
    login = http(operator, origin, '/api/v1/login', {'token':input_file('STRIX_QUALIFY_OPERATOR_FILE')})
    assert login['role'] == 'operator'
    state = http(operator, origin, '/api/v1/status')
    sample = current_sample(state)
    if not sample or sample.get('backend_status') not in ('ready', 'inactive'):
        raise RuntimeError('Wait for a fresh, verified or inactive backend sample')
    if sample.get('active_profile') not in (None, profile_id) and sample.get('gateway_available'):
        raise RuntimeError('Quiesce the isolated Bifrost service from the serving account before switching profiles')
    preview = http(operator, origin, '/api/v1/preview', profile)
    assert preview['approved']
    catalog = http(operator, origin, '/api/v1/catalog')
    model = next(item for item in catalog['models'] if item['reference'] == profile['model'])
    runtime = next(item['manifest'] for item in catalog['runtimes']
                   if item['approved'] and item['manifest']['reference'] == profile['runtime'])
    existing = next((item for item in catalog['profiles'] if item['id'] == profile_id), None)
    if existing is None:
        http(operator, origin, '/api/v1/profiles', profile, expected=201)
    elif existing != profile:
        raise RuntimeError('The stored profile differs from the approved qualification input')
    import_job, _ = run_job(operator, origin, {'action':'import', 'model':profile['model']}, 7250)
    stage_job, _ = run_job(operator, origin, {'action':'stage', 'profile':profile_id}, 1250)
    activate_job, _ = run_job(operator, origin, {'action':'activate', 'profile':profile_id}, 1600)
    for _ in range(60):
        state = http(operator, origin, '/api/v1/status')
        sample = current_sample(state)
        if sample.get('active_profile') == profile_id and sample.get('backend_status') == 'ready' and sample.get('gateway_available'):
            break
        time.sleep(2)
    else:
        raise RuntimeError('The activated profile and Bifrost did not become available together')
    benchmark_job, state = run_job(operator, origin, {'action':'benchmark'}, 165)
    benchmark = state['benchmarks'][0]
    assert benchmark['profile'] == profile_id and not benchmark['simulated']
    assert benchmark['runtime_image'] == runtime['image']
    assert benchmark['model_revision'] == f"{model['reference']['id']}@{model['reference']['revision']}"
    assert benchmark['artifact_digests'] == [file['digest'] for file in model['files']]
    assert benchmark['tokenizer'] == model['tokenizer'] and benchmark['context'] == profile['settings']['context']
    assert benchmark['output_tokens'] > 0 and benchmark['ttft_ms'] > 0
    return {'profile':profile_id, 'adapter':runtime['adapter'], 'runtime_image':runtime['image'],
            'jobs':{'import':import_job, 'stage':stage_job,
            'activate':activate_job, 'benchmark':benchmark_job}, 'benchmark':benchmark}


def checked_container_identity(container, runtime_dir, home, port='8090'):
    config, host = container['Config'], container['HostConfig']
    assert config['User'] == '65532:65532'
    assert host['ReadonlyRootfs'] and not host['Privileged'] and not host.get('Devices')
    assert 'EffectiveCaps' in container and not container['EffectiveCaps']
    no_new_privileges = [option for option in host.get('SecurityOpt', []) if option.startswith('no-new-privileges')]
    assert no_new_privileges in (['no-new-privileges'], ['no-new-privileges=true'])
    assert container.get('ProcessLabel'), 'the container SELinux process label is missing'
    mounts = {mount['Destination']:mount for mount in container['Mounts']}
    assert len(mounts) == len(container['Mounts']), 'duplicate container mount destinations'
    assert mounts.pop('/state')['RW']
    broker = mounts.pop('/host')
    catalog = mounts.pop('/catalog.json')
    assert not broker['RW'] and not catalog['RW']
    broker_dir = runtime_dir / 'strix-host'
    assert broker_dir.is_dir() and not broker_dir.is_symlink()
    assert Path(broker['Source']).resolve(strict=True) == broker_dir.resolve(strict=True)
    assert {entry.name for entry in broker_dir.iterdir()} == {'control.sock'}
    assert stat.S_ISSOCK((broker_dir / 'control.sock').lstat().st_mode)
    assert Path(catalog['Source']).resolve(strict=True) == (home / '.config/strix-manager/catalog.json').resolve(strict=True)
    assert all((destination == '/run/secrets' or destination.startswith('/run/secrets/')) and not mount['RW']
               for destination, mount in mounts.items())
    ports = host['PortBindings']
    assert ports == {'8090/tcp':[{'HostIp':'127.0.0.1', 'HostPort':port}]}
    return container['ImageDigest']


def container_identity():
    result = subprocess.check_output(['podman', 'inspect', 'strix-manager'], text=True)
    [container] = json.loads(result)
    return checked_container_identity(container, Path(os.environ['XDG_RUNTIME_DIR']), Path.home())


def main():
    if not __debug__:
        raise RuntimeError('Qualification requires Python assertions to be enabled')
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('commit')
    parser.add_argument('output', type=Path)
    parser.add_argument('--exercise', metavar='PROFILE_JSON', type=Path,
                        help='import, stage, activate and benchmark the exact approved profile')
    args = parser.parse_args()
    assert re.fullmatch(r'[0-9a-f]{40}', args.commit)
    assert subprocess.check_output(['getenforce'], text=True).strip() == 'Enforcing'
    assert any(re.search(r'^gfx_target_version 110501$', path.read_text(), re.MULTILINE)
               for path in Path('/sys/class/kfd/kfd/topology/nodes').glob('*/properties')), 'gfx1151 target not found'
    image = container_identity()
    expected = os.environ['STRIX_QUALIFIED_DIGEST']
    assert re.fullmatch(r'sha256:[0-9a-f]{64}', expected) and image == expected
    console = os.environ['STRIX_QUALIFY_ORIGIN']
    gateway = os.environ['STRIX_QUALIFY_GATEWAY']
    assert console.startswith('https://') and not console.endswith('/')
    assert gateway.startswith(('http://127.0.0.1:', 'https://')) and not gateway.endswith('/')
    exercised = exercise_profile(console, args.exercise) if args.exercise else None
    opener = session()
    state = verify_console_ingress(console, input_file('STRIX_QUALIFY_VIEWER_FILE'))
    assert current_sample(state).get('backend_status') == 'ready'
    assert current_sample(state).get('gateway_available')
    alias = state['active_profile']['alias']
    answer = http(opener, gateway, '/v1/chat/completions', {'model':'local/' + alias,
                  'messages':[{'role':'user','content':'Reply with OK.'}], 'max_tokens':8},
                  input_file('STRIX_QUALIFY_GATEWAY_KEY_FILE'))
    assert has_completion(answer), 'Bifrost did not return completion text'
    args.output.mkdir(parents=True, exist_ok=True)
    output = {'commit':args.commit, 'image_digest':image, 'gfx_target':'gfx1151', 'selinux':'Enforcing',
              'time_utc':datetime.datetime.now(datetime.timezone.utc).isoformat(), 'alias':alias,
              'active_profile':state['active_profile'],
              'verified':['console_https', 'console_isolation', 'viewer_login', 'viewer_mutation_denied',
                          'secure_viewer_cookie', 'csrf_denial', 'untrusted_identity_denied',
                          'console_sse', 'logout_revokes_session', 'backend_readiness',
                          'authenticated_bifrost_completion']}
    if exercised:
        output.update(profile=exercised)
        output['verified'].extend(['approved_import', 'profile_stage', 'profile_activation', 'live_benchmark'])
    filename = f"profile-{exercised['profile']}.json" if exercised else 'baseline.json'
    (args.output/filename).write_text(json.dumps(output,indent=2)+'\n')


if __name__ == '__main__':
    main()
