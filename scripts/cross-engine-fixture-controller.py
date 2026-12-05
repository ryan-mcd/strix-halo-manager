#!/usr/bin/env python3
"""Own only the two fixed runtime containers used by the cross-engine fixture."""
import json
import importlib.machinery
import importlib.util
import os
from pathlib import Path
import re
import shutil
import socket
import subprocess
import sys
import time
from unittest.mock import patch

root, carrier, socket_path, evidence = Path(sys.argv[1]), sys.argv[2], Path(sys.argv[3]), Path(sys.argv[4])
child = carrier + '-runtime'
images = {
    'llama': 'docker.io/kyuz0/amd-strix-halo-toolboxes@sha256:c977bf628297ffd600d61c86caf0916dc977be7db5fe8d3b167b50a3d9e559e4',
    'vllm': 'localhost/strix-manager/vllm-rocm@sha256:ad16d4c13b1a51f0318d7d5133151df865340c8a7e5ffdf64800ee771762ada0',
}
epoch = 0
current_adapter = None
run_number = 0
mode = os.environ.get('STRIX_FIXTURE_SYSTEMD', '0')
systemd = mode == '1'
quadlet = mode == 'quadlet'
unit = child + '.service'


def start_quadlet(adapter, alias):
    """Render the host adapter and adjust only the isolated test environment."""
    host = root / 'fixture/host/system_files/usr'
    loader = importlib.machinery.SourceFileLoader('fixture_ai_box', str(host / 'bin/ai-box'))
    runtime = importlib.util.module_from_spec(importlib.util.spec_from_loader(loader.name, loader))
    loader.exec_module(runtime)
    home = root / 'quadlet-home'
    models = home / '.local/share/ai-box/models'
    models.mkdir(parents=True, exist_ok=True)
    for engine in ('llama', 'vllm'):
        target = models / engine
        if not target.exists():
            shutil.copytree(root / (engine + '-model'), target)
    key = home / '.config/ai-box/api-key'
    key.parent.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(root / 'backend-key', key)
    key.chmod(0o600)
    config = {'image': images[adapter], 'model_dir': str(models / adapter),
              'model_file': 'model.gguf' if adapter == 'llama' else 'model.safetensors',
              'render_device': '/dev/dri/renderD128', 'port': 8080, 'context': 512,
              'memory_gib': 10, 'reserve_gib': 4, 'model_alias': alias}
    if adapter == 'llama':
        config['model_files'] = {'model.gguf': '2e8040ceae7815abe0dcb3540b9995eaa1fa0d2ca9e797d0a635ae4433c68c2d'}
    else:
        files = json.loads((root / 'fixture/model.json').read_text())['files']
        config.update(adapter='vllm_rocm_v1', parallel=1, gpu_memory_percent=5,
                      model_files={f['path']: f['digest'] for f in files},
                      model_sizes={f['path']: f['bytes'] for f in files},
                      model_roles={f['path']: f['role'] for f in files})
    with patch.object(Path, 'home', return_value=home):
        config = runtime.validated(config)
        runtime.verify_model_files(config)
        text = runtime.render(config, home)
    if adapter == 'vllm':
        roc = runtime.runtime_adapter()
        _, state, cache = roc.render_parts(config, home, key)
        state.mkdir(parents=True, exist_ok=True)
        cache.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(host / 'share/ai-box/console_runtime_entry.py', state / 'start.py')
    text = text.replace('Wants=ai-box-bifrost.service\n', '')
    text = text.replace('ContainerName=ai-box-llama', 'ContainerName=' + child)
    text = text.replace('Network=pasta:--no-map-gw,--map-guest-addr,none', 'Network=container:' + carrier)
    text = text.replace('PublishPort=127.0.0.1:8080:8080\n', '')
    text = text.replace('SecurityLabelType=strix_rocm.process', 'SecurityLabelDisable=true')
    if adapter == 'llama':
        text = text.replace('ReadOnly=true', 'SecurityLabelDisable=true\nReadOnly=true')
        text = text.replace('--no-webui --no-slots', '--no-webui --no-slots --verbosity 5')
    text = text.replace(':ro,Z', ':ro').replace(':/cache:Z', ':/cache')
    (evidence / f'quadlet-{adapter}.container').write_text(text)
    source, generated = root / 'quadlet-source', root / 'quadlet-generated'
    source.mkdir(exist_ok=True); generated.mkdir(exist_ok=True)
    (source / (child + '.container')).write_text(text)
    subprocess.run(['/usr/libexec/podman/quadlet', '-user', str(generated)], check=True,
                   env={**os.environ, 'QUADLET_UNIT_DIRS': str(source)}, capture_output=True)
    subprocess.run(['systemctl', '--user', 'link', '--runtime', str(generated / unit)], check=True,
                   capture_output=True)
    subprocess.run(['systemctl', '--user', 'start', unit], check=True, capture_output=True, timeout=25)


def podman(*args, check=True):
    result = subprocess.run(['podman', *args], text=True, capture_output=True)
    if check and result.returncode:
        raise RuntimeError('fixture Podman operation failed: ' + result.stderr[-1000:])
    return result


def running():
    result = podman('inspect', child, '--format', '{{.State.Running}}', check=False)
    return result.returncode == 0 and result.stdout.strip() == 'true'


