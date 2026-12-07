#!/usr/bin/env python3
"""Drive an isolated direct-Podman console; never point this at a live service."""
import http.client
import hashlib
import atexit
import importlib.util
import json
import os
from pathlib import Path
import secrets
import socket
import ssl
import subprocess
import time

root = Path(os.environ['STRIX_FIXTURE_ROOT'])
port = int(os.environ['STRIX_FIXTURE_CONSOLE_PORT'])
gateway = int(os.environ['STRIX_FIXTURE_GATEWAY_PORT'])
origin = 'https://fixture.invalid'
secrets_root = root / os.environ.get('STRIX_FIXTURE_SECRETS', '.')
provider_key = (secrets_root / 'provider').read_text().strip()
cookie = None
bifrost = None
bifrost_port = None
bifrost_key = None


def stop_bifrost():
    if bifrost is not None and bifrost.poll() is None:
        bifrost.terminate()
        try:
            bifrost.wait(timeout=10)
        except subprocess.TimeoutExpired:
            bifrost.kill()
            bifrost.wait(timeout=5)


atexit.register(stop_bifrost)


def request(method, path, payload=None, key=None):
    global cookie
    headers = {'Origin': origin}
    if cookie:
        headers['Cookie'] = cookie
    if payload is not None:
        headers['Content-Type'] = 'application/json'
        payload = json.dumps(payload)
    if key is not None:
        headers['Idempotency-Key'] = key
    ca = os.environ.get('STRIX_FIXTURE_HTTPS_CA')
    connection = (http.client.HTTPSConnection('127.0.0.1', port, timeout=10,
                                               context=ssl.create_default_context(cafile=ca))
                  if ca else http.client.HTTPConnection('127.0.0.1', port, timeout=10))
    connection.request(method, path, payload, headers)
    response = connection.getresponse()
    body = response.read()
    if response.getheader('Set-Cookie'):
        cookie = response.getheader('Set-Cookie').split(';', 1)[0]
    result = (response.status, json.loads(body) if body and 'application/json' in response.getheader('Content-Type', '') else body)
    connection.close()
    return result


def wait_job(job, expected='succeeded'):
    deadline = time.monotonic() + 100
    while time.monotonic() < deadline:
        status, payload = request('GET', '/api/v1/status')
        assert status == 200, (status, payload)
        item = next((entry for entry in payload['jobs'] if entry['id'] == job), None)
        if item and item['phase'] in ('succeeded', 'failed', 'cancelled'):
            assert item['phase'] == expected, item
            return item
        time.sleep(.1)
    raise RuntimeError('fixture job timed out')


def bifrost_request(method, path, payload=None, key=None):
    headers = {'Authorization': 'Bearer ' + key} if key else {}
    if payload is not None:
        headers['Content-Type'] = 'application/json'
        payload = json.dumps(payload)
    connection = http.client.HTTPConnection('127.0.0.1', bifrost_port, timeout=20)
    connection.request(method, path, payload, headers)
    response = connection.getresponse()
    status, body = response.status, response.read(1024 * 1024)
    connection.close()
    return status, body


def check_bifrost():
    status, body = bifrost_request('GET', '/v1/models', key=bifrost_key)
    assert status == 200 and profile['alias'].encode() in body, (status, body)
    status, body = bifrost_request('POST', '/v1/chat/completions', {
        'model': 'local/' + profile['alias'],
        'messages': [{'role': 'user', 'content': 'Say hello.'}],
        'max_tokens': 8, 'stream': True,
    }, bifrost_key)
    assert status == 200 and b'[DONE]' in body and b'"delta"' in body, (status, body)


deadline = time.monotonic() + 30
while True:
    try:
        if request('GET', '/healthz')[0] == 204:
            break
    except (ConnectionError, OSError):
        pass
    if time.monotonic() > deadline:
        raise RuntimeError('fixture console did not start')
    time.sleep(.1)

