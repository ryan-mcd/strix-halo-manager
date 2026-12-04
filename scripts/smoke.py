#!/usr/bin/env python3
"""Exercise the real demo HTTP API over loopback with an isolated state directory."""
import concurrent.futures
import copy
import http.cookiejar
import json
import os
from pathlib import Path
import secrets
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request

ROOT = Path(__file__).resolve().parents[1]


def request(base, client, path, data=None, key=None, origin=True):
    headers = {}
    if data is not None:
        headers['Content-Type'] = 'application/json'
        if origin:
            headers['Origin'] = base
        data = json.dumps(data).encode()
    if key is not None:
        headers['Idempotency-Key'] = key
    action = urllib.request.Request(base + path, data=data, headers=headers)
    try:
        reply = client.open(action, timeout=5)
    except urllib.error.HTTPError as error:
        reply = error
    with reply:
        payload = reply.read()
        if 'application/json' in reply.headers.get('Content-Type', ''):
            payload = json.loads(payload)
        return reply.status, payload, reply.headers


def body(reply, code):
    assert reply[0] == code, (code, reply[:2])
    return reply[1]


def expect_error(reply, status, code):
    assert body(reply, status)['error'] == code, reply[:2]


def new_client():
    return urllib.request.build_opener(urllib.request.ProxyHandler({}),
                                       urllib.request.HTTPCookieProcessor(http.cookiejar.CookieJar()))


