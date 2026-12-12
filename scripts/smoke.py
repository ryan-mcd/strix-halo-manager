#!/usr/bin/env python3
"""Exercise the real demo HTTP API over loopback with an isolated state directory."""
import concurrent.futures
import copy
import http.cookiejar
import json
import os
from pathlib import Path
import secrets
import shutil
import socket
import ssl
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request

ROOT = Path(__file__).resolve().parents[1]


def request(base, client, path, data=None, key=None, origin=True, token=None):
    headers = {}
    if data is not None:
        headers['Content-Type'] = 'application/json'
        if origin:
            headers['Origin'] = base
        data = json.dumps(data).encode()
    if key is not None:
        headers['Idempotency-Key'] = key
    if token is not None:
        headers['Authorization'] = 'Bearer ' + token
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


def new_client(ca_file=None):
    handlers = [urllib.request.ProxyHandler({}),
                urllib.request.HTTPCookieProcessor(http.cookiejar.CookieJar())]
    if ca_file is not None:
        # The loopback TLS fixture has an IP SAN but no authority key identifier.
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
        context.load_verify_locations(cafile=ca_file)
        handlers.append(urllib.request.HTTPSHandler(context=context))
    return urllib.request.build_opener(*handlers)


def write_tls_fixture_key(root, tls):
    key = root / 'server-key.pem'
    subprocess.run(['openssl', 'pkey', '-inform', 'DER', '-in', tls / 'server-key.der', '-out', key],
                   check=True, timeout=10)
    key.chmod(0o600)
    return key


def write_token(path):
    path.write_text(secrets.token_hex(32))
    path.chmod(0o600)
    return path


def loopback_address():
    with socket.socket() as local:
        local.bind(('127.0.0.1', 0))
        port = local.getsockname()[1]
    return f'127.0.0.1:{port}'


def start_server(binary, arguments, environment, ready):
    process = subprocess.Popen([binary, *arguments], env=environment)
    last_error = None
    try:
        for _ in range(150):
            if process.poll() is not None:
                raise RuntimeError('fixture server exited')
            try:
                if ready():
                    return process
            except urllib.error.URLError as error:
                last_error = error
            time.sleep(0.04)
        raise RuntimeError('fixture server did not answer') from last_error
    except BaseException:
        stop_server(process)
        raise


def stop_server(process):
    process.terminate()
    process.wait(5)


def controller_acceptance(binary, root, state_dir, console_env, expected_profile):
    address = loopback_address()
    base = f'http://{address}'
    path = '/internal/v1/status'
    credential = write_token(root / 'controller-token')
    token = credential.read_text()
    environment = dict(os.environ, STRIX_CONTROLLER_LISTEN=address, STRIX_STATE=str(state_dir),
                       STRIX_CONTROLLER_TOKEN_FILE=str(credential))
    for name in ('STRIX_ORIGIN', 'STRIX_OPERATOR_FILE', 'STRIX_VIEWER_FILE',
                 'STRIX_CONTROLLER_TLS_CERT', 'STRIX_CONTROLLER_TLS_KEY'):
        environment.pop(name, None)
    client = new_client()
    process = start_server(binary, ['controller', '--demo'], environment,
                           lambda: request(base, client, path)[0] == 401)
    try:
        body(request(base, client, path), 401)
        body(request(base, client, path, token=(root / 'viewer').read_text()), 401)
        response = request(base, client, path, token=token)
        status = body(response, 200)
        assert response[2]['Cache-Control'] == 'no-store'
        assert status['simulated'] and status['deployment']['last_good'] == expected_profile
        assert status['active_profile'] is None and status['benchmarks'][0]['simulated']
        assert 'role' not in status
        body(request(base, client, path, data={}, token=token), 405)
        body(request(base, client, '/api/v1/status', token=token), 404)

        duplicate_env = dict(console_env, STRIX_LISTEN='127.0.0.1:0',
                             STRIX_ORIGIN='http://127.0.0.1:0')
        duplicate = subprocess.run([binary, '--demo'], env=duplicate_env,
                                   capture_output=True, text=True, timeout=5)
        assert duplicate.returncode != 0 and 'state directory lock' in duplicate.stderr
    finally:
        stop_server(process)


