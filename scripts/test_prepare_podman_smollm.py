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
    tokens = [(root / 'secrets' / name).read_text() for name in ('operator', 'viewer', 'gateway', 'provider')]
    assert len(set(tokens)) == 4 and all(len(token) == 64 for token in tokens)
    assert all(stat.S_IMODE((root / 'secrets' / name).stat().st_mode) == 0o600 for name in ('operator', 'viewer', 'gateway', 'provider'))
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
    app = json.loads((kube / 'app.kube.yaml').read_text())
    proxy = json.loads((kube / 'proxy.kube.yaml').read_text())
    assert [c['name'] for c in app['spec']['containers']] == ['console', 'gateway']
    assert [c['name'] for c in proxy['spec']['containers']] == ['nginx']
    assert app['spec']['hostNetwork'] and proxy['spec']['hostNetwork']
    assert (kube / 'tls/privkey.pem').read_text() == 'test key'
    assert stat.S_IMODE((kube / 'tls/privkey.pem').stat().st_mode) == 0o600
    assert json.loads((kube / 'backend.json').read_text())['socket'] == str(kube / 'api/podman.sock')

print('PASS: private setup, approved plan, refusal to overwrite and failed-import cleanup')
