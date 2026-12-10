#!/usr/bin/env python3
"""Qualify Strix on a disposable single-node kind cluster with an AMD GPU plugin."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
import http.client
import importlib.util
import json
import os
from pathlib import Path
import secrets
import subprocess
import threading
import time

from podman_fixture import inference, reserve_ports, start_bifrost, wait_for
from smoke import ROOT, body, new_client, request, stop_server


def load_check(filename):
    spec = importlib.util.spec_from_file_location(filename, ROOT / 'scripts' / filename)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


split = load_check('check-kubernetes-split.py')
halo = load_check('check-podman-halo.py')
small = load_check('prepare-podman-smollm.py')
GPU = 'amd.com/gpu'
STORAGE = 'strix-halo-local'
VOLUME = 'strix-halo-models'


def configure_models(cluster, args):
    image = cluster.digest_ref(args.provider)
    runtime_ref = {'id': 'llama-vulkan-halo', 'revision': image.split('@sha256:')[1]}
    runtime = {'schema': 1, 'reference': runtime_ref, 'name': 'llama.cpp Vulkan',
               'version': 'checkpoint-6 provider image', 'image': image,
               'adapter': 'ai_box_gguf_v1', 'target': 'gfx1151', 'formats': ['gguf'],
               'capabilities': ['chat', 'api_metrics', 'fixed_benchmark'],
               'parameters': {'context': {'label': 'Context (tokens)', 'min': 512, 'max': 32768, 'default': 2048}}}
    artifacts = [('smollm-test', 'SmolLM2 135M Instruct', 'SmolLM2', 'Q4_K_M',
                  small.MODEL_SIZE, small.MODEL_SHA, 2048, 23040), halo.REPRESENTATIVE[0]]
    plans = []
    for artifact, source in zip(artifacts, (args.smollm, args.qwen3b), strict=True):
        alias, name, arch, quant, size, digest, context, kv = artifact
        assert source.is_file() and source.stat().st_size == size, source
        reference = {'id': alias, 'revision': digest}
        model = {'schema': 1, 'reference': reference, 'name': name, 'architecture': arch,
                 'format': 'gguf', 'quantization': quant, 'tokenizer': alias,
                 'source': {'kind': 'offline'}, 'estimated_kv_bytes_per_token': kv,
                 'files': [{'path': 'model.gguf', 'digest': digest, 'bytes': size, 'role': 'weights'}]}
        profile = {'schema': 1, 'id': alias, 'model': reference, 'runtime': runtime_ref,
                   'alias': alias, 'settings': {'context': context}}
        directory = f'/var/local/strix-8/offline-source/{alias}/{digest}'
        cluster.node_exec('install', '-d', '-m', '0755', directory)
        subprocess.run(['podman', 'cp', source, f'{cluster.node}:{directory}/model.gguf'],
                       check=True, timeout=240, stdout=subprocess.DEVNULL)
        cluster.node_exec('chmod', '0644', directory + '/model.gguf')
        plans.append({'model': model, 'profile': profile, 'runtime': runtime})
    return {'models': [plan['model'] for plan in plans], 'runtimes': [runtime]}, plans


def storage(cluster, size_gib=8):
    volumes = []
    for name in ('state', 'journal', 'offline-source', 'models'):
        path = f'/var/local/strix-8/{name}'
        mode = '0755' if name == 'offline-source' else '0700'
        cluster.node_exec('install', '-d', '-m', mode, '-o', '65532', '-g', '65532', path)
        capacity = f'{size_gib if name in ("models", "offline-source") else 8}Gi'
        spec = {'storageClassName': '', 'accessModes': ['ReadWriteOnce'], 'capacity': {'storage': capacity},
                'hostPath': {'path': path, 'type': 'Directory'}}
        if name == 'models':
            del spec['hostPath']
            spec.update(storageClassName=STORAGE, local={'path': path},
                        nodeAffinity={'required': {'nodeSelectorTerms': [{'matchExpressions': [
                            {'key': split.PLACEMENT, 'operator': 'In', 'values': ['node-1']}]}]}})
            volumes.append(split.resource('PersistentVolume', VOLUME, None, spec=spec))
        else:
            pv = f'strix-8-{name}'
            volumes.extend([split.resource('PersistentVolume', pv, None, spec=spec),
                            split.resource('PersistentVolumeClaim', name, spec={
                                'storageClassName': '', 'volumeName': pv, 'accessModes': ['ReadWriteOnce'],
                                'resources': {'requests': {'storage': capacity}}})])
    cluster.node_exec('install', '-d', '-m', '0700', '-o', '65532', '-g', '65532',
                      '/var/local/strix-8/journal/journal')
    cluster.apply(split.resource('StorageClass', STORAGE, None, api='storage.k8s.io/v1',
                                 provisioner='kubernetes.io/no-provisioner',
                                 volumeBindingMode='WaitForFirstConsumer'), *volumes)
    cluster.cli('-n', 'strix', 'wait', 'pvc', '--all', '--for=jsonpath={.status.phase}=Bound', '--timeout=45s')
    assert cluster.get('pv', VOLUME)['status']['phase'] == 'Available'
    assert cluster.cli('-n', 'strix', 'get', 'pvc/models', check=False).returncode == 1
    assert not cluster.node_exec('ls', '-A', '/var/local/strix-8/models').strip()
    halo.trace('fresh_volume', storage_class=STORAGE, mode='WaitForFirstConsumer', node=cluster.node)


def inference_pod(cluster):
    pods = cluster.get('-n', 'strix', 'pods',
                       '-l', 'app.kubernetes.io/name=strix-inference')['items']
    assert len(pods) == 1, pods
    pod = pods[0]
    assert pod['spec']['nodeName'] == cluster.node
    container_id = pod['status']['containerStatuses'][0]['containerID'].split('://', 1)[1]
    info = json.loads(cluster.node_exec('crictl', 'inspect', container_id))
    return pod, info['info']['pid']


def compute_ns(cluster, pid):
    data = cluster.node_exec('sh', '-c',
        'for f in "/proc/$1/fdinfo/"*; do cat "$f" 2>/dev/null || :; echo END; done', 'sh', str(pid))
    clients = {}
    for entry in data.decode().split('END\n'):
        fields = dict(line.split(':', 1) for line in entry.splitlines() if ':' in line)
        if (fields.get('drm-driver', '').strip() == 'amdgpu'
                and fields.get('drm-pdev', '').strip() == halo.AMD.resolve().name):
            clients[fields['drm-client-id'].strip()] = fields
    return halo.gpu_time_ns(clients)


def stream(port, token, alias, first=None):
    connection = http.client.HTTPConnection('127.0.0.1', port, timeout=90)
    try:
        prompt = ('Write a long numbered list of distinct mountains and describe each one.'
                  if first else 'Reply with a short sentence about a mountain.')
        payload = {'model': f'local/{alias}', 'stream': True, 'temperature': 0,
                   'max_tokens': 1200 if first else 64, 'messages': [{'role': 'user', 'content': prompt}]}
        connection.request('POST', '/v1/chat/completions', json.dumps(payload),
                           {'Authorization': f'Bearer {token}', 'Content-Type': 'application/json'})
        response = connection.getresponse()
        assert response.status == 200, response.read(4096)
        chunks, models = 0, set()
        for line in response:
            if not line.startswith(b'data: '):
                continue
            event = line.removeprefix(b'data: ').strip()
            if event == b'[DONE]':
                assert chunks > 0 and models.intersection({alias, f'local/{alias}'}), (chunks, models)
                return chunks, sorted(models - {None}), time.monotonic()
            data = json.loads(event)
            models.add(data.get('model'))
            if any(choice.get('delta', {}).get('content') for choice in data.get('choices', [])):
                chunks += 1
                if first:
                    first.set()
        raise AssertionError(f'{alias} terminated without a complete stream')
    finally:
        connection.close()


def exercise(cluster, work, ports, origin, tokens, plans, stack):
    console, gateway, bifrost = ports
    console_forward = cluster.forward('strix-console', console, 8090, stack)
    cluster.forward('strix-gateway', gateway, 8081, stack)
    aliases = [plan['profile']['alias'] for plan in plans]
    _, bifrost_key = start_bifrost(work, bifrost, gateway, tokens['provider'], aliases, stack)

    def connect():
        client = new_client()
        wait_for(lambda: request(origin, client, '/healthz')[0] == 204, 'console HTTP endpoint')
        reply = request(origin, client, '/api/v1/login', {'token': tokens['operator']})
        assert body(reply, 200)['role'] == 'operator'
        return client

    client = connect()

    def submit(action, **fields):
        job_id = body(request(origin, client, '/api/v1/jobs', {'action': action, **fields},
                              secrets.token_hex(16)), 202)['job_id']

        def finished():
            log = body(request(origin, client, f'/api/v1/jobs/{job_id}/log'), 200)
            phase = log['job']['phase']
            if phase in ('succeeded', 'failed', 'cancelled'):
                halo.trace('job', action=action, log=log)
                assert phase == 'succeeded', log
                return True
        wait_for(finished, f'{action} job {job_id}', timeout=300)

    for plan in plans:
        submit('import', model=plan['model']['reference'])
        body(request(origin, client, '/api/v1/profiles', plan['profile']), 201)
    claim = cluster.get('-n', 'strix', 'pvc/models')
    assert claim['spec']['volumeName'] == VOLUME and claim['status']['phase'] == 'Bound'
    assert claim['metadata']['labels']['strix-manager.io/operation']
    events = cluster.get('-n', 'strix', 'events', '--field-selector', 'involvedObject.name=models')['items']
    halo.trace('claim_bound', claim=claim['metadata']['uid'], volume=VOLUME, storage_class=STORAGE,
               events=sorted({event['reason'] for event in events}))

    def observe(alias, restart=False):
        pod, pid = inference_pod(cluster)
        uid = pod['metadata']['uid']
        code, payload = inference(gateway, tokens['provider'])
        assert code == 200 and [item['id'] for item in json.loads(payload)['data']] == [alias], payload
        before = compute_ns(cluster, pid)
        if restart:
            old = cluster.get('-n', 'strix', 'pods', '-l', 'app=strix-console')['items'][0]['metadata']
            first = threading.Event()
            with ThreadPoolExecutor(max_workers=1) as pool:
                ongoing = pool.submit(stream, bifrost, bifrost_key, alias, first)
                assert first.wait(60), 'stream did not begin before console restart'
                cluster.cli('-n', 'strix', 'delete', 'pod', old['name'], '--wait=false')
                deletion = time.monotonic()
                chunks, models, end = ongoing.result(timeout=90)
            assert end > deletion, 'stream finished before the console deletion was acknowledged'
            def replacement_ready():
                pods = cluster.get('-n', 'strix', 'pods', '-l', 'app=strix-console')['items']
                return any(pod['metadata']['uid'] != old['uid'] and any(
                    condition['type'] == 'Ready' and condition['status'] == 'True'
                    for condition in pod.get('status', {}).get('conditions', [])) for pod in pods)

            wait_for(replacement_ready, 'replacement console Pod', timeout=100)
            assert inference_pod(cluster)[0]['metadata']['uid'] == uid
            stop_server(console_forward)
            cluster.forward('strix-console', console, 8090, stack)
            halo.trace('console_restart', previous=old['uid'], provider_uid=uid,
                       stream_seconds_after_delete=round(end - deletion, 3))
        else:
            chunks, models, _ = stream(bifrost, bifrost_key, alias)
        delta = compute_ns(cluster, pid) - before
        assert delta > 0, f'no AMDGPU activity recorded for {alias}'
        libraries = cluster.node_exec('cat', f'/proc/{pid}/maps').decode()
        assert 'libggml-vulkan.so' in libraries and 'libvulkan_radeon.so' in libraries
        logs = cluster.cli('-n', 'strix', 'logs', pod['metadata']['name']).stdout
        (work / f'{alias}.log').write_text(logs)
        halo.trace('served', alias=alias, stream_models=models, content_chunks=chunks, gpu_compute_ns=delta,
                   pod_uid=uid, node=cluster.node, memory=halo.memory(),
                   image=pod['status']['containerStatuses'][0]['imageID'])
        return uid

    submit('activate', profile=aliases[0])
    first = observe(aliases[0], restart=True)
    client = connect()
    submit('activate', profile=aliases[1])
    assert observe(aliases[1]) != first
    submit('stop')
    result = cluster.get('-n', 'strix', 'deploy,jobs,pods', '-l', 'app.kubernetes.io/instance=node-1')
    assert result['items'] == []
    assert inference(gateway, tokens['provider'])[0] == 503
    events = cluster.get('-n', 'strix', 'events', '--field-selector', 'reason=Scheduled')['items']
    placements = [e['message'] for e in events if e['involvedObject']['name'].startswith('strix-node-1-')]
    assert len(placements) >= 6 and all(event.endswith(cluster.node) for event in placements), placements
    halo.trace('clean_stop', placements=placements)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--kubectl', default='kubectl')
    for name in ('kubeconfig', 'work', 'smollm', 'qwen3b'):
        parser.add_argument(f'--{name}', required=True, type=Path)
    for name in ('cluster', 'manager', 'driver', 'provider'):
        parser.add_argument(f'--{name}', required=True)
    args = parser.parse_args()
    os.umask(0o077)
    work = args.work.resolve(strict=True)
    if any(work.iterdir()) or work.stat().st_uid != os.getuid() or work.stat().st_mode & 0o077:
        parser.error('work must be an empty directory accessible only to the current account')
    cluster = split.Cluster(args)
    nodes = cluster.get('nodes')['items']
    assert len(nodes) == 1 and nodes[0]['metadata']['name'] == cluster.node
    assert nodes[0]['status']['allocatable'].get(GPU) == '1'
    current = {item['metadata']['name'] for item in cluster.get('namespaces')['items']}
    assert current.isdisjoint({'strix', 'strix-system', 'strix-edge'})
    cluster.apply(*(split.resource('Namespace', name, None) for name in ('strix', 'strix-system', 'strix-edge')))
    cluster.cli('label', 'node', cluster.node, f'{split.PLACEMENT}=node-1')
    storage(cluster)
    catalog, plans = configure_models(cluster, args)
    ports = reserve_ports(3)
    origin, tokens = split.install(cluster, args, work, ports[0], catalog, plans, GPU,
                                   storage_config={'mode': 'provision', 'claim': 'models',
                                                   'size_gib': 8, 'storage_class': STORAGE})
    split.check_mounts(cluster)
    with ExitStack() as stack:
        exercise(cluster, work, ports, origin, tokens, plans, stack)


if __name__ == '__main__':
    main()
