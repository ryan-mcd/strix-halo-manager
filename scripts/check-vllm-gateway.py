#!/usr/bin/env python3
"""Exercise a temporary Bifrost process against an isolated local vLLM server."""
import importlib.util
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

host, backend_port = Path(sys.argv[1]), int(sys.argv[2])
share = host / 'system_files/usr/share/ai-box'
spec = importlib.util.spec_from_file_location('strix_test_bifrost', share / 'bifrost.py')
gateway = importlib.util.module_from_spec(spec)
spec.loader.exec_module(gateway)
with tempfile.TemporaryDirectory(prefix='strix-vllm-gateway.') as directory:
    app = Path(directory)
    config = gateway.configuration(backend_port)
    catalog = share / 'bifrost/empty-catalog.json'
    assert catalog.is_file()
    pricing = config['framework']['pricing']
    pricing['pricing_url'] = catalog.resolve().as_uri()
    pricing['model_parameters_url'] = catalog.resolve().as_uri()
    (app / 'config.json').write_text(json.dumps(config))
    with socket.socket() as endpoint:
        endpoint.bind(('127.0.0.1', 0))
        port = endpoint.getsockname()[1]
    origin = f'http://127.0.0.1:{port}'
    client_key = 'sk-bf-' + secrets.token_hex(32)
    env = dict(PATH='/usr/bin:/usr/sbin', HOME=str(app), GOMEMLIMIT='450MiB',
               AI_BOX_BACKEND_KEY='strix-diagnostic-only', AI_BOX_BIFROST_KEY=client_key,
               AI_BOX_BIFROST_ADMIN_PASSWORD=secrets.token_hex(32),
               AI_BOX_BIFROST_ENCRYPTION_KEY=secrets.token_hex(16))
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))

    def request(path, key, body=None):
        headers = {'Authorization': 'Bearer ' + key, 'Content-Type': 'application/json'}
        req = urllib.request.Request(origin + path, data=json.dumps(body).encode() if body else None, headers=headers)
        try:
            with opener.open(req, timeout=120) as response:
                return response.status, response.read(2_000_001)
        except urllib.error.HTTPError as error:
            return error.code, error.read(2_000_001)

    with tempfile.TemporaryFile() as log:
        process = subprocess.Popen([gateway.BINARY, '-app-dir', str(app), '-host', '127.0.0.1',
                                    '-port', str(port), '-log-level', 'warn'],
                                   cwd=app, env=env, stdout=log, stderr=log, umask=0o077)
        try:
            for _ in range(60):
                assert process.poll() is None, 'Bifrost exited before readiness'
                try:
                    status, models = request('/v1/models', client_key)
                    if status == 200:
                        break
                except urllib.error.URLError:
                    pass
                time.sleep(1)
            else:
                raise RuntimeError('Bifrost did not become ready')
            assert b'strix-diagnostic' in models
            assert request('/v1/models', 'strix-diagnostic-only')[0] in (401, 403)
            status, stream = request('/v1/chat/completions', client_key, {
                'model': 'local/strix-diagnostic', 'messages': [{'role': 'user', 'content': 'Reply with OK.'}],
                'max_tokens': 16, 'stream': True})
            assert status == 200 and b'[DONE]' in stream and b'"delta"' in stream
            print('PASS: authenticated Bifrost streaming to the vLLM GPU runtime')
        finally:
            process.terminate()
            try:
                process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()
