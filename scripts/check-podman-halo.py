#!/usr/bin/env python3
"""Verify the rootless split on the physical Halo using approved offline GGUFs."""
import argparse
from contextlib import ExitStack
import json
import os
from pathlib import Path
import re
import secrets
import signal
import socket
import socketserver
import subprocess
import sys
import threading
import time

import podman_fixture as fixture
from smoke import body, new_client, request

ROOT = fixture.ROOT
ENGINE = ('docker.io/kyuz0/amd-strix-halo-toolboxes@'
          'sha256:c76750126c1adde03f0e6b1b3bce9497d4619bf6f5884a7b58d86724610cfe20')
AMD = Path('/sys/class/drm/renderD128/device')
REPRESENTATIVE = (
    ('qwen25-3b-q8', 'Qwen2.5 3B Instruct', 'Qwen2', 'Q8_0',
     3285476512, '12491ec9f03aab7f0b96cdb7742695e6583d17ee129de48332d04b9cf6acd960', 16384, 36864),
    ('qwen38-27b-q4', 'Qwen3.8 27B', 'Qwen3.5', 'UD-Q4_K_XL',
     17659407264, '2a5f3565f39cf885103da591182c1266da64745737b42b452fd3e675369f1211', 32768, 262144),
)


def podman(*args, **kwargs):
    return fixture.run('podman', *args, **kwargs)


def inspect(name):
    return fixture.inspect(['podman'], name)


def memory():
    fields = ('MemTotal', 'MemAvailable', 'SwapFree')
    sample = {key: int(value.split()[0]) * 1024 for line in Path('/proc/meminfo').read_text().splitlines()
              for key, value in [line.split(':', 1)] if key in fields}
    for field in ('mem_info_gtt_total', 'mem_info_gtt_used', 'mem_info_vram_total', 'mem_info_vram_used'):
        sample[field] = int((AMD / field).read_text())
    return sample


def drm_clients(pid):
    clients = {}
    for path in (Path('/proc') / str(pid) / 'fdinfo').iterdir():
        try:
            info = dict(line.split(':', 1) for line in path.read_text().splitlines() if ':' in line)
        except FileNotFoundError:
            continue
        if info.get('drm-driver', '').strip() == 'amdgpu':
            client = info['drm-client-id'].strip()
            clients[client] = {key: value.strip() for key, value in info.items()
                               if key.startswith(('drm-engine-', 'drm-memory-', 'drm-resident-'))}
    return clients


def gpu_time_ns(clients):
    return sum(int(value.split()[0]) for client in clients.values() for key, value in client.items()
               if key in ('drm-engine-compute', 'drm-engine-gfx'))


def trace(event, **extra):
    print(json.dumps({'event': event, 'utc': time.strftime('%Y-%m-%dT%H:%M:%SZ', time.gmtime()),
                      **extra}), flush=True)


class SamplingRelay(socketserver.StreamRequestHandler):
    """Forward the manager's single-request HTTP connections to its Podman service."""

    def handle(self):
        request_line = self.rfile.readline(8192)
        if not request_line:
            return
        header = bytearray(request_line)
        size = 0
        while line := self.rfile.readline(8192):
            header.extend(line)
            if line == b'\r\n':
                break
            if line.lower().startswith(b'content-length:'):
                size = int(line.split(b':', 1)[1])
        payload = self.rfile.read(size)
        method, path, _ = request_line.decode('ascii').split()
        if method == 'POST' and (match := re.fullmatch(
                r'/v4\.0\.0/libpod/containers/(?:(?P<id>[a-f0-9]{64})/)?(?P<action>create|start|stop)(?:\?.*)?', path)):
            extra = match.groupdict()
            if extra['action'] == 'create':
                args = json.loads(payload)['command']
                extra['alias'] = args[args.index('--alias') + 1]
            trace('before_engine_request', **extra, memory=memory())
        if method == 'DELETE' and (match := re.fullmatch(r'/v4\.0\.0/libpod/containers/([a-f0-9]{64})', path)):
            container = match[1]
            with (self.server.work / f'provider-{container}.log').open('w') as log:
                try:
                    subprocess.run(['podman', 'logs', '--tail', '150', container], stdout=log,
                                   stderr=subprocess.STDOUT, timeout=2, check=False)
                except subprocess.TimeoutExpired:
                    log.write('Timed out reading the provider log before removal.\n')
            trace('before_engine_request', action='remove', id=container, memory=memory())
        with socket.socket(socket.AF_UNIX) as upstream:
            upstream.settimeout(105)
            upstream.connect(str(self.server.upstream))
            upstream.sendall(header)
            upstream.sendall(payload)
            while packet := upstream.recv(65536):
                self.wfile.write(packet)