status, result = request('POST', '/api/v1/login', {'token': (secrets_root / 'operator').read_text().strip()})
assert status == 200 and result['role'] == 'operator', (status, result)
catalog = json.loads((root / 'catalog.json').read_text())
profile = json.loads((root / 'profile.json').read_text())
if os.environ.get('STRIX_FIXTURE_HUB_TEST') == '1':
    hub_id = 'smollm2-135m-instruct' if os.environ.get('STRIX_FIXTURE_HUB_SNAPSHOT') == '1' else 'hub-config-fixture'
    hub_model = next(model for model in catalog['models'] if model['reference']['id'] == hub_id)
    if os.environ.get('STRIX_FIXTURE_HUB_CANCEL') == '1':
        assert os.environ.get('STRIX_FIXTURE_HUB_SNAPSHOT') == '1'
        status, result = request('POST', '/api/v1/jobs', {'action': 'import', 'model': hub_model['reference']}, 'fixture-hub-cancel')
        assert status == 202, (status, result)
        cancelled_job = result['job_id']
        parent = root / 'models' / 'models' / hub_model['reference']['id']
        deadline = time.monotonic() + 90
        while True:
            stages = list(parent.glob('.import-*/model.safetensors')) if parent.exists() else []
            try:
                started = any(0 < path.stat().st_size < 269060552 for path in stages)
            except FileNotFoundError:
                started = False
            if started:
                break
            status, payload = request('GET', '/api/v1/status')
            assert status == 200
            current = next((item for item in payload['jobs'] if item['id'] == cancelled_job), None)
            assert current and current['phase'] not in ('succeeded', 'failed', 'cancelled'), current
            if time.monotonic() > deadline:
                raise RuntimeError('large Hub download did not begin before cancellation deadline')
            time.sleep(.05)
        status, result = request('POST', f'/api/v1/jobs/{cancelled_job}/cancel', {})
        assert status == 204, (status, result)
        wait_job(cancelled_job, 'cancelled')
        assert not (parent / hub_model['reference']['revision']).exists()
        assert not list(parent.glob('.import-*'))
        print('PASS: console cancelled an active large Hub download without publishing it')
    status, result = request('POST', '/api/v1/jobs', {'action': 'import', 'model': hub_model['reference']}, 'fixture-hub-import')
    assert status == 202, (status, result)
    wait_job(result['job_id'])
    imported = root / 'models' / 'models' / hub_model['reference']['id'] / hub_model['reference']['revision']
    for file in hub_model['files']:
        path = imported / file['path']
        assert path.stat().st_size == file['bytes']
        with path.open('rb') as stream:
            assert hashlib.file_digest(stream, 'sha256').hexdigest() == file['digest']
    print('PASS: console imported and verified the pinned public Hub fixture')
status, result = request('POST', '/api/v1/jobs', {'action': 'import', 'model': catalog['models'][0]['reference']}, 'fixture-import')
assert status == 202, (status, result)
wait_job(result['job_id'])
status, result = request('POST', '/api/v1/profiles', profile)
assert status == 201, (status, result)
status, result = request('POST', '/api/v1/jobs', {'action': 'activate', 'profile': profile['id']}, 'fixture-activate')
assert status == 202, (status, result)
wait_job(result['job_id'])
status, result = request('GET', '/api/v1/status')
assert status == 200 and result['deployment']['active'] == profile['id'], (status, result)
connection = http.client.HTTPConnection('127.0.0.1', gateway, timeout=10)
connection.request('GET', '/v1/models', headers={'Authorization': 'Bearer ' + provider_key})
reply = connection.getresponse()
assert reply.status == 200 and json.loads(reply.read())['data'][0]['id'] == profile['alias']
connection.close()
if os.environ.get('STRIX_FIXTURE_BIFROST') == '1':
    app = root / 'bifrost'
    app.mkdir(mode=0o700)
    module_spec = importlib.util.spec_from_file_location('fixture_bifrost', '/usr/share/ai-box/bifrost.py')
    module = importlib.util.module_from_spec(module_spec)
    module_spec.loader.exec_module(module)
    (app / 'config.json').write_text(json.dumps(module.configuration(gateway)))
    with socket.socket() as reservation:
        reservation.bind(('127.0.0.1', 0))
        bifrost_port = reservation.getsockname()[1]
    bifrost_key = 'sk-bf-' + secrets.token_hex(32)
    env = {'PATH':'/usr/bin:/usr/sbin', 'HOME':str(app), 'GOMEMLIMIT':'450MiB',
           'AI_BOX_BACKEND_KEY':provider_key, 'AI_BOX_BIFROST_KEY':bifrost_key,
           'AI_BOX_BIFROST_ADMIN_PASSWORD':secrets.token_hex(32),
           'AI_BOX_BIFROST_ENCRYPTION_KEY':secrets.token_hex(16)}
    logs = (root / 'bifrost.log').open('wb')
    bifrost = subprocess.Popen(['/usr/libexec/ai-box-bifrost', '-app-dir', str(app),
                                '-host', '127.0.0.1', '-port', str(bifrost_port),
                                '-log-level', 'warn'], cwd=app, env=env,
                               stdout=logs, stderr=logs, umask=0o077)
    deadline = time.monotonic() + 30
    while True:
        assert bifrost.poll() is None, 'fixture Bifrost exited before readiness'
        try:
            if bifrost_request('GET', '/health')[0] == 200:
                break
        except (ConnectionError, OSError):
            pass
        if time.monotonic() > deadline:
            raise RuntimeError('fixture Bifrost did not start')
        time.sleep(.1)
    assert bifrost_request('GET', '/v1/models', key=provider_key)[0] in (401, 403)
    check_bifrost()
