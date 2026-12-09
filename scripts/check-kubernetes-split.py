#!/usr/bin/env python3
"""Exercise the split deployment on a fresh, disposable single-node rootless kind cluster."""
import argparse
import base64
from contextlib import ExitStack
import copy
import json
from pathlib import Path
import secrets
import subprocess
import tempfile

import yaml

from podman_fixture import inference, reserve_ports, wait_for
from smoke import ROOT, body, new_client, request, stop_server


EXAMPLES = ROOT / 'deploy/kubernetes'
PLACEMENT = 'strix-halo.node-restriction.kubernetes.io/installation'
GPU = 'fixtures.strix.invalid/gpu'


class Cluster:
    def __init__(self, args):
        self.command = [args.kubectl, '--kubeconfig', args.kubeconfig, '--context', f'kind-{args.cluster}']
        self.node = f'{args.cluster}-control-plane'

    def cli(self, *args, data=None, check=True):
        return subprocess.run([*self.command, *args], input=data, check=check,
                              capture_output=True, text=True, timeout=130)

    def get(self, *args):
        return json.loads(self.cli('get', *args, '-o', 'json').stdout)

    def apply(self, *objects):
        self.cli('apply', '--server-side', '-f', '-', data=yaml.safe_dump_all(objects))

    def node_exec(self, *args, data=None):
        return subprocess.run(['podman', 'exec', '-i', self.node, *args], input=data,
                              check=True, capture_output=True, timeout=30).stdout

    def digest_ref(self, tag):
        rows = self.node_exec('ctr', '-n', 'k8s.io', 'images', 'ls', f'name=={tag}').decode().splitlines()
        assert len(rows) == 2, rows
        digest = rows[1].split()[2]
        ref = f'{tag.rsplit(":", 1)[0]}@{digest}'
        aliases = self.node_exec('ctr', '-n', 'k8s.io', 'images', 'ls', f'name=={ref}').decode().splitlines()
        if len(aliases) == 1:
            self.node_exec('ctr', '-n', 'k8s.io', 'images', 'tag', tag, ref)
        return ref

    def rollout(self, namespace, name):
        result = self.cli('-n', namespace, 'rollout', 'status', f'deploy/{name}', '--timeout=100s', check=False)
        if result.returncode:
            describe = self.cli('-n', namespace, 'describe', 'pods').stdout
            logs = self.cli('-n', namespace, 'logs', f'deploy/{name}', '--all-containers', check=False).stdout
            raise RuntimeError(f'{result.stderr}\n{describe}\n{logs}')

    def forward(self, service, port, target, stack):
        process = subprocess.Popen([*self.command, '-n', 'strix', 'port-forward',
                                    f'service/{service}', f'{port}:{target}'],
                                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        stack.callback(stop_server, process)
        return process


def examples(name, replacements=None):
    raw = (EXAMPLES / f'{name}.example.yaml').read_text()
    for before, after in (replacements or {}).items():
        raw = raw.replace(before, after)
    return list(yaml.safe_load_all(raw))


def resource(kind, name, namespace='strix', api='v1', **fields):
    metadata = {'name': name}
    if namespace:
        metadata['namespace'] = namespace
    return {'apiVersion': api, 'kind': kind, 'metadata': metadata, **fields}


def secret(name, **values):
    return resource('Secret', name, stringData=values)


def config_map(name, key, content, namespace='strix'):
    return resource('ConfigMap', name, namespace, immutable=True, data={key: content})


def tls_material(work, component, dns, namespace='strix'):
    def openssl(*args):
        subprocess.run(['openssl', *map(str, args)], check=True,
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=10)

    ca, ca_key = work / f'{component}-ca.crt', work / f'{component}-ca.key'
    cert, key, csr = (work / f'{component}.{suffix}' for suffix in ('crt', 'key', 'csr'))
    extension = work / f'{component}.ext'
    extension.write_text(f'subjectAltName=DNS:{dns}\nextendedKeyUsage=serverAuth\n')
    openssl('req', '-new', '-x509', '-newkey', 'ec', '-pkeyopt', 'ec_paramgen_curve:prime256v1',
            '-nodes', '-days', 2, '-subj', f'/CN={component}-fixture-ca', '-keyout', ca_key, '-out', ca)
    openssl('req', '-new', '-newkey', 'ec', '-pkeyopt', 'ec_paramgen_curve:prime256v1',
            '-nodes', '-subj', f'/CN={dns}', '-keyout', key, '-out', csr)
    openssl('x509', '-req', '-in', csr, '-CA', ca, '-CAkey', ca_key, '-days', 2,
            '-CAcreateserial', '-extfile', extension, '-out', cert)
    tls = resource('Secret', f'strix-{component}-tls', namespace,
                   stringData={'tls.crt': cert.read_text(), 'tls.key': key.read_text()})
    return ca, tls


def storage(cluster, model):
    volumes = []
    for name in ('state', 'journal', 'models', 'offline-source'):
        path = f'/var/local/strix-7b/{name}'
        mode = '0700' if name in ('state', 'journal', 'models') else '0755'
        cluster.node_exec('install', '-d', '-m', mode, '-o', '65532', '-g', '65532', path)
        spec = {'storageClassName': '', 'accessModes': ['ReadWriteOnce'], 'capacity': {'storage': '1Gi'},
                'hostPath': {'path': path, 'type': 'Directory'}}
        volumes.extend([resource('PersistentVolume', f'strix-7b-{name}', None, spec=spec),
                        resource('PersistentVolumeClaim', name,
                                 spec={'storageClassName': '', 'volumeName': f'strix-7b-{name}',
                                       'accessModes': ['ReadWriteOnce'], 'resources': {'requests': {'storage': '1Gi'}}})])
    cluster.node_exec('install', '-d', '-m', '0700', '-o', '65532', '-g', '65532',
                      '/var/local/strix-7b/journal/journal')
    reference = model['reference']
    directory = f'/var/local/strix-7b/offline-source/{reference["id"]}/{reference["revision"]}'
    cluster.node_exec('install', '-d', '-m', '0755', directory)
    file = directory + '/model.gguf'
    cluster.node_exec('tee', file, data=(ROOT / 'fixtures/model.bin').read_bytes())
    cluster.node_exec('chmod', '0644', file)
    cluster.apply(*volumes)
    cluster.cli('-n', 'strix', 'wait', 'pvc', '--all', '--for=jsonpath={.status.phase}=Bound', '--timeout=45s')


def fixtures(cluster, args, work, console_port):
    nodes = cluster.get('nodes')['items']
    assert len(nodes) == 1 and nodes[0]['metadata']['name'] == cluster.node
    existing = cluster.get('namespaces')['items']
    assert not {item['metadata']['name'] for item in existing} & {'strix', 'strix-system', 'strix-edge'}
    cluster.apply(*(resource('Namespace', name, None) for name in ('strix', 'strix-system', 'strix-edge')))
    cluster.cli('label', 'node', cluster.node, f'{PLACEMENT}=node-1')
    cluster.cli('patch', 'node', cluster.node, '--subresource=status', '--type=merge',
                '-p', json.dumps({'status': {'capacity': {GPU: '1'}}}))

    catalog = json.loads((ROOT / 'fixtures/catalog.json').read_text())
    model, runtime = catalog['models'][0], catalog['runtimes'][0]
    model['format'], model['files'][0]['path'] = 'gguf', 'model.gguf'
    runtime.update(adapter='ai_box_gguf_v1', formats=['gguf'], image=cluster.digest_ref(args.provider))
    profiles = [{'schema': 1, 'id': name, 'model': model['reference'], 'runtime': runtime['reference'],
                 'alias': name, 'settings': {'context': context}}
                for name, context in [('fixture-a', 2048), ('fixture-b', 1024)]]
    plans = [{'profile': profile, 'model': model, 'runtime': runtime} for profile in profiles]
    storage(cluster, model)
    uid = cluster.get('-n', 'strix', 'pvc/models')['metadata']['uid']
    origin, tokens = install(cluster, args, work, console_port, catalog, plans, GPU,
                             existing_claim_uid=uid)
    return origin, tokens, model, profiles


def install(cluster, args, work, console_port, catalog, plans, gpu_resource, *,
            existing_claim_uid=None, storage_config=None):
    tokens = {name: secrets.token_hex(32) for name in ('operator', 'viewer', 'controller', 'driver', 'gateway', 'provider')}
    controller_ca, controller_tls = tls_material(work, 'controller', 'strix-controller.strix.svc')
    driver_ca, driver_tls = tls_material(work, 'driver', 'strix-kubernetes-driver.strix.svc')
    admission_ca, admission_tls = tls_material(work, 'admission', 'strix-admission.strix-system.svc', 'strix-system')
    cluster.apply(controller_tls, driver_tls, admission_tls,
                  secret('strix-console-auth', operator=tokens['operator'], viewer=tokens['viewer']),
                  secret('strix-controller-auth', token=tokens['controller']),
                  secret('strix-driver-auth', token=tokens['driver']),
                  secret('strix-gateway-credential', token=tokens['gateway']),
                  secret('runtime-key', **{'api-key': tokens['provider']}),
                  config_map('strix-controller-catalog', 'catalog.json', json.dumps(catalog)),
                  config_map('strix-controller-ca', 'ca.crt', controller_ca.read_text()),
                  config_map('strix-driver-ca', 'ca.crt', driver_ca.read_text()),
                  config_map('strix-import-approval', 'approval.json', json.dumps({'plans': plans})))

    image = 'ghcr.io/REPLACE/strix-manager@sha256:REPLACE_WITH_64_HEX_DIGEST'
    api_ip = cluster.get('-n', 'default', 'svc/kubernetes')['spec']['clusterIP']
    origin = f'http://127.0.0.1:{console_port}'
    replacements = {image: args.manager, '10.0.0.20': '10.96.0.20', 'REPLACE_WITH_STATE_CLAIM': 'state',
                    'https://REPLACE_WITH_CONSOLE_ORIGIN': origin}
    controller = examples('controller', replacements)
    cluster.apply(*controller[1:])
    service = cluster.get('-n', 'strix', 'svc/strix-node-1')
    backend = json.loads((EXAMPLES / 'backend.example.json').read_text())
    backend['workload'].update(gpu_resource=gpu_resource, service_cluster_ip=service['spec']['clusterIP'])
    backend['import']['image'] = cluster.digest_ref(args.manager)
    backend.update(api_host=api_ip, plans=plans, service_uid=service['metadata']['uid'],
                   existing_claim_uid=existing_claim_uid)
    if storage_config is not None:
        backend['workload']['storage'] = storage_config
    guard = {field: backend[field] for field in ('workload', 'import', 'plans')}
    guard['manager_service_account'] = 'strix-kubernetes-driver'
    cluster.apply(config_map('strix-kubernetes-driver-config', 'backend.json', json.dumps(backend)),
                  config_map('strix-admission-config', 'guard.json', json.dumps(guard), 'strix-system'))
    cluster.apply(*examples('admission-service', {image: args.manager}))
    cluster.rollout('strix-system', 'strix-admission')
    cluster.apply(*examples('admission', {'REPLACE_BASE64_CA': base64.b64encode(admission_ca.read_bytes()).decode()}))
    cluster.apply(*examples('authorization'), *examples('network-policy'))

    rendered = cluster.node_exec('crictl', 'images', '-q', args.driver)
    assert rendered.strip(), 'load the driver image into kind first'
    template = json.loads(subprocess.run(
        ['podman', 'run', '--rm', '--network', 'none', '--pull', 'never', '-i', '--entrypoint', '/strix-kube-templates',
         args.driver], input=json.dumps({field: backend[field] for field in ('workload', 'import', 'plans')}),
        check=True, capture_output=True, text=True, timeout=30).stdout)[0]
    check_admission(cluster, template)
    console = examples('console', replacements)
    console[0]['spec']['template']['spec']['containers'][0]['env'].append({'name': 'STRIX_ALLOW_HTTP', 'value': '1'})
    driver = examples('driver', {'ghcr.io/REPLACE/strix-kubernetes-driver@sha256:REPLACE_WITH_64_HEX_DIGEST':
                                 args.driver, 'REPLACE_WITH_DRIVER_JOURNAL_CLAIM': 'journal'})
    cluster.apply(*console, controller[0], *driver)
    for role in ('console', 'controller', 'kubernetes-driver'):
        cluster.rollout('strix', f'strix-{role}')
    return origin, tokens


def check_admission(cluster, template):
    driver = 'system:serviceaccount:strix:strix-kubernetes-driver'
    for component in ('console', 'controller'):
        account = f'system:serviceaccount:strix:strix-{component}'
        for kind in ('deployments.apps', 'jobs.batch', 'persistentvolumeclaims'):
            grant = cluster.cli('auth', 'can-i', '--as', account, '-n', 'strix', 'create', kind, check=False)
            assert grant.stdout.strip() == 'no', grant.stdout
    for item in ('deployment', 'import', 'verify'):
        approved = template[item]
        command = ('--as', driver, 'create', '--dry-run=server', '-f', '-')
        result = cluster.cli(*command, data=json.dumps(approved), check=False)
        assert result.returncode == 0, (item, result.stderr)
        altered = copy.deepcopy(approved)
        altered['spec']['template']['spec']['nodeSelector'][PLACEMENT] = 'wrong-node'
        result = cluster.cli(*command, data=json.dumps(altered), check=False)
        assert result.returncode and 'admission webhook' in result.stderr and 'workload is not approved' in result.stderr, result.stderr
    if template['claim'] is not None:
        approved = template['claim']
        result = cluster.cli(*command, data=json.dumps(approved), check=False)
        assert result.returncode == 0, result.stderr
        altered = copy.deepcopy(approved)
        altered['spec']['storageClassName'] = 'unapproved-test-storage'
        result = cluster.cli(*command, data=json.dumps(altered), check=False)
        assert result.returncode and 'admission webhook' in result.stderr and 'workload is not approved' in result.stderr, result.stderr
    print('PASS: API-server authorization and admission accepted the approved templates and denied altered placement',
          flush=True)


def check_mounts(cluster):
    found = {}
    pods = cluster.get('-n', 'strix', 'pods')['items']
    for pod in pods:
        role = pod['spec']['serviceAccountName']
        if role not in ('strix-console', 'strix-controller', 'strix-kubernetes-driver'):
            continue
        assert pod['spec']['automountServiceAccountToken'] is False
        for container in pod['status']['containerStatuses']:
            container_id = container['containerID'].split('://', 1)[1]
            info = json.loads(cluster.node_exec('crictl', 'inspect', container_id))
            mounts = {mount['destination'] for mount in info['info']['runtimeSpec']['mounts']}
            assert '/var/run/secrets/kubernetes.io/serviceaccount' not in mounts
            assert ('/var/run/strix-kube' in mounts) == (container['name'] == 'driver')
            found[container['name']] = mounts
    assert set(found) == {'console', 'controller', 'gateway', 'driver'}, found.keys()
    assert {'/driver-data', '/backend.json'} <= found['driver']
    assert {'/driver-data', '/backend.json', '/state', '/provider-secret', '/gateway-secret'}.isdisjoint(found['console'])
    assert {'/driver-data', '/backend.json', '/provider-secret'}.isdisjoint(found['controller'])
    print('PASS: running console, controller and gateway are tokenless, and only the driver mounts the projected token',
          flush=True)


def check_routing(cluster, args, provider_key):
    probes = {'bifrost': 'bifrost', 'console-ingress': 'strix-console-ingress', 'unauthorized': 'untrusted'}
    for name, label in probes.items():
        pod = resource('Pod', name, 'strix-edge', spec={
            'automountServiceAccountToken': False,
            'containers': [{'name': 'probe', 'image': args.probe, 'command': ['sleep', '600']}]})
        pod['metadata']['labels'] = {'app': label}
        cluster.apply(pod)
    cluster.cli('-n', 'strix-edge', 'wait', '--all', 'pod', '--for=condition=Ready', '--timeout=90s')

    def probe(pod, service, port, path):
        return cluster.cli('-n', 'strix-edge', 'exec', pod, '--', 'curl', '-ksS',
                           '--connect-timeout', '2', '--max-time', '3',
                           '-H', f'Authorization: Bearer {provider_key}', '-w', '\n%{http_code}',
                           f'http://{service}.strix.svc:{port}{path}', check=False)

    def reachable(pod, service, port, path):
        result = probe(pod, service, port, path)
        return result.returncode == 0 and result.stdout.endswith(('\n200', '\n204'))

    wait_for(lambda: reachable('console-ingress', 'strix-console', 8090, '/healthz'), 'console ingress route')
    wait_for(lambda: reachable('bifrost', 'strix-gateway', 8081, '/v1/models'), 'Bifrost gateway route')
    forbidden = [('unauthorized', 'strix-console', 8090, '/healthz'),
                 ('bifrost', 'strix-controller', 8091, '/healthz'),
                 ('bifrost', 'strix-kubernetes-driver', 8092, '/'),
                 ('bifrost', 'strix-node-1', 8080, '/v1/models')]
    for route in forbidden:
        result = probe(*route)
        assert result.returncode == 28, (route, result.stdout, result.stderr)
    controller = cluster.get('-n', 'strix', 'pods', '-l', 'app=strix-controller')['items'][0]
    runtime = controller['status']['containerStatuses'][0]['containerID'].split('://', 1)[1]
    pid = str(json.loads(cluster.node_exec('crictl', 'inspect', runtime))['info']['pid'])
    listeners = cluster.node_exec('nsenter', '-t', pid, '-n', 'ss', '-H', '-lnt').decode()
    control = [row for row in listeners.splitlines() if ':9091 ' in row]
    assert len(control) == 1 and '127.0.0.1:9091' in control[0], control
    print('PASS: kindnet allowed console and gateway Service routes, blocked bypass, and gateway control bound loopback',
          flush=True)


def lifecycle(cluster, args, origin, tokens, model, profiles, console_port, gateway_port, stack):
    client = new_client()
    cluster.forward('strix-console', console_port, 8090, stack)
    cluster.forward('strix-gateway', gateway_port, 8081, stack)

    def login():
        assert body(request(origin, client, '/api/v1/login', {'token': tokens['operator']}), 200)['role'] == 'operator'

    def queue(action, **fields):
        return body(request(origin, client, '/api/v1/jobs', {'action': action, **fields},
                            secrets.token_hex(16)), 202)['job_id']

    def wait_job(job_id):
        def complete():
            log = body(request(origin, client, f'/api/v1/jobs/{job_id}/log'), 200)
            job = log['job']
            if job['phase'] in ('succeeded', 'failed', 'cancelled'):
                assert job['phase'] == 'succeeded', log
                return log
        return wait_for(complete, f'job {job_id}', timeout=115)

    wait_for(lambda: request(origin, client, '/healthz')[0] in (200, 204), 'console port-forward')
    login()
    wait_job(queue('import', model=model['reference']))
    for profile in profiles:
        assert body(request(origin, client, '/api/v1/preview', profile), 200)['profile_approved'] is True
        body(request(origin, client, '/api/v1/profiles', profile), 201)
    first, second = [profile['id'] for profile in profiles]
    wait_job(queue('activate', profile=first))
    deployment = cluster.get('-n', 'strix', 'deploy/strix-node-1')
    assert deployment['spec']['template']['spec']['nodeSelector'] == {PLACEMENT: 'node-1'}
    assert deployment['metadata']['labels']['strix-manager.io/operation']
    check_routing(cluster, args, tokens['provider'])

    def verify_alias(alias):
        code, payload = inference(gateway_port, tokens['provider'])
        assert code == 200 and json.loads(payload)['data'][0]['id'] == alias, (code, payload)
        code, payload = inference(gateway_port, tokens['provider'], '/v1/chat/completions',
                                  {'model': alias, 'messages': [{'role': 'user', 'content': 'fixture'}], 'stream': True})
        assert code == 200 and b'data: [DONE]' in payload, (code, payload)

    verify_alias(first)
    wait_job(queue('activate', profile=second))
    verify_alias(second)
    wait_job(queue('rollback'))
    verify_alias(first)
    wait_job(queue('stop'))
    assert cluster.cli('-n', 'strix', 'get', 'deploy/strix-node-1', check=False).returncode == 1
    print('PASS: browser import, verified activation, streaming, switch, rollback and Stop on the synthetic node',
          flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--kubectl', default='kubectl')
    parser.add_argument('--kubeconfig', type=Path, required=True)
    parser.add_argument('--cluster', required=True)
    parser.add_argument('--manager', required=True)
    parser.add_argument('--driver', required=True)
    parser.add_argument('--provider', required=True)
    parser.add_argument('--probe', required=True)
    args = parser.parse_args()
    console_port, gateway_port = reserve_ports(2)
    with ExitStack() as stack:
        work = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix='strix-kube-split-')))
        cluster = Cluster(args)
        origin, tokens, model, profiles = fixtures(cluster, args, work, console_port)
        check_mounts(cluster)
        lifecycle(cluster, args, origin, tokens, model, profiles, console_port, gateway_port, stack)


if __name__ == '__main__':
    main()
