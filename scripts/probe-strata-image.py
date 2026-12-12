#!/usr/bin/env python3
"""Verify the pinned packaged Strata HTTP runtime in its upstream mock-engine mode."""
import json
import os
from pathlib import Path
import secrets
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request

if sys.argv[1:] == ['--unified']:
    server = '/opt/strata/control/serve/server.py'
    engines = ['/opt/strata/qwen4/strata', '/opt/strata/inkling/strata-inkling', '/opt/strata/flash-next/strata']
elif sys.argv[1:] == ['--qwen4']:
    server = '/opt/strata/control/serve/server.py'
    engines = ['/opt/strata/hip/strata']
elif not sys.argv[1:]:
    server = '/opt/strata/terminal/serve/server.py'
    engines = ['/opt/strata/components/engine/0.1.72-linux-x86_64-hip-halo/strata']
else:
    raise SystemExit('Usage: probe-strata-image.py [--qwen4|--unified]')
assert os.path.isfile(server) and all(os.access(engine, os.X_OK) for engine in engines)
alias = 'strata-image-fixture'
key = secrets.token_hex(32)
opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))


def request(path, authorized=True, data=None):
    headers = {'Authorization':'Bearer '+key} if authorized else {}
    if data is not None:
        headers['Content-Type'] = 'application/json'
    req = urllib.request.Request('http://127.0.0.1:8080' + path,
                                  data=json.dumps(data).encode() if data is not None else None,
                                  headers=headers)
    with opener.open(req, timeout=4) as response:
        return response.read(262144).decode()


with tempfile.TemporaryDirectory() as root:
    config = Path(root) / 'config.json'
    config.write_text(json.dumps({'model_name':alias,'api_monitor':False}))
    with tempfile.TemporaryFile(mode='w+') as logs:
        process = subprocess.Popen([sys.executable, server, '--engine', 'mock', '--config', str(config),
                                    '--offline', '--strict-model', '--host', '127.0.0.1','--port','8080'],
                                   env={**os.environ, 'STRATA_API_KEY': key}, stdout=logs, stderr=logs)
        try:
            for _ in range(100):
                if process.poll() is not None:
                    raise RuntimeError('Strata mock engine exited early')
                try:
                    models = json.loads(request('/v1/models'))
                    break
                except urllib.error.URLError:
                    time.sleep(0.1)
            else:
                raise RuntimeError('Strata mock engine did not become available')
            assert [item['id'] for item in models['data']] == [alias]
            try:
                request('/v1/models', authorized=False)
            except urllib.error.HTTPError as error:
                assert error.code == 401
            else:
                raise AssertionError('Model listing unexpectedly accepted missing credentials')
            before = request('/metrics/prometheus')
            assert 'strata:model_loaded 1' in before and 'llamacpp:requests_processing 0' in before
            body = request('/v1/chat/completions', data={'model':alias,'messages':[{'role':'user','content':'Fixture only.'}],
                           'stream':True,'stream_options':{'include_usage':True},'max_tokens':8})
            assert 'data: [DONE]' in body and 'completion_tokens' in body
            assert 'llamacpp:tokens_predicted_total' in request('/metrics/prometheus')
        except Exception:
            logs.seek(0)
            print(logs.read()[-3200:])
            raise
        finally:
            process.terminate()
            try:
                process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()
print('PASS: pinned Strata image, packaged server, strict identity, bearer authentication, metrics and stream usage with upstream mock engine')
