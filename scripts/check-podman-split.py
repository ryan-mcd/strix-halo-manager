#!/usr/bin/env python3
"""Exercise the shipped kube-play split against a temporary rootless Podman store."""
import argparse
from contextlib import ExitStack
import http.client
import json
import os
from pathlib import Path
import secrets
import socket
import stat
import subprocess
import tempfile

from podman_fixture import (ROOT, NGINX, inference, inspect, output, render_manifests,
                            reserve_ports, run, start_bifrost, stop_process, wait_for)
from smoke import body, new_client, request

MANAGER = 'localhost/strix-manager:split-fixture'
PROVIDER = 'localhost/strix-provider:split-fixture'


def root_view(container):
    assert container['State']['Running'] and container['State']['Pid'] > 0, container['Name']
    return Path('/proc') / str(container['State']['Pid']) / 'root'


def device(view, path):
    target = view / path.lstrip('/')
    return target.exists() and stat.S_ISCHR(target.stat().st_mode)


def check_mounts(store, root):
    console = inspect(store, 'strix-direct-console')
    controller = inspect(store, 'strix-direct-controller')
    gateway = inspect(store, 'strix-direct-gateway')
    expected = {
        'console': {
            '/secrets/operator': 'secrets/operator',
            '/secrets/viewer': 'secrets/viewer',
            '/secrets/controller': 'secrets/controller',
            '/etc/strix/controller-ca.pem': 'controller-tls/ca.pem',
        },
        'controller': {
            '/etc/strix/backend.json': 'backend.json',
            '/etc/strix/catalog.json': 'catalog.json',
            '/state': 'state',
            str(root / 'api'): 'api',
            str(root / 'journal'): 'journal',
            str(root / 'models'): 'models',
            str(root / 'offline'): 'offline',
            str(root / 'hub-ca.pem'): 'hub-ca.pem',
            str(root / 'secrets/gateway'): 'secrets/gateway',
            str(root / 'secrets/provider'): 'secrets/provider',
            '/secrets/controller': 'secrets/controller',
            '/etc/strix/controller.pem': 'controller-tls/server.pem',
            '/secrets/controller-tls-key.pem': 'controller-tls/server-key.pem',
        },
        'gateway': {
            '/secrets/gateway': 'secrets/gateway',
            '/secrets/provider': 'secrets/provider',
        },
    }
    writable = {'/state', str(root / 'journal'), str(root / 'models')}
    socket_path = str(root / 'api/podman.sock').lstrip('/')
    for role, item in (('console', console), ('controller', controller), ('gateway', gateway)):
        view = root_view(item)
        mounts = {mount['Destination']: (mount['Source'], mount['RW']) for mount in item['Mounts']}
        assert mounts == {dest: (str(root / source), dest in writable)
                          for dest, source in expected[role].items()}, (role, mounts)
        assert all(device(view, path) == (role == 'controller')
                   for path in ('/dev/kfd', '/dev/dri/renderD128')), (role, item['HostConfig'].get('Devices'))
        with socket.socket(socket.AF_UNIX) as probe:
            probe.settimeout(3)
            if role == 'controller':
                probe.connect(str(view / socket_path))
                probe.sendall(b'GET /_ping HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n')
                with probe.makefile('rb') as reply:
                    assert reply.readline().startswith(b'HTTP/1.1 200'), role
            else:
                try:
                    probe.connect(str(view / socket_path))
                except FileNotFoundError:
                    pass
                else:
                    raise AssertionError(f'{role} reached the engine socket')
    print('PASS: inspected running mounts and device nodes. The controller reached the rootless socket from its filesystem view, and the socket was absent in the console and gateway.')