status, result = request('POST', '/api/v1/jobs', {'action': 'benchmark'}, 'fixture-benchmark')
assert status == 202, (status, result)
wait_job(result['job_id'])
status, result = request('GET', '/api/v1/status')
assert status == 200 and len(result['benchmarks']) == 1, (status, result)
if os.environ.get('STRIX_FIXTURE_REAL_MODEL') == '1':
    assert result['benchmarks'][0]['output_tokens'] > 0, result['benchmarks']
else:
    assert result['benchmarks'][0]['output_tokens'] == 7, result['benchmarks']
podman = ['podman', '--root', os.environ['STRIX_FIXTURE_PODMAN_ROOT'], '--runroot', os.environ['STRIX_FIXTURE_PODMAN_RUNROOT'], '--storage-driver', 'vfs']
provider_podman = ['podman'] if os.environ.get('STRIX_FIXTURE_PROVIDER_SHARED') == '1' else podman
provider_name = 'strix-' + os.environ.get('STRIX_FIXTURE_INSTALLATION_ID', 'console-fixture')
gateway_name = os.environ.get('STRIX_FIXTURE_GATEWAY_NAME', 'strix-fixture-gateway')
console_name = os.environ.get('STRIX_FIXTURE_CONSOLE_NAME', 'strix-fixture-console')
provider_id = subprocess.check_output(provider_podman + ['inspect', '--format', '{{.Id}}', provider_name], text=True, timeout=15).strip()
expected_mac = os.environ.get('STRIX_FIXTURE_PROVIDER_MAC')
if expected_mac:
    mac = subprocess.check_output(provider_podman + ['inspect', '--format', '{{range .NetworkSettings.Networks}}{{.MacAddress}}{{end}}', provider_name], text=True, timeout=15).strip()
    assert mac == expected_mac, mac
subprocess.run(podman + ['stop', '--time', '4', gateway_name], check=True, stdout=subprocess.DEVNULL, timeout=15)
exit_code = subprocess.check_output(podman + ['inspect', '--format', '{{.State.ExitCode}}', gateway_name], text=True, timeout=15).strip()
assert exit_code == '0', f'gateway did not shut down cleanly: exit {exit_code}'
subprocess.run(podman + ['start', gateway_name], check=True, stdout=subprocess.DEVNULL, timeout=15)
deadline = time.monotonic() + 35
while True:
    try:
        connection = http.client.HTTPConnection('127.0.0.1', gateway, timeout=3)
        connection.request('GET', '/v1/models', headers={'Authorization': 'Bearer ' + provider_key})
        reply = connection.getresponse()
        body = reply.read()
        connection.close()
        if reply.status == 200:
            assert json.loads(body)['data'][0]['id'] == profile['alias']
            break
        assert reply.status == 503, (reply.status, body)
    except (ConnectionError, OSError):
        pass
    if time.monotonic() > deadline:
        raise RuntimeError('fixture gateway did not recover after restart')
    time.sleep(.2)