def acceptance(binary, root):
    address = loopback_address()
    base = f'http://{address}'
    state_dir = root / 'state'
    environment = dict(os.environ, STRIX_LISTEN=address, STRIX_ORIGIN=base, STRIX_STATE=str(state_dir))
    for role in ('operator', 'viewer'):
        environment['STRIX_' + role.upper() + '_FILE'] = str(write_token(root / role))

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
        return start_server(binary, ['--demo'], environment,
                            lambda: request(base, operator, '/healthz')[0] == 204)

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
        assert body(request(base, viewer, '/api/v1/status'), 200)['role'] == 'viewer'
        expect_error(request(base, viewer, '/api/v1/jobs', {'action': 'stop'}, 'viewer-test'), 403, 'operator_required')
        expect_error(api('jobs', {'action': 'stop'}, 'csrf-test', origin=False), 403, 'origin_mismatch')
        preset = 'runtime-setup/strata-qwen4'
        image = {'image': 'localhost/strix-strata-qwen4@sha256:' + 'a' * 64}
        expect_error(request(base, viewer, '/api/v1/' + preset, image), 403, 'operator_required')
        expect_error(api(preset, {'image': 'localhost/strix-strata-qwen4:test'}), 422, 'invalid_provider_image')
        expect_error(api(preset, {'image': 'example.invalid/strix-strata:test'}), 422, 'provider_image_registry_unsupported')
        plan = body(api(preset, image), 200)
        assert plan['runtime']['image'] == image['image']
        assert plan['profile']['settings'] == {'context': 2048, 'memory_gib': 36, 'parallel': 1}
        future = body(api('runtime-setup/tuning', {'plan': plan, 'name': 'future-strata'}), 200)
        assert future['profile']['id'] == 'future-strata'
        assert future['profile']['settings']['context'] == 2048
        assert future['model'] == plan['model']
        expect_error(api('runtime-setup/tuning', {'plan': plan, 'base': plan['profile']}), 422, 'invalid_runtime_plan')
        assert body(api('runtime-setup/check', plan), 200) == {
            'runtime_configured': False, 'driver_approved': None, 'model_verified': False, 'profile_saved': False,
            'can_save': False, 'save_error': 'runtime_setup_unavailable',
        }
        expect_error(api('runtime-setup/save', plan), 422, 'runtime_setup_unavailable')
        changed_image = 'localhost/strix-strata-qwen4@sha256:' + 'b' * 64
        changed = body(api('runtime-setup/image', {'plan': plan, 'image': changed_image}), 200)
        assert changed['runtime']['image'] == changed_image
        assert changed['runtime']['reference'] == changed['profile']['runtime'] != plan['runtime']['reference']
        assert changed['profile']['settings'] == plan['profile']['settings']
        vllm = body(api('runtime-setup/vllm', image), 200)
        assert vllm['runtime']['adapter'] == 'vllm_rocm_v1'
        assert vllm['runtime']['image'] == image['image']
        assert 'vllm_python314' in vllm['runtime']['capabilities']
        data = body(api('catalog'), 200)
        assert all(entry['reference'] != plan['model']['reference'] for entry in data['models'])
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
        stop_server(process)

    process = start()
    try:
        login('operator', operator)
        assert status()['deployment']['last_good'] == expected
        assert status()['benchmarks'][0]['simulated']
        assert not status()['deployment']['active']
    finally:
        stop_server(process)

    controller_acceptance(binary, root, state_dir, environment, expected)


def changed(stream):
    event = stream.readline().strip()
    data = stream.readline().strip()
    assert event == b'event: changed' and data.startswith(b'data:'), (event, data)
    assert stream.readline().strip() == b''
    return int(data.removeprefix(b'data:'))


