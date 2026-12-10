#!/usr/bin/env python3
"""Exercise the managed Qwen4 and MTP profile on a disposable Strix Halo stack."""

import argparse
from contextlib import ExitStack
import importlib.util
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import subprocess
import sys

import podman_fixture as fixture
from smoke import ROOT, body, new_client, request, stop_server


def load_check(name):
    spec = importlib.util.spec_from_file_location(name, ROOT / 'scripts' / name)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def approval(image):
    model = json.loads((ROOT / 'fixtures/strata-qwen4.model.json').read_text())
    reference = {'id': 'strata-qwen4-halo', 'revision': image.split('@sha256:')[1]}
    settings = {'context': 2048, 'memory_gib': 36, 'parallel': 1}
    limits = {'context': (512, 131072), 'memory_gib': (36, 124), 'parallel': (1, 8)}
    runtime = {
        'schema': 1, 'reference': reference, 'name': 'Strata Qwen4 HIP',
        'version': 'Control 0.1.78 and Qwen4 HIP 0.1.76', 'image': image,
        'adapter': 'strata_qwen4_hip_v1', 'target': 'gfx1151', 'formats': [model['format']],
        'capabilities': ['chat', 'api_metrics', 'prepared_pack'],
        'parameters': {
            key: {'label': key, 'min': limits[key][0], 'max': limits[key][1], 'default': value}
            for key, value in settings.items()
        },
    }
    alias = 'qwen4-35b-a3b-ud-q8_k_xl'
    return {'model': model, 'runtime': runtime, 'profile': {
        'schema': 1, 'id': alias, 'model': model['reference'], 'runtime': reference,
        'alias': alias, 'settings': settings,
    }}


def stage(model, prepared, offline):
    weights = prepared / 'models/models/qwen4-35b-a3b'
    pack = prepared / 'models/packs/qwen4-35b-a3b-ud-q8_k_xl'
    paths = {
        'dense.gguf': weights / 'trunk40-UD-Q8_K_XL.gguf',
        'ple.gguf': weights / 'Qwen4-35B-A3B-UD-Q6_K_XL-00002-of-00002.gguf',
        'expert-profile.bin': weights / 'expert-profile-40x256.bin',
    }
    revision = model['reference']
    directory = offline / revision['id'] / revision['revision']
    for file in model['files']:
        name = file['path']
        if name.startswith('pack/'):
            source = pack / name.removeprefix('pack/')
        elif name.startswith('draft/'):
            source = weights / 'mtp-rt' / name.removeprefix('draft/')
        else:
            source = paths[name]
        assert source.stat().st_size == file['bytes'], source
        dest = directory / name
        dest.parent.mkdir(parents=True, exist_ok=True, mode=0o755)
        fixture.run('cp', '--reflink=auto', '--', str(source), str(dest))
        dest.chmod(0o644)
    # Kubernetes uses the read-only offline source as its unprivileged worker UID.
    for parent, dirs, _ in os.walk(offline):
        for name in dirs:
            (Path(parent) / name).chmod(0o755)
    return directory


def probe(port, key, alias):
    code, raw = fixture.inference(port, key)
    assert code == 200 and [model['id'] for model in json.loads(raw)['data']] == [alias], raw
    payload = {
        'model': alias, 'temperature': 0, 'max_tokens': 16, 'stream': True,
        'messages': [{'role': 'user', 'content': 'What is 17 plus 25? Reply with only the number.'}],
    }
    code, stream = fixture.inference(port, key, '/v1/chat/completions', payload, timeout=90)
    assert code == 200, stream
    events = [line.removeprefix(b'data: ').strip() for line in stream.splitlines() if line.startswith(b'data: ')]
    assert events and events[-1] == b'[DONE]', stream
    chunks = [json.loads(event) for event in events[:-1]]
    assert chunks and all(chunk['model'] == alias for chunk in chunks), stream
    answer = ''.join(choice['delta'].get('content') or '' for chunk in chunks for choice in chunk['choices']).strip()
    assert re.fullmatch(r'42\.?', answer), stream
    payload.update(stream=False, max_tokens=112, messages=[{
        'role': 'user', 'content': 'List the integers 1 through 30 in order, separated by commas. Output only that list.',
    }])
    code, raw = fixture.inference(port, key, '/v1/chat/completions', payload, timeout=90)
    assert code == 200, raw
    result = json.loads(raw)
    assert result['model'] == alias, result
    numbers = [int(n) for n in re.findall(r'\d+', result['choices'][0]['message']['content'])]
    assert numbers == list(range(1, 31)), result
    timing = result['timings']
    assert 0 < timing['draft_n_accepted'] <= timing['draft_n'], result
    return {'alias': alias, 'answer': answer, 'stream_done': True, 'mtp': timing}