def configure(work, ports, driver_port, install, image, driver_image, small, large):
    root = work / 'app'
    _, controller, _, control, provider, proxy, _ = ports
    origin = f'http://127.0.0.1:{proxy}'
    subprocess.run([sys.executable, ROOT / 'scripts/prepare-podman-smollm.py',
                    '--root', root, '--model', small, '--socket', root / 'api/podman.sock',
                    '--installation', install, '--origin', origin, '--controller-port', str(controller),
                    '--driver-port', str(driver_port), '--driver-image', driver_image,
                    '--gateway-control-port', str(control), '--provider-port', str(provider), '--image', image],
                   check=True, timeout=90)
    catalog = json.loads((root / 'catalog.json').read_text())
    config = json.loads((root / 'backend.json').read_text())
    config['operator_hub_gguf'] = False
    plans = [config['plans'][0]]
    for fields, source in zip(REPRESENTATIVE, large):
        alias, name, arch, quant, size, digest, context, kv = fields
        ref = {'id': alias, 'revision': digest}
        runtime = {
            **catalog['runtimes'][0],
            'reference': {**catalog['runtimes'][0]['reference'], 'id': 'llama-vulkan-halo'},
            'parameters': {'context': {**catalog['runtimes'][0]['parameters']['context'], 'max': 32768}},
        }
        model = {'schema': 1, 'reference': ref, 'name': name, 'architecture': arch,
                 'format': 'gguf', 'quantization': quant, 'tokenizer': alias, 'source': {'kind': 'offline'},
                 'files': [{'path': 'model.gguf', 'digest': digest, 'bytes': size, 'role': 'weights'}],
                 'estimated_kv_bytes_per_token': kv}
        profile = {'schema': 1, 'id': alias, 'model': ref, 'runtime': runtime['reference'],
                   'alias': alias, 'settings': {'context': context}}
        assert source.stat().st_size == size, source
        dest = root / 'offline' / alias / digest
        dest.mkdir(parents=True)
        # The authenticated import computes the weight SHA-256 again before publishing.
        subprocess.run(['cp', '--reflink=auto', '--', source, dest / 'model.gguf'], check=True, timeout=180)
        catalog['models'].append(model)
        if runtime not in catalog['runtimes']:
            catalog['runtimes'].append(runtime)
        plans.append({'model': model, 'runtime': runtime, 'profile': profile})
    config['plans'] = plans
    (root / 'catalog.json').write_text(json.dumps(catalog))
    (root / 'backend.json').write_text(json.dumps(config))
    fixture.render_manifests(root, ports, image, app_name=f'{install}-app', proxy_name=f'{install}-proxy',
                             driver_image=driver_image, driver_port=driver_port)
    return root, origin, plans


