#!/usr/bin/env python3
"""Run the pinned GGUF backend and Bifrost on an isolated gfx1151 test host."""
from contextlib import ExitStack
import argparse
import base64
import datetime as dt
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import socket
import subprocess
import struct
import tempfile
import time
from unittest.mock import patch
import urllib.error
import urllib.request
import zlib


def import_host(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def wait_until_ready(base, request, process=None):
    deadline = time.monotonic() + 60
    while time.monotonic() < deadline:
        if process is not None and process.poll() is not None:
            raise RuntimeError('Bifrost exited before becoming ready')
        try:
            if request(base + '/health')[0] == 200:
                return
        except (OSError, urllib.error.URLError):
            pass
        time.sleep(0.25)
    raise RuntimeError('health probe timed out')


def start_quadlet(stack, root, args, bridge, name, alias, key_file, digest):
    models = root / '.local/share/ai-box/models/qualification'
    models.mkdir(parents=True)
    shutil.copyfile(args.model, models / 'model.gguf')
    key = root / '.config/ai-box/api-key'
    key.parent.mkdir(parents=True)
    shutil.copy(key_file, key)
    with socket.socket() as endpoint:
        endpoint.bind(('127.0.0.1', 0))
        port = endpoint.getsockname()[1]
    config = dict(image=args.image, model_dir=str(models), model_file='model.gguf',
                  model_files={'model.gguf':digest}, model_alias=alias, port=port, context=4096,
                  render_device=str(args.render_device), memory_gib=4, reserve_gib=4)
    if args.draft_model:
        shutil.copyfile(args.draft_model, models / 'draft.gguf')
        config['draft_file'] = 'draft.gguf'
        config['model_files']['draft.gguf'] = args.draft_sha256
        config['model_sizes'] = {'model.gguf': args.model.stat().st_size,
                                 'draft.gguf': args.draft_model.stat().st_size}
    if args.vision_model:
        shutil.copyfile(args.vision_model, models / 'projector.gguf')
        config['vision_file'] = 'projector.gguf'
        config['model_files']['projector.gguf'] = args.vision_sha256
        config.setdefault('model_sizes', {'model.gguf': args.model.stat().st_size})['projector.gguf'] = args.vision_model.stat().st_size
    with patch.object(Path, 'home', return_value=root):
        bridge.runtime.verify_model_files(config)
        unit = bridge.runtime.render(config)
    source = root / 'quadlets'
    generated = root / 'generated'
    source.mkdir()
    generated.mkdir()
    # The gateway probe owns a separate loopback Bifrost process.
    unit = unit.replace('Wants=ai-box-bifrost.service', '').replace('ContainerName=ai-box-llama', 'ContainerName=' + name)
    unit = unit.replace('--no-webui --no-slots', '--no-webui --no-slots --verbosity 5')
    (source / (name + '.container')).write_text(unit)
    subprocess.run(['/usr/libexec/podman/quadlet', '-user', str(generated)], check=True,
                   env={**os.environ, 'QUADLET_UNIT_DIRS':str(source)})
    service = name + '.service'
    manager = ['systemctl', '--user']
    subprocess.run([*manager, 'link', '--runtime', str(generated / service)], check=True)
    link = Path(os.environ['XDG_RUNTIME_DIR']) / 'systemd/user' / service
    stack.callback(subprocess.run, [*manager, 'daemon-reload'], check=True)
    stack.callback(link.unlink, missing_ok=True)
    stack.callback(subprocess.run, [*manager, 'stop', service], check=True)
    subprocess.run([*manager, 'start', service], check=True)
    subprocess.run([*manager, 'is-active', '--quiet', service], check=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('host_source', type=Path, help='host checkout with all bridge patches applied')
    parser.add_argument('model', type=Path, help='verified GGUF in an isolated staging directory')
    parser.add_argument('image', help='preloaded digest-pinned llama.cpp toolbox')
    parser.add_argument('report', type=Path)
    parser.add_argument('--sha256', required=True, help='expected model SHA-256 from its reviewed manifest')
    parser.add_argument('--render-device', default='/dev/dri/renderD128', type=Path)
    parser.add_argument('--systemd', action='store_true', help='launch the generated backend Quadlet under the user manager')
    parser.add_argument('--draft-model', type=Path, help='optional verified compatible draft GGUF')
    parser.add_argument('--draft-sha256', help='reviewed SHA-256 of the draft GGUF')
    parser.add_argument('--vision-model', type=Path, help='optional verified compatible vision projector GGUF')
    parser.add_argument('--vision-sha256', help='reviewed SHA-256 of the vision projector GGUF')
    args = parser.parse_args()
    if not args.model.is_file() or args.model.is_symlink() or args.model.suffix != '.gguf':
        parser.error('model must be a regular GGUF file')
    with args.model.open('rb') as source:
        model_digest = hashlib.file_digest(source, 'sha256').hexdigest()
    if model_digest != args.sha256:
        parser.error('model does not match the reviewed SHA-256')
    if bool(args.draft_model) != bool(args.draft_sha256):
        parser.error('--draft-model and --draft-sha256 must be supplied together')
    if args.draft_model:
        if not args.draft_model.is_file() or args.draft_model.is_symlink() or args.draft_model.suffix != '.gguf':
            parser.error('draft must be a regular GGUF file')
        with args.draft_model.open('rb') as source:
            if hashlib.file_digest(source, 'sha256').hexdigest() != args.draft_sha256:
                parser.error('draft does not match the reviewed SHA-256')
    if bool(args.vision_model) != bool(args.vision_sha256):
        parser.error('--vision-model and --vision-sha256 must be supplied together')
    if args.vision_model:
        if not args.vision_model.is_file() or args.vision_model.is_symlink() or args.vision_model.suffix != '.gguf':
            parser.error('vision projector must be a regular GGUF file')
        with args.vision_model.open('rb') as source:
            if hashlib.file_digest(source, 'sha256').hexdigest() != args.vision_sha256:
                parser.error('vision projector does not match the reviewed SHA-256')
    assert args.render_device.is_char_device()
    sys_entry = Path('/sys/class/drm') / args.render_device.name / 'device'
    pci = sys_entry.resolve(strict=True).name
    assert (sys_entry / 'device').read_text().strip() == '0x1586'
    assert (sys_entry / 'driver').resolve(strict=True).name == 'amdgpu'
    share = args.host_source / 'system_files/usr/share/ai-box'
    bridge = import_host('bridge', share / 'service.py')
    gateway = import_host('gateway', share / 'bifrost.py')
    assert bridge.runtime.IMAGE_RE.fullmatch(args.image)
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}), bridge.runtime.NoRedirect())

    def request(url, token=None, data=None):
        headers = {'Content-Type': 'application/json'}
        if token:
            headers['Authorization'] = 'Bearer ' + token
        req = urllib.request.Request(url, data=json.dumps(data).encode() if data else None, headers=headers)
        try:
            response = opener.open(req, timeout=10)
        except urllib.error.HTTPError as error:
            response = error
        with response:
            return response.status, response.read(1024 * 1024)

    with tempfile.TemporaryDirectory(prefix='strix-llama-hardware-') as directory, ExitStack() as services:
        root = Path(directory)
        backend_key, client_key = secrets.token_hex(32), 'sk-bf-' + secrets.token_hex(32)
        key_file = root / 'backend-key'
        key_file.write_text(backend_key)
        key_file.chmod(0o600)
        name = 'strix-llama-test-' + secrets.token_hex(5)
        alias = 'strix-gguf-qualification'
        command = ['podman', 'run', '--detach', '--pull=never', '--name', name,
                   '--userns=keep-id', '--group-add=keep-groups', '--runtime=crun',
                   '--device', str(args.render_device), '--network', 'pasta:--no-map-gw,--map-guest-addr,none',
                   '--publish', '127.0.0.1::8080', '--memory', '4g', '--memory-swap', '4g',
                   '--read-only', '--security-opt=no-new-privileges', '--cap-drop=all', '--pids-limit=512',
                   '--volume', f'{args.model.resolve()}:/models/model.gguf:ro,Z',
                   '--volume', f'{key_file}:/run/secrets/ai-box-api-key:ro,Z',
                   '--env', 'HOME=/tmp', '--env', 'XDG_CACHE_HOME=/tmp/.cache', '--entrypoint', '/usr/bin/llama-server',
                   args.image, '--model', '/models/model.gguf', '--metrics', '--alias', alias,
                   '--host', '0.0.0.0', '--port', '8080', '--ctx-size', '4096', '--parallel', '1',
                   '--n-gpu-layers', '999', '--flash-attn', 'on', '--load-mode', 'none',
                   '--api-key-file', '/run/secrets/ai-box-api-key', '--no-webui', '--no-slots',
                   '--verbosity', '5']
        if args.draft_model and not args.systemd:
            command[command.index('--entrypoint'):command.index('--entrypoint')] = [
                '--volume', f'{args.draft_model.resolve()}:/models/draft.gguf:ro,Z']
            command += ['--spec-type', 'draft-simple', '--model-draft', '/models/draft.gguf']
        if args.vision_model and not args.systemd:
            command[command.index('--entrypoint'):command.index('--entrypoint')] = [
                '--volume', f'{args.vision_model.resolve()}:/models/projector.gguf:ro,Z']
            command += ['--mmproj', '/models/projector.gguf']
        try:
            if args.systemd:
                start_quadlet(services, root, args, bridge, name, alias, key_file, model_digest)
            else:
                subprocess.run(command, check=True)
            address = subprocess.check_output(['podman', 'port', name, '8080/tcp'], text=True).strip()
            backend = 'http://' + address
            wait_until_ready(backend, request)
            runtime_info = subprocess.check_output(['podman', 'logs', name], stderr=subprocess.STDOUT, text=True)
            offload = next((line for line in runtime_info.splitlines()
                            if re.search(r'offloaded [1-9][0-9]*/[0-9]+ layers', line)), None)
            if offload is None or not re.search(r'Vulkan\d+.*(?:Radeon|gfx1151|RADV)', runtime_info, re.IGNORECASE):
                raise RuntimeError('llama.cpp did not confirm Radeon offload')
            assert request(backend + '/v1/models')[0] == 401
            status, models = request(backend + '/v1/models', backend_key)
            assert status == 200 and [model['id'] for model in json.loads(models)['data']] == [alias]
            config = {'port': int(address.rsplit(':', 1)[1]), 'model_alias': alias}
            with patch.object(bridge.runtime, 'validated', side_effect=lambda candidate: candidate), \
                 patch.object(bridge, 'console_observe', return_value={'config': config}), \
                 patch.object(bridge, 'console_backend_key', return_value=backend_key):
                benchmark = bridge.console_benchmark({'config': config, 'pci': pci})
            assert benchmark['output_tokens'] > 0 and benchmark['ttft_ms'] is not None
            pid = subprocess.check_output(['podman', 'inspect', '--format', '{{.State.Pid}}', name], text=True).strip()
            hierarchy = Path(f'/proc/{pid}/cgroup').read_text().removeprefix('0::').strip()
            memory = Path('/sys/fs/cgroup') / hierarchy.lstrip('/') / 'memory.current'
            try:
                benchmark['runtime_memory_bytes'] = int(memory.read_text())
            except OSError:
                pass

            app = root / 'bifrost'
            app.mkdir(mode=0o700)
            (app / 'config.json').write_text(json.dumps(gateway.configuration(config['port'])))
            with socket.socket() as endpoint:
                endpoint.bind(('127.0.0.1', 0))
                port = endpoint.getsockname()[1]
            origin = f'http://127.0.0.1:{port}'
            env = dict(PATH='/usr/bin:/usr/sbin', HOME=str(app), GOMEMLIMIT='450MiB',
                       AI_BOX_BACKEND_KEY=backend_key, AI_BOX_BIFROST_KEY=client_key,
                       AI_BOX_BIFROST_ADMIN_PASSWORD=secrets.token_hex(32),
                       AI_BOX_BIFROST_ENCRYPTION_KEY=secrets.token_hex(16))
            with tempfile.TemporaryFile() as logs:
                process = subprocess.Popen([gateway.BINARY, '-app-dir', str(app), '-host', '127.0.0.1',
                                            '-port', str(port), '-log-level', 'warn'],
                                           cwd=app, env=env, stdout=logs, stderr=logs, umask=0o077)
                try:
                    wait_until_ready(origin, request, process)
                    assert request(origin + '/v1/models', backend_key)[0] in (401, 403)
                    status, models = request(origin + '/v1/models', client_key)
                    assert status == 200 and alias.encode() in models
                    prompt = {'model': 'local/' + alias, 'messages': [{'role': 'user', 'content': 'Say hello.'}],
                              'max_tokens': 16, 'stream': True}
                    status, stream = request(origin + '/v1/chat/completions', client_key, prompt)
                    assert status == 200 and b'[DONE]' in stream and b'"delta"' in stream
                    if args.vision_model:
                        def chunk(kind, data):
                            return struct.pack('>I', len(data)) + kind + data + struct.pack('>I', zlib.crc32(kind + data))
                        raw = b''.join(b'\x00' + b'\xff\x00\x00' * 64 for _ in range(64))
                        png = (b'\x89PNG\r\n\x1a\n' + chunk(b'IHDR', struct.pack('>IIBBBBB', 64, 64, 8, 2, 0, 0, 0))
                               + chunk(b'IDAT', zlib.compress(raw)) + chunk(b'IEND', b''))
                        picture = 'data:image/png;base64,' + base64.b64encode(png).decode()
                        vision = {'model': 'local/' + alias, 'messages': [{'role': 'user', 'content': [
                            {'type': 'text', 'text': 'What is the main color in this image? Answer in one word.'},
                            {'type': 'image_url', 'image_url': {'url': picture}}]}], 'max_tokens': 24, 'temperature': 0}
                        status, response = request(origin + '/v1/chat/completions', client_key, vision)
                        assert status == 200
                        vision_answer = json.loads(response)['choices'][0]['message']['content'].strip()
                        assert re.search(r'\bred\b', vision_answer, re.IGNORECASE), vision_answer
                finally:
                    process.terminate()
                    process.wait(timeout=10)
            if args.draft_model or args.vision_model:
                draft_logs = subprocess.check_output(['podman', 'logs', name], stderr=subprocess.STDOUT, text=True)
                args.report.with_suffix('.runtime.log').write_text(draft_logs)
                if args.draft_model and (not re.search(r'"speculative"\s*:\s*true', draft_logs)
                        or 'called impl draft-simple' not in draft_logs):
                    raise RuntimeError('runtime did not report an active draft-simple decoding operation')
                if args.vision_model and ('mtmd_backends: using Vulkan' not in draft_logs
                                          or 'image decoded (batch' not in draft_logs):
                    raise RuntimeError('runtime did not report GPU image encoding')
            report = {'image': args.image, 'model_sha256': model_digest, 'model_bytes': args.model.stat().st_size,
                      'started_ready': True, 'context_tokens': 4096, 'concurrency': 1,
                      'timestamp': dt.datetime.now(dt.timezone.utc).isoformat(),
                      'pci': pci, 'kernel': os.uname().release, 'gfx_target': 'gfx1151',
                      'selinux': subprocess.check_output(['getenforce'], text=True).strip(),
                      'power_scope': 'SoC (amdgpu power1_average), watts',
                      'mode': ('generated backend Quadlet under uCore user systemd, loopback Bifrost' if args.systemd
                               else 'isolated direct runtime and Bifrost, no systemd or console'),
                      'gpu_offload': offload, 'gateway_streaming': True, 'benchmark': benchmark}
            if args.draft_model:
                report.update(draft_sha256=args.draft_sha256, draft_bytes=args.draft_model.stat().st_size,
                              speculative_slot_reported=True, draft_simple_invoked=True)
            if args.vision_model:
                report.update(vision_sha256=args.vision_sha256, vision_bytes=args.vision_model.stat().st_size,
                              gateway_image_request_recognized_red=True, gpu_image_encoding_reported=True)
            args.report.write_text(json.dumps(report, indent=2) + '\n')
            print('PASS: gfx1151 offload, authenticated model identity, fixed sensor benchmark and Bifrost SSE')
        except Exception:
            logs = subprocess.run(['podman', 'logs', name], capture_output=True, text=True)
            args.report.with_suffix('.runtime.log').write_text(logs.stdout + logs.stderr)
            raise
        finally:
            services.close()
            subprocess.run(['podman', 'rm', '--force', '--ignore', name], check=True, capture_output=True)


if __name__ == '__main__':
    main()