def split_acceptance(binary, root, database):
    root.mkdir()
    state_dir = root / 'controller-state'
    state_dir.mkdir()
    shutil.copyfile(database, state_dir / 'console.sqlite')
    controller_address, console_address = loopback_address(), loopback_address()
    while console_address == controller_address:
        console_address = loopback_address()
    controller_url = f'https://{controller_address}'
    base = f'http://{console_address}'
    tls = ROOT / 'fixtures/kubernetes-tls'
    key = write_tls_fixture_key(root, tls)
    credential = write_token(root / 'controller-token')
    controller_env = dict(os.environ, STRIX_STATE=str(state_dir),
                          STRIX_CONTROLLER_LISTEN=controller_address,
                          STRIX_CONTROLLER_TOKEN_FILE=str(credential),
                          STRIX_CONTROLLER_TLS_CERT=str(tls / 'server.pem'),
                          STRIX_CONTROLLER_TLS_KEY=str(key))
    console_env = dict(os.environ, STRIX_LISTEN=console_address, STRIX_ORIGIN=base,
                       # Attempting to create a state directory here would fail.
                       STRIX_STATE=str(credential), STRIX_BACKEND='podman-experimental',
                       STRIX_CONTROLLER_URL=controller_url,
                       STRIX_CONTROLLER_CA_FILE=str(tls / 'ca.pem'),
                       STRIX_CONTROLLER_TOKEN_FILE=str(credential))
    for role in ('operator', 'viewer'):
        console_env['STRIX_' + role.upper() + '_FILE'] = str(write_token(root / role))

    def api(client, path, data=None, key=None):
        return request(base, client, '/api/v1/' + path, data, key)

    def login(role):
        client = new_client()
        assert body(api(client, 'login', {'token': (root / role).read_text()}), 200)['role'] == role
        return client

    def start_console(environment=console_env):
        return start_server(binary, ['console', '--demo'], environment,
                            lambda: request(base, new_client(), '/healthz')[0] == 204)

    def succeeded(client, job_id):
        for _ in range(150):
            log = body(api(client, f'jobs/{job_id}/log'), 200)
            if log['job']['phase'] in ('succeeded', 'failed', 'cancelled'):
                assert log['job']['phase'] == 'succeeded', log
                assert log['events'][0]['event'] == 'queued', log
                assert log['events'][-1]['event'] == 'succeeded', log
                return
            time.sleep(0.04)
        raise AssertionError(f'job {job_id} timed out')

    internal = new_client(tls / 'ca.pem')
    path = '/internal/v1/status'
    controller = start_server(binary, ['controller', '--demo'], controller_env,
                              lambda: request(controller_url, internal, path)[0] == 401)
    try:
        subprocess.run([binary, 'healthcheck', 'controller'], env=controller_env, check=True)
        unauthorized = request(controller_url, internal, '/internal/v1/jobs', {'action': 'stop'})
        body(unauthorized, 401)
        token = credential.read_text()
        expect_error(request(controller_url, internal, '/internal/v1/jobs',
                             {'action': 'activate', 'profile': '../invalid'}, 'invalid', token=token),
                     422, 'invalid_profile_id')

        untrusted = start_console(dict(console_env, STRIX_CONTROLLER_CA_FILE=str(tls / 'untrusted-ca.pem')))
        try:
            expect_error(api(login('viewer'), 'status'), 502, 'controller_unavailable')
        finally:
            stop_server(untrusted)

        console = start_console()
        action = {'action': 'activate', 'profile': 'first'}
        key = 'split-activation'
        try:
            viewer, operator = login('viewer'), login('operator')
            status = body(api(viewer, 'status'), 200)
            assert status['role'] == 'viewer' and status['benchmarks'][0]['simulated']
            catalog = body(api(viewer, 'catalog'), 200)
            profile = next(profile for profile in catalog['profiles'] if profile['id'] == 'first')
            assert body(api(operator, 'preview', profile), 200)['imported']
            expect_error(api(operator, 'hub/search', {'repo': 'fixture/unused'}), 422, 'hub_discovery_unavailable')
            expect_error(api(viewer, 'jobs', action, key), 403, 'operator_required')
            with viewer.open(base + '/api/v1/events', timeout=5) as events:
                before = changed(events)
                job_id = body(api(operator, 'jobs', action, key), 202)['job_id']
                assert changed(events) > before
            succeeded(operator, job_id)
            assert body(api(operator, 'jobs', action, key), 202)['job_id'] == job_id
            expect_error(api(operator, 'jobs', {'action': 'stop'}, key), 409, 'idempotency_conflict')
            expect_error(api(operator, 'jobs/0/cancel', {}), 409, 'job_not_cancellable')
            metrics = body(request(base, new_client(), '/metrics',
                                   token=(root / 'viewer').read_text()), 200)
            assert b'strix_console_sample_age_seconds' in metrics
        finally:
            stop_server(console)

        assert controller.poll() is None
        console = start_console()
        try:
            viewer, operator = login('viewer'), login('operator')
            status = body(api(viewer, 'status'), 200)
            assert status['deployment']['active'] == 'first' and status['active_profile'] == profile
            succeeded(viewer, job_id)
            assert body(api(operator, 'jobs', action, key), 202)['job_id'] == job_id
            bench = body(api(operator, 'jobs', {'action': 'benchmark'}, 'split-benchmark'), 202)['job_id']
            succeeded(viewer, bench)
        finally:
            stop_server(console)
    finally:
        stop_server(controller)


if __name__ == '__main__':
    executable = str(Path(sys.argv[1] if len(sys.argv) > 1 else 'target/debug/strix-manager').resolve())
    with tempfile.TemporaryDirectory(prefix='strix-acceptance-') as directory:
        root = Path(directory)
        acceptance(executable, root)
        split_acceptance(executable, root / 'split', root / 'backup.sqlite')
    print('PASS: authenticated HTTP, verified import, queued and active cancellation, manifest extension, switch serialization, rollback logs, benchmark, backup and restart')
    print('PASS: standalone controller status, credential enforcement and shared state lock')
    print('PASS: split TLS, saved SQLite state, console roles, SSE, idempotency, conflict and console restart')