def do_lifecycle(work, root, origin, plans, ports, install, stack):
    _, _, gateway, _, _, _, bifrost_port = ports
    aliases = [p['profile']['alias'] for p in plans]
    key = (root / 'secrets/provider').read_text()
    bifrost_port, bifrost_key = fixture.start_bifrost(work, bifrost_port, gateway, key, aliases, stack)
    fixture.wait_for(lambda: fixture.inference(bifrost_port, bifrost_key, '/health')[0] == 200, 'Bifrost')
    client = new_client()
    fixture.wait_for(lambda: request(origin, client, '/healthz')[0] == 204, 'console behind nginx')
    token = (root / 'secrets/operator').read_text()
    assert body(request(origin, client, '/api/v1/login', {'token': token}), 200)['role'] == 'operator'
    provider = f'strix-{install}'

    def submit(action, **params):
        job_id = body(request(origin, client, '/api/v1/jobs', {'action': action, **params},
                              secrets.token_hex(16)), 202)['job_id']
        def done():
            log = body(request(origin, client, f'/api/v1/jobs/{job_id}/log'), 200)
            job = log['job']
            if job['phase'] in ('failed', 'cancelled', 'succeeded'):
                trace('job', action=action, request=params, log=log)
                assert job['phase'] == 'succeeded', log
                return job
        return fixture.wait_for(done, f'{action} job {job_id}', timeout=600)

    def serve(alias, label):
        status = body(request(origin, client, '/api/v1/status'), 200)
        assert status['deployment']['active'] == alias, status['deployment']
        running = inspect(provider)
        assert running['State']['Running']
        assert running['ImageDigest'] == ENGINE.split('@')[1], running['ImageDigest']
        pid = running['State']['Pid']
        status, response = fixture.inference(bifrost_port, bifrost_key)
        assert status == 200, (status, response)
        visible = [model['id'] for model in json.loads(response)['data']]
        # Bifrost can list configured models as well as the active provider model.
        assert alias in visible or f'local/{alias}' in visible, visible
        status, response = fixture.inference(gateway, key)
        assert status == 200 and [model['id'] for model in json.loads(response)['data']] == [alias], response
        gpu_before = drm_clients(pid)
        status, response = fixture.inference(bifrost_port, bifrost_key, '/v1/chat/completions', {
            'model': f'local/{alias}', 'stream': True, 'max_tokens': 64,
            'messages': [{'role': 'user', 'content': 'Reply with a short sentence about a mountain.'}],
            'temperature': 0,
        }, timeout=90)
        assert status == 200, (status, response)
        events = [line.removeprefix(b'data: ').strip() for line in response.splitlines()
                  if line.startswith(b'data: ')]
        assert b'[DONE]' in events, response
        chunks = [json.loads(event) for event in events if event != b'[DONE]']
        streamed_models = {chunk.get('model') for chunk in chunks}
        deltas = [choice.get('delta', {}) for chunk in chunks for choice in chunk.get('choices', [])]
        content_chunks = sum(any(delta.get(field) for field in ('content', 'reasoning', 'reasoning_content'))
                             for delta in deltas)
        assert streamed_models.intersection({alias, f'local/{alias}'}) and content_chunks > 0, chunks
        gpu_after = drm_clients(pid)
        gpu_delta = gpu_time_ns(gpu_after) - gpu_time_ns(gpu_before)
        assert gpu_delta > 0, (alias, gpu_before, gpu_after)
        log = podman('logs', provider, stdout=subprocess.PIPE, stderr=subprocess.STDOUT).stdout
        (work / f'{label}.log').write_text(log)
        gpu_lines = [line for line in log.splitlines() if re.search(
            r'ggml_vulkan|offload(ed|ing)|Vulkan0.*(buffer|used)|n_ctx\s*=', line, re.I)]
        trace('served', label=label, alias=alias, listed=visible, stream_models=sorted(
            val for val in streamed_models if val), chunks=content_chunks,
              id=running['Id'], image_digest=running['ImageDigest'],
              argv=running['Config']['Cmd'], memory=memory(), gpu_log=gpu_lines[:25],
              gpu_compute_ns=gpu_delta, gpu_after=gpu_after)
        return running['Id']

    previous = None
    for i, plan in enumerate(plans):
        model, profile = plan['model'], plan['profile']
        trace('approve', model=model['reference'], bytes=model['files'][0]['bytes'],
              context=profile['settings']['context'], engine=plan['runtime']['image'],
              alias=profile['alias'])
        submit('import', model=model['reference'])
        body(request(origin, client, '/api/v1/profiles', profile), 201)
        submit('activate', profile=profile['id'])
        current = serve(profile['alias'], ('baseline', 'before-switch', 'after-switch')[i])
        assert previous != current
        previous = current
    podman('restart', '--time', '5', f'{install}-app-controller')

    def read_ready():
        code, state, _ = request(origin, client, '/api/v1/status')
        return code == 200 and state['deployment']['active'] == aliases[-1]

    fixture.wait_for(read_ready, 'controller to recover the active profile')
    assert serve(aliases[-1], 'controller-recovered') == previous
    if len(plans) == 3:
        submit('rollback')
        assert serve(aliases[-2], 'rollback') != previous
    submit('stop')
    assert subprocess.run(['podman', 'container', 'exists', provider], timeout=15).returncode == 1
    assert fixture.inference(gateway, key)[0] == 503
    assert body(request(origin, client, '/api/v1/status'), 200)['deployment']['active'] is None
    trace('clean_stop', memory=memory())


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('image')
    parser.add_argument('--driver-image', default='localhost/strix-podman-driver:test')
    parser.add_argument('work', type=Path, help='private empty work directory for manifests and logs')
    parser.add_argument('smollm', type=Path)
    parser.add_argument('representative', type=Path, nargs='*', help='approved 3B and 27B GGUFs, in that order')
    args = parser.parse_args()
    if len(args.representative) not in (0, 2):
        parser.error('provide either the baseline model alone or both representative models')
    assert os.getuid() != 0 and fixture.output('podman', 'info', '--format', '{{.Host.Security.Rootless}}') == 'true'
    assert int((AMD / 'device').read_text(), 16) == 0x1586
    assert memory()['MemTotal'] > 100 * 1024**3
    work = args.work.resolve(strict=True)
    if any(work.iterdir()) or work.stat().st_uid != os.getuid() or work.stat().st_mode & 0o077:
        parser.error('work must be an empty directory accessible only to the rootless account')
    os.umask(0o077)
    install = 'halo-' + secrets.token_hex(4)
    *ports, driver_port = fixture.reserve_ports(8)
    for image in (args.image, args.driver_image, ENGINE, fixture.NGINX):
        trace('image', reference=image, ids=fixture.output('podman', 'image', 'inspect',
              '--format', '{{.Id}} {{.Digest}}', image))
    root, origin, plans = configure(work, ports, driver_port, install, args.image, args.driver_image,
                                    args.smollm, args.representative)
    with ExitStack() as stack:
        service_log = stack.enter_context((work / 'podman.log').open('wb'))
        upstream = root / 'api/engine.sock'
        engine = subprocess.Popen(['podman', 'system', 'service', '--time', '0', f'unix://{upstream}'],
                                  stdout=service_log, stderr=service_log)
        stack.callback(fixture.stop_process, engine)
        fixture.wait_for(upstream.is_socket, 'private rootless Podman service')
        with socketserver.ThreadingUnixStreamServer(str(root / 'api/podman.sock'), SamplingRelay) as relay:
            relay.upstream = upstream
            relay.work = work
            threading.Thread(target=relay.serve_forever, daemon=True).start()
            try:
                podman('kube', 'play', root / 'app.kube.yaml')
                podman('kube', 'play', root / 'proxy-http.kube.yaml')
                do_lifecycle(work, root, origin, plans, ports, install, stack)
            finally:
                # The installation suffix is randomly generated for this run.
                for name in (f'{install}-proxy', f'{install}-app'):
                    subprocess.run(['podman', 'pod', 'rm', '--force', '--ignore', name], check=False, timeout=40)
                subprocess.run(['podman', 'rm', '--force', '--ignore', f'strix-{install}'],
                               check=False, timeout=30)
                relay.shutdown()


if __name__ == '__main__':
    signal.signal(signal.SIGTERM, lambda number, _: sys.exit(128 + number))
    main()