def exercise(origin, operator, gateway, key, plan, observe, restart, stopped):
    def connect():
        client = new_client()
        fixture.wait_for(lambda: request(origin, client, '/healthz')[0] == 204, 'console', timeout=90)
        assert body(request(origin, client, '/api/v1/login', {'token': operator}), 200)['role'] == 'operator'
        return client

    client = connect()

    def submit(action, **fields):
        job_id = body(request(origin, client, '/api/v1/jobs', {'action': action, **fields},
                              secrets.token_hex(16)), 202)['job_id']

        def finished():
            log = body(request(origin, client, f'/api/v1/jobs/{job_id}/log'), 200)
            phase = log['job']['phase']
            if phase in ('succeeded', 'failed', 'cancelled'):
                print(json.dumps({'action': action, 'job': log}), flush=True)
                assert phase == 'succeeded', log
                return True
        fixture.wait_for(finished, f'{action} job', timeout=1200)

    submit('import', model=plan['model']['reference'])
    body(request(origin, client, '/api/v1/profiles', plan['profile']), 201)
    alias = plan['profile']['alias']
    submit('activate', profile=alias)
    result = probe(gateway, key, alias)
    identity = observe('first')
    restart()
    client = connect()
    result['after_restart'] = probe(gateway, key, alias)
    assert observe('restarted') == identity
    submit('stop')
    stopped()
    assert fixture.inference(gateway, key)[0] == 503
    print(json.dumps({'result': result, 'workload': identity, 'stopped': True}), flush=True)


