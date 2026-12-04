#!/usr/bin/env python3
"""Exercise production console recovery after its disposable state filesystem fills."""
import errno
import json
import os
from pathlib import Path
import secrets
import socket
import sqlite3
import subprocess
import time
import urllib.error
import urllib.request

ROOT = Path('/fixture')
STATE = Path('/limited/state')
STATE.mkdir()
os.chown(STATE, 65532, 65532)
for name in ('operator', 'viewer', 'broker'):
    path = ROOT / name
    path.write_text(secrets.token_hex(32))
    path.chmod(0o600)
    os.chown(path, 65532, 65532)
with socket.socket() as listener:
    listener.bind(('127.0.0.1', 0))
    port = listener.getsockname()[1]
base = f'http://127.0.0.1:{port}'
origin = 'https://console.invalid'
env = {**os.environ, 'STRIX_STATE':str(STATE), 'STRIX_LISTEN':f'127.0.0.1:{port}',
       'STRIX_ORIGIN':origin, 'STRIX_CATALOG_FILE':str(ROOT / 'catalog.json'),
       'STRIX_OPERATOR_FILE':str(ROOT / 'operator'), 'STRIX_VIEWER_FILE':str(ROOT / 'viewer'),
       'STRIX_BROKER_TOKEN_FILE':str(ROOT / 'broker'), 'STRIX_SOCKET':str(ROOT / 'absent.sock')}
opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
cookie = ''


def request(path, body=None):
    headers = {'Origin':origin, 'Cookie':cookie}
    data = None
    if body is not None:
        headers['Content-Type'] = 'application/json'
        data = json.dumps(body).encode()
    req = urllib.request.Request(base + path, headers=headers, data=data)
    try:
        response = opener.open(req, timeout=5)
    except urllib.error.HTTPError as error:
        response = error
    with response:
        return response.status, response.read(), response.headers


def start():
    process = subprocess.Popen([str(ROOT / 'strix-manager')], env=env, user=65532, group=65532,
                               extra_groups=[], stdout=subprocess.DEVNULL)
    for _ in range(100):
        if process.poll() is not None:
            raise RuntimeError('console exited before readiness')
        try:
            if request('/healthz')[0] == 204:
                return process
        except OSError:
            pass
        time.sleep(.05)
    raise RuntimeError('console did not become ready')


def login():
    global cookie
    code, _, headers = request('/api/v1/login', {'token':(ROOT / 'operator').read_text()})
    assert code == 200
    cookie = headers['Set-Cookie'].split(';', 1)[0]


process = start()
try:
    login()
    profile = json.loads((ROOT / 'profile.json').read_text())
    assert request('/api/v1/profiles', profile)[0] == 201
    filler = Path('/limited/fill')
    with filler.open('wb', buffering=0) as stream:
        try:
            while True:
                stream.write(b'x' * 4096)
        except OSError as error:
            assert error.errno == errno.ENOSPC
    profile['id'] = 'state-retry'
    full_status, _, _ = request('/api/v1/profiles', profile)
    assert full_status >= 500, f'expected storage failure, got {full_status}'
    filler.unlink()
    assert request('/api/v1/profiles', profile)[0] == 201
    process.terminate()
    process.wait(timeout=10)
    process = start()
    login()
    code, payload, _ = request('/api/v1/catalog')
    assert code == 200
    ids = {item['id'] for item in json.loads(payload)['profiles']}
    assert profile['id'] in ids
    assert json.loads((ROOT / 'profile.json').read_text())['id'] in ids
finally:
    if process.poll() is None:
        process.terminate()
        process.wait(timeout=10)
with sqlite3.connect(f'file:{STATE / "console.sqlite"}?mode=ro', uri=True) as database:
    assert database.execute('PRAGMA integrity_check').fetchone() == ('ok',)
print(json.dumps({'scope':'production console with an isolated 1 MiB tmpfs state filesystem',
                  'full_mutation_http_status':full_status, 'recovered_profiles':sorted(ids),
                  'restart_and_integrity_check':'passed'}, indent=2))