def handle(request):
    global epoch, current_adapter, run_number
    operation = request.get('operation')
    if operation == 'status' and set(request) == {'operation'}:
        return {'running': running(), 'epoch': epoch}
    if operation == 'stop' and set(request) == {'operation'}:
        if current_adapter is not None:
            logs = podman('logs', child, check=False)
            (evidence / f'runtime-{run_number}-{current_adapter}.log').write_text(logs.stdout + logs.stderr)
            if current_adapter == 'llama' and 'offloaded 31/31 layers to GPU' not in logs.stdout + logs.stderr:
                raise ValueError('fixture llama.cpp did not report all model layers offloaded')
        if quadlet and current_adapter is not None:
            subprocess.run(['systemctl', '--user', 'stop', unit], check=True, timeout=25)
            (Path(os.environ['XDG_RUNTIME_DIR']) / 'systemd/user' / unit).unlink(missing_ok=True)
            subprocess.run(['systemctl', '--user', 'daemon-reload'], check=True, timeout=10)
        elif systemd and running():
            podman('stop', '--time', '5', child)
            # --collect can remove the unit as soon as its foreground process exits.
            subprocess.run(['systemctl', '--user', 'stop', unit], check=False,
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        podman('rm', '-f', '--ignore', child)
        current_adapter = None
        print(json.dumps({'event': 'stop'}), flush=True)
        return {'stopped': True}
    if operation != 'start' or set(request) != {'operation', 'adapter', 'alias'}:
        raise ValueError('unsupported fixture operation')
    adapter, alias = request['adapter'], request['alias']
    if adapter not in images or alias != 'chain-' + adapter or running():
        raise ValueError('invalid or conflicting fixture start')
    if not re.fullmatch(r'chain-(llama|vllm)', alias):
        raise ValueError('invalid fixture alias')
    podman('rm', '-f', '--ignore', child)
    common = ['run', '-d', '--name', child, '--pull=never', '--network', 'container:' + carrier,
              '--userns=keep-id', '--user', f'{os.getuid()}:{os.getgid()}', '--read-only',
              '--tmpfs', '/tmp:rw,size=1g', '--shm-size=1g', '--memory=10g', '--memory-swap=10g',
              '--pids-limit=512', '--cap-drop=all', '--security-opt=no-new-privileges',
              '--security-opt=label=disable', '--device', '/dev/dri/renderD128',
              '-e', 'HOME=/tmp', '-e', 'XDG_CACHE_HOME=/tmp/.cache',
              '-v', str(root / 'backend-key') + ':/run/fixture-key:ro']
    if adapter == 'llama':
        command = common + ['-v', str(root / 'llama-model') + ':/models:ro', '--entrypoint', '/usr/bin/llama-server',
                            images[adapter], '--model', '/models/model.gguf', '--metrics', '--alias', alias,
                            '--host', '0.0.0.0', '--port', '8080', '--ctx-size', '512', '--parallel', '1',
                            '--n-gpu-layers', '999', '--flash-attn', 'on', '--load-mode', 'none',
                            '--api-key-file', '/run/fixture-key', '--no-webui', '--no-slots', '--verbosity', '5']
    else:
        key = (root / 'backend-key').read_text().strip()
        command = common + ['--device', '/dev/kfd', '-e', 'HF_HUB_OFFLINE=1', '-e', 'TRANSFORMERS_OFFLINE=1',
                            '-e', 'HIP_VISIBLE_DEVICES=0', '-v', str(root / 'vllm-model') + ':/models:ro',
                            images[adapter], '--host', '0.0.0.0', '--port', '8080', '--model', '/models',
                            '--tokenizer', '/models', '--load-format', 'safetensors', '--served-model-name', alias,
                            '--max-model-len', '512', '--gpu-memory-utilization', '0.05', '--max-num-seqs', '1',
                            '--enforce-eager', '--api-key', key]
    if quadlet:
        start_quadlet(adapter, alias)
    elif systemd:
        # The unique transient unit owns the foreground container process.
        command.remove('-d')
        subprocess.run(['systemd-run', '--user', '--quiet', '--collect', '--unit', unit,
                        '--property=TimeoutStopSec=30', '--', 'podman', *command], check=True)
        deadline = time.monotonic() + 20
        while not running() and time.monotonic() < deadline:
            time.sleep(.1)
        if not running():
            raise RuntimeError('systemd-owned runtime container did not start')
    else:
        podman(*command)
    actual = podman('inspect', child, '--format', '{{.ImageDigest}}').stdout.strip()
    actual_id = podman('inspect', child, '--format', '{{.Image}}').stdout.strip()
    expected_id = podman('image', 'inspect', images[adapter], '--format', '{{.Id}}').stdout.strip()
    if actual_id != expected_id:
        podman('rm', '-f', '--ignore', child)
        raise ValueError('runtime container image ID differs from the selected image')
    print(json.dumps({'event': 'start', 'adapter': adapter, 'alias': alias,
                      'requested_digest': images[adapter].split('@', 1)[1],
                      'container_digest': actual, 'image_id': actual_id,
                      'manager': ('generated diagnostic Quadlet' if quadlet else
                                  'transient systemd unit' if systemd else 'fixture Podman controller')}), flush=True)
    current_adapter = adapter
    run_number += 1
    epoch = int(time.monotonic() * 1_000_000)
    return {'started': True}


with socket.socket(socket.AF_UNIX) as listener:
    listener.bind(str(socket_path))
    socket_path.chmod(0o777)
    listener.listen(8)
    while True:
        connection, _ = listener.accept()
        with connection, connection.makefile('rwb') as channel:
            try:
                raw = channel.readline(4097)
                if len(raw) > 4096:
                    raise ValueError('fixture request exceeds limit')
                result = {'ok': True, 'result': handle(json.loads(raw))}
            except Exception as error:
                result = {'ok': False, 'error': str(error)}
            channel.write((json.dumps(result) + '\n').encode())
            channel.flush()