def acceptance(binary, root):
    with socket.socket() as local:
        local.bind(('127.0.0.1', 0))
        port = local.getsockname()[1]
    base = f'http://127.0.0.1:{port}'
    state_dir = root / 'state'
    environment = dict(os.environ, STRIX_LISTEN=f'127.0.0.1:{port}', STRIX_ORIGIN=base, STRIX_STATE=str(state_dir))
    for role in ('operator', 'viewer'):
        path = root / role
        path.write_text(secrets.token_hex(32))
        path.chmod(0o600)
        environment['STRIX_' + role.upper() + '_FILE'] = str(path)

    operator, viewer = new_client(), new_client()

    def api(path, data=None, key=None, **kwargs):
        return request(base, operator, '/api/v1/' + path, data, key, **kwargs)

    def status():
        return body(api('status'), 200)

    def login(role, client):
        response = request(base, client, '/api/v1/login', {'token': (root / role).read_text()})
        assert body(response, 200)['role'] == role
        assert all(field in response[2]['Set-Cookie'] for field in ('HttpOnly', 'SameSite=Strict', 'Max-Age='))

    def start():
        process = subprocess.Popen([binary, '--demo'], env=environment)
        try:
            for _ in range(150):
                if process.poll() is not None:
                    raise RuntimeError('fixture server exited')
                try:
                    if request(base, operator, '/healthz')[0] == 204:
                        return process
                except urllib.error.URLError:
                    pass
                time.sleep(0.04)
            raise RuntimeError('fixture server did not answer')
        except BaseException:
            stop(process)
            raise

    def stop(process):
        process.terminate()
        process.wait(5)

    def job(action, key=None, **args):
        return body(api('jobs', {'action': action, **args}, key or secrets.token_hex(16)), 202)['job_id']

    def done(identifier, phase='succeeded'):
        for _ in range(200):
            result = next(entry for entry in status()['jobs'] if entry['id'] == identifier)
            if result['phase'] in ('succeeded', 'failed', 'cancelled'):
                assert result['phase'] == phase, result
                return result
            time.sleep(0.03)
        raise AssertionError(f'job {identifier} timed out')

    def profile(identifier, model, runtime, alias=None):
        return {'id': identifier, 'schema': 1, 'alias': alias or identifier, 'model': model['reference'],
                'runtime': runtime['reference'], 'settings': {k: p['default'] for k, p in runtime['parameters'].items()}}

    process = start()
    try:
        subprocess.run([binary, 'healthcheck'], env=environment, check=True)
        response = request(base, operator, '/')
        assert response[0] == 200 and b'Strix Manager' in response[1] and "frame-ancestors 'none'" in response[2]['Content-Security-Policy']
        expect_error(api('status'), 401, 'sign_in_required')
        login('viewer', viewer)
        login('operator', operator)
        expect_error(request(base, viewer, '/api/v1/jobs', {'action': 'stop'}, 'viewer-test'), 403, 'operator_required')
        expect_error(api('jobs', {'action': 'stop'}, 'csrf-test', origin=False), 403, 'origin_mismatch')
        data = body(api('catalog'), 200)
        model, runtime = data['models'][0], data['runtimes'][0]['manifest']
        unsafe = copy.deepcopy(model)
        unsafe['files'][0]['path'] = '../operator'
        expect_error(api('models', unsafe), 422, 'invalid_artifact_manifest')
        unsafe['files'][0]['path'] = 'model.bin'
        unsafe['files'][0]['bytes'] = 161 * 1024 ** 3
        expect_error(api('models', unsafe), 422, 'invalid_artifact_manifest')

        done(job('import', model=model['reference'], key='verify-fixture'))
        repeated = job('import', model=model['reference'], key='verify-fixture')
        assert repeated == next(entry['id'] for entry in status()['jobs'] if entry['action']['action'] == 'import')
        expect_error(api('jobs', {'action': 'stop'}, 'verify-fixture'), 409, 'idempotency_conflict')
        first = profile('first', model, runtime)
        assert body(api('preview', first), 200)['estimate']['evidence'] == 'simulated'
        body(api('profiles', first), 201)
        done(job('stage', profile='first'))
        done(job('activate', profile='first'))
        assert status()['deployment']['active'] == 'first'

        extension_model = json.loads((ROOT / 'fixtures/extension-model.json').read_text())
        extension_runtime = json.loads((ROOT / 'fixtures/extension-runtime.json').read_text())
        body(api('models', extension_model), 201)
        body(api('runtimes', extension_runtime), 201)
        extension_preview = profile('second', extension_model, extension_runtime)
        assert body(api('preview', extension_preview), 200)['estimate']['target'] == 'cpu'
        assert extension_preview['settings']['workers'] == 1
        body(api('profiles', extension_preview), 201)
        done(job('import', model=extension_model['reference']))

        bad_runtime = copy.deepcopy(extension_runtime)
        bad_runtime['reference']['id'] = 'unapproved'
        bad_runtime['adapter'] = 'open_ai_v1'
        body(api('runtimes', bad_runtime), 201)
        body(api('profiles', profile('unapproved', model, bad_runtime)), 201)
        assert done(job('activate', profile='unapproved'), 'failed')['error'] == 'runtime_unapproved'
        bad_runtime['reference']['id'] = 'wrong-format'
        bad_runtime['formats'] = ['gguf']
        body(api('runtimes', bad_runtime), 201)
        expect_error(api('preview', profile('wrong-format', model, bad_runtime)), 422, 'unsupported_format')

        with concurrent.futures.ThreadPoolExecutor(max_workers=2) as executor:
            def switch(target):
                client = new_client()
                login('operator', client)
                return body(request(base, client, '/api/v1/jobs', {'action':'activate', 'profile':target},
                                    secrets.token_hex(16)), 202)['job_id'], target
            switches = list(executor.map(switch, ('first', 'second')))
        for identifier, _ in switches:
            done(identifier)
        expected = max(switches)[1]
        assert status()['deployment']['active'] == expected

        body(api('profiles', profile('fails', model, runtime, 'fixture-failure')), 201)
        rejected_switch = job('activate', profile='fails')
        assert done(rejected_switch, 'failed')['error'] == 'host_load_failed'
        after = status()['deployment']
        assert after['active'] == after['last_good'] == expected
        log_path = f'/api/v1/jobs/{rejected_switch}/log'
        expect_error(request(base, new_client(), log_path), 401, 'sign_in_required')
        logged = body(request(base, viewer, log_path), 200)
        assert logged['job']['id'] == rejected_switch
        assert [item['event'] for item in logged['events']] == [
            'queued', 'preparing', 'draining', 'loading', 'host_load_failed',
            'restoring_previous_profile', 'loading', 'readiness', 'previous_profile_restored', 'failed',
        ]
        assert all(set(event) == {'timestamp', 'role', 'event'} for event in logged['events'])
        expect_error(api('jobs/0/log'), 404, 'job_not_found')
        done(job('benchmark'))
        record = status()['benchmarks'][0]
        assert record['simulated'] and record['energy']['joules'] == 500.0
        assert record['energy']['joules_per_output_token'] == 5.0
        assert abs(record['energy']['watt_hours'] - .139) < .001
        metrics = body(request(base, operator, '/metrics'), 200)
        assert b'strix_console_sample_age_seconds' in metrics and b'strix_soc_power_watts' not in metrics

        alternate = 'first' if expected == 'second' else 'second'
        switching = job('activate', profile=alternate)
        pending = job('import', model=model['reference'])
        body(api(f'jobs/{pending}/cancel', {}), 204)
        done(pending, 'cancelled')
        done(switching)
        running_import = job('import', model=model['reference'])
        for _ in range(100):
            observed = next(item for item in status()['jobs'] if item['id'] == running_import)
            if observed['phase'] == 'fetching':
                break
            time.sleep(.01)
        assert observed['phase'] == 'fetching'
        expect_error(request(base, viewer, f'/api/v1/jobs/{running_import}/cancel', {}), 403, 'operator_required')
        body(api(f'jobs/{running_import}/cancel', {}), 204)
        done(running_import, 'cancelled')
        body(api(f'jobs/{running_import}/cancel', {}), 204)
        assert [entry['event'] for entry in body(api(f'jobs/{running_import}/log'), 200)['events']] == [
            'queued', 'fetching', 'cancellation_requested', 'cancelled',
        ]
        done(job('import', model=model['reference']))
        expected = alternate
        done(job('stop'))
        assert status()['deployment']['active'] is None
        subprocess.run([binary, 'backup', str(state_dir / 'console.sqlite'), str(root / 'backup.sqlite')], check=True)
    finally:
        stop(process)

    process = start()
    try:
        login('operator', operator)
        assert status()['deployment']['last_good'] == expected
        assert status()['benchmarks'][0]['simulated']
        assert not status()['deployment']['active']
    finally:
        stop(process)


if __name__ == '__main__':
    executable = str(Path(sys.argv[1] if len(sys.argv) > 1 else 'target/debug/strix-manager').resolve())
    with tempfile.TemporaryDirectory(prefix='strix-acceptance-') as directory:
        acceptance(executable, Path(directory))
    print('PASS: authenticated HTTP, verified import, queued and active cancellation, manifest extension, switch serialization, rollback logs, benchmark, backup and restart')
