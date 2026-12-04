#!/usr/bin/env python3
"""Exercise the host-rendered vLLM Quadlet in an isolated diagnostic user unit."""
import hashlib
import importlib.machinery
import importlib.util
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import sys
import tempfile
import time
from unittest.mock import patch
import urllib.error
import urllib.request

if len(sys.argv) != 5 or sys.argv[1] != '--diagnostic-disable-label':
    raise SystemExit('usage: check-vllm-quadlet.py --diagnostic-disable-label HOST_CHECKOUT MODEL_DIR EVIDENCE_DIR')
host, model, evidence = (Path(value).resolve() for value in sys.argv[2:])
evidence.mkdir(parents=True, exist_ok=True)
image = 'localhost/strix-manager/vllm-rocm@sha256:ad16d4c13b1a51f0318d7d5133151df865340c8a7e5ffdf64800ee771762ada0'
manifest = json.loads(Path('deploy/vllm.model.example.json').read_text())
files = manifest['files']
loader = importlib.machinery.SourceFileLoader('ai_box_runtime', str(host / 'system_files/usr/bin/ai-box'))
spec = importlib.util.spec_from_loader(loader.name, loader)
runtime = importlib.util.module_from_spec(spec)
loader.exec_module(runtime)
with tempfile.TemporaryDirectory(prefix='strix-vllm-quadlet-') as temp:
    root = Path(temp)
    name = root.name
    unit = name + '.service'
    link = Path(os.environ['XDG_RUNTIME_DIR']) / 'systemd/user' / unit
    model_dir = root / '.local/share/ai-box/models/qualification'
    model_dir.parent.mkdir(parents=True)
    shutil.copytree(model, model_dir)
    key = root / '.config/ai-box/api-key'
    key.parent.mkdir(parents=True)
    token = 'strix_diagnostic_' + os.urandom(24).hex()
    key.write_text(token)
    key.chmod(0o600)
    config = {'adapter': 'vllm_rocm_v1', 'image': image, 'model_dir': str(model_dir),
              'model_file': 'model.safetensors',
              'model_files': {f['path']: f['digest'] for f in files},
              'model_sizes': {f['path']: f['bytes'] for f in files},
              'model_roles': {f['path']: f['role'] for f in files},
              'render_device': '/dev/dri/renderD128', 'port': 8080, 'context': 512,
              'memory_gib': 10, 'reserve_gib': 4, 'model_alias': 'strix-diagnostic',
              'parallel': 1, 'gpu_memory_percent': 5}
    adapter = runtime.runtime_adapter()
    with patch.object(Path, 'home', return_value=root):
        validated = adapter.validate(config)
        adapter.verify(validated)
        text = runtime.render(validated, root)
    _, state, cache = adapter.render_parts(validated, root, key)
    state.mkdir(parents=True)
    cache.mkdir(parents=True)
    shutil.copyfile(host / 'system_files/usr/share/ai-box/console_runtime_entry.py', state / 'start.py')
    with socket.socket() as endpoint:
        endpoint.bind(('127.0.0.1', 0))
        port = endpoint.getsockname()[1]
    text = text.replace('Wants=ai-box-bifrost.service\n', '')
    text = text.replace('ContainerName=ai-box-llama', 'ContainerName=' + name)
    text = text.replace('PublishPort=127.0.0.1:8080:8080', f'PublishPort=127.0.0.1:{port}:8080')
    text = text.replace('SecurityLabelType=strix_rocm.process', 'SecurityLabelDisable=true')
    text = text.replace(':ro,Z', ':ro').replace(':/cache:Z', ':/cache')
    (evidence / 'diagnostic.container').write_text(text)
    source, generated = root / 'quadlets', root / 'generated'
    source.mkdir(); generated.mkdir()
    (source / (name + '.container')).write_text(text)
    manager = ['systemctl', '--user']
    try:
        subprocess.run(['/usr/libexec/podman/quadlet', '-user', str(generated)], check=True,
                       env={**os.environ, 'QUADLET_UNIT_DIRS': str(source)})
        subprocess.run([*manager, 'link', '--runtime', str(generated / unit)], check=True)
        subprocess.run([*manager, 'start', unit], check=True, timeout=60)
        digest = subprocess.check_output(['podman', 'inspect', name, '--format', '{{.ImageDigest}}'], text=True).strip()
        image_id = subprocess.check_output(['podman', 'inspect', name, '--format', '{{.Image}}'], text=True).strip()
        selected_id = subprocess.check_output(['podman', 'image', 'inspect', image, '--format', '{{.Id}}'], text=True).strip()
        if image_id != selected_id:
            raise RuntimeError('running image differs from the selected image configuration')
        base = f'http://127.0.0.1:{port}'
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        def request(path, body=None):
            headers = {'Authorization': 'Bearer ' + token, 'Content-Type': 'application/json'}
            req = urllib.request.Request(base + path, data=json.dumps(body).encode() if body else None, headers=headers)
            with opener.open(req, timeout=15 if body is None else 120) as response:
                return json.load(response)
        deadline = time.monotonic() + 240
        while True:
            try:
                models = request('/v1/models')
                break
            except (OSError, urllib.error.URLError):
                if time.monotonic() >= deadline or subprocess.run([*manager, 'is-active', '--quiet', unit]).returncode:
                    raise RuntimeError('generated vLLM unit failed to become ready')
                time.sleep(2)
        assert any(item['id'] == 'strix-diagnostic' for item in models['data'])
        answer = request('/v1/chat/completions', {'model': 'strix-diagnostic', 'messages': [
            {'role': 'user', 'content': 'Reply with OK.'}], 'max_tokens': 16, 'temperature': 0})
        assert answer['choices'][0]['message']['content'].strip()
        (evidence / 'result.json').write_text(json.dumps({'mode': 'host-rendered diagnostic Quadlet',
            'requested_digest': image.split('@', 1)[1], 'container_digest': digest, 'image_id': image_id,
            'verified_manifest_files': len(files), 'authenticated_identity': True,
            'completion_nonempty': True, 'selinux_label_disabled': True}, indent=2) + '\n')
        print('PASS: host-rendered vLLM Quadlet served an authenticated GPU completion')
    finally:
        with (evidence / 'runtime.log').open('w') as log:
            subprocess.run(['podman', 'logs', name], stdout=log, stderr=subprocess.STDOUT, check=False)
        subprocess.run([*manager, 'stop', unit], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=False)
        subprocess.run(['podman', 'rm', '-f', '--ignore', name], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=False)
        link.unlink(missing_ok=True)
        subprocess.run([*manager, 'daemon-reload'], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=False)