def podman_run(args):
    assert fixture.output('podman', 'info', '--format', '{{.Host.Security.Rootless}}') == 'true'
    assert fixture.output('getenforce') == 'Enforcing'
    digest = fixture.output('podman', 'image', 'inspect', args.provider, '--format', '{{.Digest}}')
    plan = approval(f'{args.provider.rsplit(":", 1)[0]}@{digest}')
    if args.confined_rocm:
        check = subprocess.run([
            'podman', 'run', '--rm', '--pull=never', '--network', 'none', '--user', '0:0',
            '--read-only', '--cap-drop=all', '--security-opt', 'no-new-privileges',
            '--security-opt', 'label=type:strix_rocm.process', '--entrypoint', '/bin/cat',
            plan['runtime']['image'], '/proc/self/attr/current',
        ], capture_output=True, text=True, timeout=30)
        label = check.stdout.strip().split(':', 3)
        if check.returncode or len(label) != 4 or label[2] != 'strix_rocm.process':
            detail = check.stderr.strip() or check.stdout.strip() or 'missing process label'
            raise SystemExit(f'Rootless Podman could not apply the required strix_rocm.process label. {detail}')
    halo = load_check('check-podman-halo.py')
    work = args.work
    install = 'qwen4-' + secrets.token_hex(4)
    *ports, driver_port = fixture.reserve_ports(8)
    root, origin, _ = halo.configure(work, ports, driver_port, install, args.manager, args.driver, args.smollm, [])
    stage(plan['model'], args.prepared, root / 'offline')
    backend_path = root / 'backend.json'
    backend = json.loads(backend_path.read_text())
    backend['plans'] = [plan]
    if args.confined_rocm:
        backend['gpu']['selinux_type'] = 'strix_rocm.process'
    backend_path.write_text(json.dumps(backend))
    (root / 'catalog.json').write_text(json.dumps({'models': [plan['model']], 'runtimes': [plan['runtime']]}))
    provider = f'strix-{install}'
    key = (root / 'secrets/provider').read_text().strip()

    def observe(label):
        current = halo.inspect(provider)
        code, raw = fixture.inference(ports[4], key, '/metrics/prometheus')
        assert code == 200 and re.search(rb'^strata:model_loaded(?:\{[^}]*\})? 1(?:\.0)?$', raw, re.M), raw
        log = fixture.output('podman', 'exec', provider, 'cat', '/tmp/qwen4-engine.log')
        (work / f'{label}-engine.log').write_text(log)
        assert 'gfx1151' in log and '--mtp /models/draft' in log
        assert current['HostConfig']['Memory'] == 36 * 1024**3
        if args.confined_rocm:
            assert current['ProcessLabel'].split(':')[2] == 'strix_rocm.process'
        print(json.dumps({'label': current['ProcessLabel'], 'image': current['ImageDigest'],
                          'memory_limit': current['HostConfig']['Memory']}), flush=True)
        return current['Id']

    def restart():
        fixture.run('podman', 'restart', '--time', '5', f'{install}-app-console')

    def stopped():
        assert subprocess.run(['podman', 'container', 'exists', provider], timeout=15).returncode == 1
        model = plan['model']['reference']
        assert (root / 'models/models' / model['id'] / model['revision'] / 'dense.gguf').is_file()

    with ExitStack() as stack:
        log = stack.enter_context((work / 'podman.log').open('wb'))
        socket = root / 'api/podman.sock'
        engine = subprocess.Popen(['podman', 'system', 'service', '--time', '0', f'unix://{socket}'],
                                  stdout=log, stderr=log)
        stack.callback(fixture.stop_process, engine)
        fixture.wait_for(socket.is_socket, 'private rootless Podman service')
        try:
            fixture.run('podman', 'kube', 'play', str(root / 'app.kube.yaml'))
            fixture.run('podman', 'kube', 'play', str(root / 'proxy-http.kube.yaml'))
            exercise(origin, (root / 'secrets/operator').read_text().strip(), ports[2], key,
                     plan, observe, restart, stopped)
        finally:
            for name in (provider, f'{install}-app-console', f'{install}-app-podman-driver',
                         f'{install}-app-controller'):
                with (work / f'{name}.log').open('w') as output:
                    subprocess.run(['podman', 'logs', name], check=False, timeout=20,
                                   stdout=output, stderr=subprocess.STDOUT)
            for name in (f'{install}-proxy', f'{install}-app'):
                subprocess.run(['podman', 'pod', 'rm', '--force', '--ignore', name], check=False, timeout=40)
            subprocess.run(['podman', 'rm', '--force', '--ignore', provider], check=False, timeout=30)