def prepare(work, ports, provider_image):
    root = work / 'app'
    _, controller, _, control, provider, proxy, _ = ports
    origin = f'http://127.0.0.1:{proxy}'
    run('python3', ROOT / 'scripts/prepare-podman-smollm.py',
        '--root', root, '--socket', root / 'api/podman.sock', '--installation', 'fixture',
        '--origin', origin, '--controller-port', str(controller), '--provider-port', str(provider),
        '--gateway-control-port', str(control), '--image', MANAGER)
    catalog = json.loads((ROOT / 'fixtures/catalog.json').read_text())
    model, runtime = catalog['models'][0], catalog['runtimes'][0]
    model['format'], model['files'][0]['path'] = 'gguf', 'model.gguf'
    runtime.update(adapter='ai_box_gguf_v1', formats=['gguf'], image=provider_image)
    profiles = [
        {'schema': 1, 'id': alias, 'model': model['reference'], 'runtime': runtime['reference'],
         'alias': alias, 'settings': {'context': context}}
        for alias, context in [('fixture-a', 2048), ('fixture-b', 1024)]
    ]
    source = root / 'offline' / model['reference']['id'] / model['reference']['revision']
    source.mkdir(parents=True)
    (source / 'model.gguf').write_bytes((ROOT / 'fixtures/model.bin').read_bytes())
    config = json.loads((root / 'backend.json').read_text())
    config.update(operator_hub_gguf=False,
                  plans=[{'profile': profile, 'model': model, 'runtime': runtime} for profile in profiles])
    (root / 'catalog.json').write_text(json.dumps(catalog))
    (root / 'backend.json').write_text(json.dumps(config))
    render_manifests(root, ports, MANAGER, proxy_image='localhost/strix-proxy:split-fixture')
    return root, origin, model, profiles


