"""Helpers for disposable rootless Podman deployments and their Bifrost routes."""
from contextlib import ExitStack
import http.client
import importlib.util
import json
import os
from pathlib import Path
import re
import secrets
import socket
import subprocess
import time

ROOT = Path(__file__).resolve().parents[1]
NGINX = ('docker.io/nginxinc/nginx-unprivileged@'
         'sha256:f5116ed4606f3eb015dd4a8e28cb9b351476dc0ad4bc6e9f93b19cec130cdf03')


def run(*args, **kwargs):
    return subprocess.run(args, check=True, text=True, timeout=120, **kwargs)


def output(*args):
    return run(*args, stdout=subprocess.PIPE).stdout.strip()


def wait_for(check, description, timeout=30):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            result = check()
            if result:
                return result
        except OSError:
            pass
        time.sleep(.1)
    raise RuntimeError(f'timed out waiting for {description}')


def reserve_ports(count=7):
    with ExitStack() as stack:
        sockets = [stack.enter_context(socket.socket()) for _ in range(count)]
        for listener in sockets:
            listener.bind(('127.0.0.1', 0))
        return [listener.getsockname()[1] for listener in sockets]


def inspect(store, name):
    return json.loads(output(*store, 'container', 'inspect', name))[0]


def stop_process(process):
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=10)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=5)


def start_bifrost(work, port, gateway_port, provider_key, aliases, stack):
    spec = importlib.util.spec_from_file_location('fixture_bifrost', '/usr/share/ai-box/bifrost.py')
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    directory = work / 'bifrost'
    directory.mkdir(mode=0o700)
    config = module.configuration(gateway_port)
    config['providers']['local']['keys'][0]['models'] = aliases
    config['governance']['virtual_keys'][0]['provider_configs'][0]['allowed_models'] = aliases
    (directory / 'config.json').write_text(json.dumps(config))
    key = 'sk-bf-' + secrets.token_hex(32)
    env = {
        'PATH': os.defpath, 'GOMEMLIMIT': '450MiB',
        'AI_BOX_BACKEND_KEY': provider_key, 'AI_BOX_BIFROST_KEY': key,
        'AI_BOX_BIFROST_ADMIN_PASSWORD': secrets.token_hex(32),
        'AI_BOX_BIFROST_ENCRYPTION_KEY': secrets.token_hex(16),
    }
    log = stack.enter_context((work / 'bifrost.log').open('wb'))
    process = subprocess.Popen([module.BINARY, '-app-dir', str(directory), '-host', '127.0.0.1',
                                '-port', str(port), '-log-level', 'warn'], cwd=directory,
                               env=env, umask=0o077, stdout=log, stderr=log)
    stack.callback(stop_process, process)
    return port, key


def inference(port, key, path='/v1/models', payload=None, *, timeout=20):
    connection = http.client.HTTPConnection('127.0.0.1', port, timeout=timeout)
    headers = {'Authorization': f'Bearer {key}'}
    if payload is not None:
        headers['Content-Type'] = 'application/json'
    try:
        connection.request('GET' if payload is None else 'POST', path,
                           None if payload is None else json.dumps(payload), headers)
        response = connection.getresponse()
        return response.status, response.read()
    finally:
        connection.close()


def render_manifests(root, ports, manager_image, *, app_name='strix-direct',
                     proxy_name='strix-proxy', proxy_image=NGINX,
                     driver_image='localhost/strix-podman-driver:test', driver_port=8092):
    console, controller, gateway, control, provider, proxy, _ = ports
    origin = f'http://127.0.0.1:{proxy}'
    deployment = ROOT / 'deploy/podman'
    config = json.loads((root / 'backend.json').read_text())
    for filename, replacements in (
        ('app.kube.yaml', {
            'name: strix-direct': f'name: {app_name}',
            'ghcr.io/ryan-mcd/strix-halo-manager:test': manager_image,
            'localhost/strix-podman-driver:test': driver_image,
            'YOUR-INSTALLATION': config['installation_id'],
            "STRIX_DRIVER_HUB_DISCOVERY, value: '1'":
                f"STRIX_DRIVER_HUB_DISCOVERY, value: '{int(config.get('operator_hub_gguf', False))}'",
            'http://YOUR-HOST:8080': origin,
            **{f'127.0.0.1:{old}': f'127.0.0.1:{new}' for old, new in
               [(8090, console), (8091, controller), (8092, driver_port),
                (18081, gateway), (19091, control), (18080, provider)]},
        }),
        ('proxy-http.kube.yaml', {NGINX: proxy_image, 'name: strix-proxy': f'name: {proxy_name}'}),
    ):
        text = (deployment / filename).read_text().replace('/var/home/YOU/strix-direct', str(root))
        text = text.replace('runAsUser: 1000', f'runAsUser: {os.getuid()}')
        text = text.replace('runAsGroup: 1000', f'runAsGroup: {os.getgid()}')
        # Substitute complete literals in one pass so assigned ports cannot be replaced again.
        pattern = '|'.join(map(re.escape, replacements))
        (root / filename).write_text(re.sub(pattern, lambda match: replacements[match[0]], text))
    nginx = ((deployment / 'nginx-http.conf').read_text()
             .replace('listen 8443;', f'listen 127.0.0.1:{proxy};')
             .replace('127.0.0.1:8090', f'127.0.0.1:{console}'))
    (root / 'nginx-http.conf').write_text(nginx)