def kubernetes_run(args):
    halo = load_check('check-kubernetes-halo.py')
    split, work = halo.split, args.work
    cluster = split.Cluster(args)
    nodes = cluster.get('nodes')['items']
    assert len(nodes) == 1 and nodes[0]['metadata']['name'] == cluster.node
    assert nodes[0]['status']['allocatable'].get(halo.GPU) == '1'
    namespaces = ('strix', 'strix-system', 'strix-edge')
    assert not {item['metadata']['name'] for item in cluster.get('namespaces')['items']}.intersection(namespaces)
    cluster.apply(*(split.resource('Namespace', name, None) for name in namespaces))
    cluster.cli('label', 'node', cluster.node, f'{split.PLACEMENT}=node-1')
    halo.storage(cluster, size_gib=80)
    plan = approval(cluster.digest_ref(args.provider))
    offline = work / 'offline'
    directory = stage(plan['model'], args.prepared, offline)
    cluster.node_exec('chmod', '0755', '/var/local/strix-8/offline-source')
    subprocess.run(['podman', 'cp', str(directory.parent),
                    f'{cluster.node}:/var/local/strix-8/offline-source/'], check=True, timeout=480)
    cluster.node_exec('chmod', '-R', 'a+rX', f'/var/local/strix-8/offline-source/{directory.parent.name}')
    console, gateway, provider = fixture.reserve_ports(3)
    catalog = {'models': [plan['model']], 'runtimes': [plan['runtime']]}
    origin, tokens = split.install(cluster, args, work, console, catalog, [plan], halo.GPU, storage_config={
        'mode': 'provision', 'claim': 'models', 'size_gib': 80, 'storage_class': halo.STORAGE,
    })
    split.check_mounts(cluster)
    with ExitStack() as stack:
        forwarded = cluster.forward('strix-console', console, 8090, stack)
        cluster.forward('strix-gateway', gateway, 8081, stack)

        def observe(label):
            pod, _ = halo.inference_pod(cluster)
            assert pod['spec']['containers'][0]['resources']['limits'] == {halo.GPU: '1', 'memory': '36Gi'}
            with ExitStack() as forwarding:
                cluster.forward('strix-node-1', provider, 8080, forwarding)

                def metrics():
                    code, raw = fixture.inference(provider, tokens['provider'], '/metrics/prometheus')
                    return code == 200 and re.search(rb'^strata:model_loaded(?:\{[^}]*\})? 1(?:\.0)?$', raw, re.M)
                fixture.wait_for(metrics, 'loaded provider metric')
            log = cluster.cli('-n', 'strix', 'exec', pod['metadata']['name'], '--', 'cat', '/tmp/qwen4-engine.log').stdout
            (work / f'{label}-engine.log').write_text(log)
            assert 'gfx1151' in log and '--mtp /models/draft' in log
            print(json.dumps({'node': pod['spec']['nodeName'], 'limits': pod['spec']['containers'][0]['resources']['limits'],
                              'image': pod['status']['containerStatuses'][0]['imageID']}), flush=True)
            return pod['metadata']['uid']

        def restart():
            nonlocal forwarded
            stop_server(forwarded)
            cluster.cli('-n', 'strix', 'rollout', 'restart', 'deploy/strix-console')
            cluster.rollout('strix', 'strix-console')
            forwarded = cluster.forward('strix-console', console, 8090, stack)

        def stopped():
            result = cluster.get('-n', 'strix', 'deploy,jobs,pods', '-l', 'app.kubernetes.io/instance=node-1')
            assert result['items'] == []
            claim = cluster.get('-n', 'strix', 'pvc/models')
            assert claim['status']['phase'] == 'Bound' and claim['spec']['volumeName'] == halo.VOLUME
            model = plan['model']['reference']
            cluster.node_exec('test', '-f', f"/var/local/strix-8/models/models/{model['id']}/{model['revision']}/dense.gguf")

        exercise(origin, tokens['operator'], gateway, tokens['provider'], plan, observe, restart, stopped)
    shutil.rmtree(offline)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parsers = parser.add_subparsers(dest='platform', required=True)
    for platform, run in [('podman', podman_run), ('kubernetes', kubernetes_run)]:
        command = parsers.add_parser(platform)
        command.set_defaults(run=run)
        for name in ('manager', 'driver', 'provider'):
            command.add_argument(f'--{name}', required=True)
        for name in ('work', 'prepared'):
            command.add_argument(f'--{name}', required=True, type=Path)
        if platform == 'podman':
            command.add_argument('--smollm', required=True, type=Path)
            command.add_argument('--confined-rocm', action='store_true')
        else:
            command.add_argument('--cluster', required=True)
            command.add_argument('--kubeconfig', required=True)
            command.add_argument('--kubectl', default='kubectl')
    args = parser.parse_args()
    args.work = args.work.resolve(strict=True)
    args.prepared = args.prepared.resolve(strict=True)
    if any(args.work.iterdir()) or args.work.stat().st_uid != os.getuid() or args.work.stat().st_mode & 0o077:
        parser.error('work must be an empty private directory owned by the current account')
    os.umask(0o077)
    args.run(args)


if __name__ == '__main__':
    main()