assert subprocess.check_output(provider_podman + ['inspect', '--format', '{{.Id}} {{.State.Running}}', provider_name], text=True, timeout=15).strip() == f'{provider_id} true'
subprocess.run(provider_podman + ['stop', '--time', '4', provider_name], check=True, stdout=subprocess.DEVNULL, timeout=15)
deadline = time.monotonic() + 35
while True:
    try:
        # The gateway permits up to five seconds for an upstream connection.
        connection = http.client.HTTPConnection('127.0.0.1', gateway, timeout=8)
        connection.request('GET', '/v1/models', headers={'Authorization': 'Bearer ' + provider_key})
        reply = connection.getresponse()
        body = reply.read()
        connection.close()
        if reply.status == 503:
            break
        assert reply.status == 502, (reply.status, body)
    except ConnectionError:
        # The gateway may be restarting as the console observes the change.
        pass
    if time.monotonic() > deadline:
        raise RuntimeError('fixture gateway did not suspend after external provider stop')
    time.sleep(.2)
subprocess.run(provider_podman + ['start', provider_name], check=True, stdout=subprocess.DEVNULL, timeout=15)
if expected_mac:
    mac = subprocess.check_output(provider_podman + ['inspect', '--format', '{{range .NetworkSettings.Networks}}{{.MacAddress}}{{end}}', provider_name], text=True, timeout=15).strip()
    assert mac == expected_mac, mac
deadline = time.monotonic() + 35
while True:
    connection = http.client.HTTPConnection('127.0.0.1', gateway, timeout=3)
    connection.request('GET', '/v1/models', headers={'Authorization': 'Bearer ' + provider_key})
    reply = connection.getresponse()
    body = reply.read()
    connection.close()
    if reply.status == 200:
        assert json.loads(body)['data'][0]['id'] == profile['alias']
        break
    assert reply.status == 503, (reply.status, body)
    if time.monotonic() > deadline:
        status, diagnostic = request('GET', '/api/v1/status')
        print('Fixture latest sample after provider restart:', status, diagnostic.get('history', [])[-1:])
        subprocess.run(provider_podman + ['inspect', '--format', '{{json .State}} {{json .NetworkSettings.Networks}}', provider_name], check=False, timeout=15)
        raise RuntimeError('fixture gateway did not recover after external provider restart')
    time.sleep(.2)
assert subprocess.check_output(provider_podman + ['inspect', '--format', '{{.Id}} {{.State.Running}}', provider_name], text=True, timeout=15).strip() == f'{provider_id} true'
if bifrost is not None:
    check_bifrost()
subprocess.run(podman + ['stop', '--time', '4', console_name], check=True, stdout=subprocess.DEVNULL, timeout=15)
exit_code = subprocess.check_output(podman + ['inspect', '--format', '{{.State.ExitCode}}', console_name], text=True, timeout=15).strip()
assert exit_code == '0', f'console did not shut down cleanly: exit {exit_code}'
if bifrost is not None:
    check_bifrost()
subprocess.run(podman + ['start', console_name], check=True, stdout=subprocess.DEVNULL, timeout=15)
cookie = None
deadline = time.monotonic() + 30
while True:
    try:
        if request('GET', '/healthz')[0] == 204:
            break
    except (ConnectionError, OSError):
        pass
    if time.monotonic() > deadline:
        raise RuntimeError('fixture console did not restart')
    time.sleep(.1)
status, result = request('POST', '/api/v1/login', {'token': (secrets_root / 'operator').read_text().strip()})
assert status == 200 and result['role'] == 'operator', (status, result)
status, result = request('GET', '/api/v1/status')
assert status == 200 and result['deployment']['active'] == profile['id'], (status, result)
connection = http.client.HTTPConnection('127.0.0.1', gateway, timeout=10)
connection.request('GET', '/v1/models', headers={'Authorization': 'Bearer ' + provider_key})
reply = connection.getresponse()
assert reply.status == 200 and json.loads(reply.read())['data'][0]['id'] == profile['alias']
connection.close()
if bifrost is not None:
    check_bifrost()
status, result = request('POST', '/api/v1/jobs', {'action': 'stop'}, 'fixture-stop')
assert status == 202, (status, result)
wait_job(result['job_id'])
kind = 'real model' if os.environ.get('STRIX_FIXTURE_REAL_MODEL') == '1' else 'synthetic provider'
print(f'PASS: containerized direct-Podman console imported, activated, benchmarked, recovered after provider, gateway and console restarts, served and stopped a {kind}')
if bifrost is not None:
    print('PASS: temporary Bifrost routed authenticated streaming inference through the gateway')