def lifecycle(store, root, origin, model, profiles, ports, bifrost, stack):
    _, controller, gateway, control, provider, _, bifrost_port = ports
    client = new_client()
    check_mounts(store, root)
    for port in (controller, gateway, control):
        listeners = [line.split()[1] for line in Path('/proc/net/tcp').read_text().splitlines()[1:]
                     if line.split()[3] == '0A' and int(line.split()[1].split(':')[1], 16) == port]
        assert listeners == [f'0100007F:{port:04X}'], (port, listeners)
    assert request(f'https://127.0.0.1:{controller}', new_client(root / 'controller-tls/ca.pem'),
                   '/internal/v1/status')[0] == 401
    run(*store, 'exec', 'strix-direct-controller', '/strix-manager', 'healthcheck', 'controller')
    run(*store, 'exec', 'strix-direct-console', '/strix-manager', 'healthcheck')

    def login():
        token = (root / 'secrets/operator').read_text()
        assert body(request(origin, client, '/api/v1/login', {'token': token}), 200)['role'] == 'operator'

    def get_status():
        return body(request(origin, client, '/api/v1/status'), 200)

    def queue(action, **data):
        return body(request(origin, client, '/api/v1/jobs', {'action': action, **data}, secrets.token_hex(16)), 202)['job_id']

    def wait_job(job_id):
        def completed():
            log = body(request(origin, client, f'/api/v1/jobs/{job_id}/log'), 200)
            job = log['job']
            if job['phase'] in ('failed', 'cancelled', 'succeeded'):
                assert job['phase'] == 'succeeded', log
                return job
        return wait_for(completed, f'job {job_id} to succeed', timeout=100)

    login()
    wait_job(queue('import', model=model['reference']))
    for profile in profiles:
        body(request(origin, client, '/api/v1/profiles', profile), 201)
    first, second = [profile['alias'] for profile in profiles]
    wait_job(queue('activate', profile=first))
    provider_key = (root / 'secrets/provider').read_text()
    status, data = inference(gateway, provider_key)
    assert status == 200 and json.loads(data)['data'][0]['id'] == first, (status, data)
    running = inspect(store, 'strix-fixture')
    assert all(device(root_view(running), path) for path in ('/dev/kfd', '/dev/dri/renderD128'))
    assert {mount['Destination']: mount['RW'] for mount in running['Mounts']} == {
        '/models': False, '/run/secrets/ai-box-api-key': False,
    }, running['Mounts']
    assert get_status()['deployment']['active'] == first
    upstream_port, upstream_key, model_name = gateway, provider_key, first
    if bifrost:
        upstream_port, upstream_key = start_bifrost(root.parent, bifrost_port, gateway, provider_key,
                                                   [first, second], stack)
        model_name = 'local/' + first
        wait_for(lambda: inference(upstream_port, upstream_key, '/health')[0] == 200, 'Bifrost')

    assert inference(provider, provider_key, '/fixture/hold', {})[0] == 204
    connection = http.client.HTTPConnection('127.0.0.1', upstream_port, timeout=20)
    controller_id = inspect(store, 'strix-direct-controller')['State']['Pid']
    gateway_id = inspect(store, 'strix-direct-gateway')['State']['Pid']
    try:
        connection.request('POST', '/v1/chat/completions',
                           json.dumps({'model': model_name, 'stream': True, 'max_tokens': 8,
                                       'messages': [{'role': 'user', 'content': 'Say hello.'}]}),
                           {'Authorization': f'Bearer {upstream_key}', 'Content-Type': 'application/json'})
        response = connection.getresponse()
        assert response.status == 200, response.status
        for line in response:
            if b'before-restart' in line:
                break
        else:
            raise AssertionError('missing initial stream chunk')
        run(*store, 'restart', '--time', '4', 'strix-direct-console', stdout=subprocess.DEVNULL)
        wait_for(lambda: request(origin, client, '/healthz')[0] == 204, 'console recovery')
        login()
        assert get_status()['deployment']['active'] == first
        assert inspect(store, 'strix-direct-controller')['State']['Pid'] == controller_id
        assert inspect(store, 'strix-direct-gateway')['State']['Pid'] == gateway_id
        switched = queue('activate', profile=second)
        wait_for(lambda: inference(gateway, provider_key)[0] == 503, 'gateway to close admission for the switch')
        still_running = inspect(store, 'strix-fixture')
        assert still_running['Id'] == running['Id'] and still_running['State']['Running']
        assert inference(provider, provider_key, '/fixture/release', {})[0] == 204
        tail = response.read(64 * 1024)
        assert b'after-restart' in tail and b'[DONE]' in tail, tail
    finally:
        connection.close()

    wait_job(switched)
    assert get_status()['deployment']['active'] == second
    assert inspect(store, 'strix-fixture')['Id'] != running['Id']
    status, data = inference(gateway, provider_key)
    assert status == 200 and json.loads(data)['data'][0]['id'] == second, (status, data)
    if bifrost:
        status, data = inference(upstream_port, upstream_key, '/v1/chat/completions', {
            'model': 'local/' + second, 'stream': True, 'max_tokens': 8,
            'messages': [{'role': 'user', 'content': 'Say hello.'}],
        })
        assert status == 200 and b'after-restart' in data and b'[DONE]' in data, (status, data)
    wait_job(queue('stop'))
    assert subprocess.run([*store, 'container', 'exists', 'strix-fixture'], timeout=15).returncode == 1
    assert inference(gateway, provider_key)[0] == 503
    assert get_status()['deployment']['active'] is None
    print('PASS: import, activate, stream across a console restart, drain, switch, and stop'
          + (' through the temporary Bifrost route' if bifrost else ' through the gateway'))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('image', type=Path, help='manager OCI archive built from this checkout')
    parser.add_argument('--bifrost', action='store_true', help='also run the installed Bifrost binary on a temporary loopback port')
    args = parser.parse_args()
    if os.getuid() == 0:
        parser.error('run this fixture with the rootless Podman account')
    archive = args.image.resolve(strict=True)
    work = Path(tempfile.mkdtemp(prefix='sx5-')).resolve()
    store = ['podman', '--root', str(work / 'storage'), '--runroot', str(work / 'run'), '--storage-driver', 'vfs']
    try:
        with ExitStack() as stack:
            for name in ('storage', 'run', 'provider'):
                (work / name).mkdir()
            run('python3', ROOT / 'scripts/check-builder-artifacts.py', '--image-only', archive)
            manager_id = output(*store, 'pull', '--quiet', f'oci-archive:{archive}')
            run(*store, 'tag', manager_id, MANAGER)
            nginx_id = output('podman', 'image', 'inspect', '--format', '{{.Id}}', NGINX)
            run('podman', 'save', '--format', 'docker-archive', '-o', work / 'nginx.tar', NGINX)
            run(*store, 'load', '-i', work / 'nginx.tar', stdout=subprocess.DEVNULL)
            run(*store, 'tag', nginx_id, 'localhost/strix-proxy:split-fixture')
            provider_build = work / 'provider'
            (provider_build / 'fixture.rs').write_bytes((ROOT / 'fixtures/podman-provider.rs').read_bytes())
            run('podman', 'run', '--rm', '--pull=never', '--network', 'none', '--userns', 'keep-id',
                '--user', f'{os.getuid()}:{os.getgid()}', '-v', f'{provider_build}:/work:Z',
                '-w', '/work', '--entrypoint', 'rustc', 'localhost/strix-builder:musl-fixed',
                '--edition', '2024', '--target', 'x86_64-unknown-linux-musl', '-O', 'fixture.rs', '-o', 'fixture')
            (provider_build / 'Containerfile').write_text(
                'FROM scratch\nCOPY fixture /usr/bin/llama-server\nENTRYPOINT ["/usr/bin/llama-server"]\n')
            run(*store, 'build', '--quiet', '--network', 'none', '-t', PROVIDER, provider_build)
            digest = output(*store, 'image', 'inspect', '--format', '{{.Digest}}', PROVIDER)
            repository = PROVIDER.rsplit(':', 1)[0]
            ports = reserve_ports()
            root, origin, model, profiles = prepare(work, ports, f'{repository}@{digest}')
            log = stack.enter_context((work / 'service.log').open('wb'))
            socket_path = root / 'api/podman.sock'
            service = subprocess.Popen([*store, 'system', 'service', '--time', '0', f'unix://{socket_path}'],
                                       stdout=log, stderr=log)
            stack.callback(stop_process, service)
            wait_for(socket_path.is_socket, 'the disposable rootless Podman socket')
            assert output(*store, 'info', '--format', '{{.Host.Security.Rootless}}') == 'true'
            for name in ('app.kube.yaml', 'proxy-http.kube.yaml'):
                run(*store, 'kube', 'play', root / name)
            wait_for(lambda: request(origin, new_client(), '/healthz')[0] == 204, 'nginx and console')
            wait_for(lambda: request(f'https://127.0.0.1:{ports[1]}',
                                     new_client(root / 'controller-tls/ca.pem'), '/internal/v1/status')[0] == 401,
                     'the authenticated controller API')
            lifecycle(store, root, origin, model, profiles, ports, args.bifrost, stack)
    except BaseException:
        for role in ('strix-direct-controller', 'strix-direct-console', 'strix-direct-gateway', 'strix-proxy-nginx', 'strix-fixture'):
            print(f'{role}:', flush=True)
            subprocess.run([*store, 'logs', '--tail', '12', role], check=False, timeout=10)
        for name in ('service.log', 'bifrost.log'):
            log = work / name
            if log.exists():
                print(f'{name}:\n{log.read_text()[-4000:]}')
        raise
    finally:
        # The custom store is used exclusively by this fixture.
        for pod in ('strix-proxy', 'strix-direct'):
            subprocess.run([*store, 'pod', 'rm', '--force', '--ignore', pod], check=False, timeout=40,
                           stdout=subprocess.DEVNULL)
        subprocess.run([*store, 'rm', '--force', '--all', '--time', '1'], check=False, timeout=40,
                       stdout=subprocess.DEVNULL)
        subprocess.run(['podman', 'unshare', 'rm', '-rf', '--', str(work)], check=True, timeout=40)


if __name__ == '__main__':
    main()
