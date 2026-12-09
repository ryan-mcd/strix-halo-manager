#!/usr/bin/env python3
"""Exercise private setup and failure cleanup with a small synthetic file."""
import contextlib
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import stat
import subprocess
import sys
import tempfile

script = Path(__file__).with_name('prepare-podman-smollm.py')
spec = importlib.util.spec_from_file_location('prepare_podman_smollm', script)
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)


def run(root, model, socket, *options):
    sys.argv = [str(script), '--root', str(root), '--socket', str(socket), *options]
    if model is not None:
        sys.argv.extend(['--model', str(model)])
    with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
        module.main()


with tempfile.TemporaryDirectory() as directory:
    base = Path(directory).resolve()
    data = b'synthetic model for setup validation\n'
    model = base / 'source.gguf'
    model.write_bytes(data)
    module.MODEL_SIZE = len(data)
    module.MODEL_SHA = hashlib.sha256(data).hexdigest()
    root = base / 'prepared'
    run(root, model, base / 'podman.sock', '--provider-port', '18080', '--gateway-control-port', '19091')
    config = json.loads((root / 'backend.json').read_text())
    assert config['provider'] == '127.0.0.1:18080'
    assert config['gateway_control'] == '127.0.0.1:19091'
    catalog = json.loads((root / 'catalog.json').read_text())
    profile = json.loads((root / 'profile.json').read_text())
    plan = config['plans'][0]
    assert plan == {'model': catalog['models'][0], 'runtime': catalog['runtimes'][0], 'profile': profile}
    alternate = json.loads((root / 'profile-alternate.json').read_text())
    assert config['plans'][1] == {'model': catalog['models'][0], 'runtime': catalog['runtimes'][0], 'profile': alternate}
    assert alternate['id'] == 'smollm-small' and alternate['alias'] == profile['alias']
    assert alternate['settings'] == {'context': 1024}
    assert (root / 'offline' / profile['model']['id'] / profile['model']['revision'] / 'model.gguf').read_bytes() == data
    assert stat.S_IMODE(root.stat().st_mode) == 0o700
    secret_paths = [root / 'secrets' / name for name in ('operator', 'viewer', 'gateway', 'provider', 'controller', 'driver')]
    tokens = [path.read_text() for path in secret_paths]
    assert len(set(tokens)) == 6 and all(len(token) == 64 for token in tokens)
    assert all(stat.S_IMODE(path.stat().st_mode) == 0o600 for path in secret_paths)
    for role in ('controller', 'driver'):
        tls = root / f'{role}-tls'
        assert {path.name for path in tls.iterdir()} == {'ca.pem', 'server.pem', 'server-key.pem'}
        assert stat.S_IMODE((tls / 'server-key.pem').stat().st_mode) == 0o600
        subprocess.run(['openssl', 'verify', '-x509_strict', '-purpose', 'sslserver', '-verify_ip',
                        '127.0.0.1', '-CAfile', tls / 'ca.pem', tls / 'server.pem'], check=True)
    assert (root / 'controller-tls/ca.pem').read_bytes() != (root / 'driver-tls/ca.pem').read_bytes()
    sentinel = root / 'sentinel'
    sentinel.write_text('unchanged')
    try:
        run(root, model, base / 'podman.sock')
    except FileExistsError:
        pass
    else:
        raise AssertionError('existing destination was accepted')
    assert sentinel.read_text() == 'unchanged'
    model.write_bytes(b'x' * len(data))
    failed = base / 'bad-model'
    try:
        run(failed, model, base / 'podman.sock')
    except ValueError:
        pass
    else:
        raise AssertionError('incorrect digest was accepted')
    assert not failed.exists()
    online = base / 'online'
    run(online, None, base / 'podman.sock')
    online_config = json.loads((online / 'backend.json').read_text())
    online_model = json.loads((online / 'catalog.json').read_text())['models'][0]
    assert online_config['operator_hub_gguf'] is True
    assert Path(online_config['hub_ca_bundle']).is_file()
    assert online_model['source']['kind'] == 'hugging_face'
    assert online_model['files'][0]['path'] == online_model['source']['first']
    cert, key = base / 'cert.pem', base / 'key.pem'
    cert.write_text('test certificate')
    key.write_text('test key')
    kube = base / 'kube'
    run(kube, None, kube / 'api/podman.sock', '--origin', 'https://example.test:8443',
        '--tls-cert', str(cert), '--tls-key', str(key), '--provider-port', '18080',
        '--gateway-control-port', '19091')
    assert (kube / 'tls/privkey.pem').read_text() == 'test key'
    assert stat.S_IMODE((kube / 'tls/privkey.pem').stat().st_mode) == 0o600
    assert json.loads((kube / 'backend.json').read_text())['socket'] == str(kube / 'api/podman.sock')
    assert 'STRIX_TLS=1' in (kube / '.env').read_text()
    assert not list(kube.glob('*.kube.yaml'))
    http = base / 'http'
    run(http, None, http / 'api/podman.sock', '--origin', 'http://example.test:8080', '--provider-port', '18080')
    environment = (http / '.env').read_text()
    assert 'STRIX_ALLOW_HTTP=1' in environment and 'STRIX_PROXY_PORT=8080' in environment
    assert 'STRIX_CONTROLLER_PORT=8091' in environment
    assert 'STRIX_DRIVER_PORT=8092' in environment
    assert json.loads((http / 'backend.json').read_text())['provider'] == '127.0.0.1:18080'
    assert not (http / 'tls').exists()
    assert not list(http.glob('*.kube.yaml'))
    alternate = base / 'alternate'
    run(alternate, None, alternate / 'api/podman.sock', '--origin', 'https://example.test:443',
        '--proxy-port', '18082', '--controller-port', '18091')
    assert 'STRIX_PROXY_PORT=18082' in (alternate / '.env').read_text()
    assert 'STRIX_CONTROLLER_PORT=18091' in (alternate / '.env').read_text()
    assert 'STRIX_ALLOW_HTTP=0' in (alternate / '.env').read_text()
    collision = base / 'controller-conflict'
    try:
        run(collision, None, collision / 'api/podman.sock', '--origin', 'http://example.test:8091')
    except SystemExit as error:
        assert error.code == 2 and not collision.exists()
    else:
        raise AssertionError('controller and proxy port collision was accepted')

print('PASS: private setup, approved plan, refusal to overwrite and failed-import cleanup')
