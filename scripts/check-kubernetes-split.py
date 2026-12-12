#!/usr/bin/env python3
"""Exercise the split deployment on a fresh, disposable single-node rootless kind cluster."""
import argparse
import base64
from contextlib import ExitStack
import copy
import json
from pathlib import Path
import secrets
import ssl
import subprocess
import sys
import tempfile
import time

import yaml

from podman_fixture import inference, reserve_ports, wait_for
from smoke import ROOT, body, new_client, request, stop_server


EXAMPLES = ROOT / 'deploy/kubernetes'
PROFILES = ROOT / 'deploy/kubernetes-profiles'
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


def managed_profile(cluster, profile):
    objects = list(yaml.safe_load_all(cluster.cli('kustomize', str(PROFILES / profile)).stdout))
    bootstrap = 'strix-fixture-selfsigned'
    issuer = 'strix-fixture-issuer'
    cluster.apply(resource('ClusterIssuer', bootstrap, None, 'cert-manager.io/v1', spec={'selfSigned': {}}),
                  resource('Certificate', 'strix-fixture-ca', 'cert-manager', 'cert-manager.io/v1', spec={
                      'isCA': True, 'commonName': 'Strix acceptance CA', 'secretName': 'strix-fixture-ca',
                      'issuerRef': {'name': bootstrap, 'kind': 'ClusterIssuer'}}))
    cluster.cli('-n', 'cert-manager', 'wait', 'certificate/strix-fixture-ca', '--for=condition=Ready', '--timeout=90s')
    root = cluster.cli('-n', 'cert-manager', 'get', 'secret/strix-fixture-ca', '-o', r'jsonpath={.data.tls\.crt}')
    ca = base64.b64decode(root.stdout).decode()
    cluster.apply(resource('ClusterIssuer', issuer, None, 'cert-manager.io/v1',
                           spec={'ca': {'secretName': 'strix-fixture-ca'}}),
                  config_map('strix-issuer-trust', 'ca.crt', ca, 'cert-manager'))
    by_kind = {}
    for obj in objects:
        by_kind.setdefault(obj['kind'], []).append(obj)
    for certificate in by_kind['Certificate']:
        certificate['spec']['issuerRef']['name'] = issuer
    cluster.apply(*by_kind['Certificate'], *by_kind.get('Bundle', []))
    for ns in ('strix', 'strix-system') if profile == 'managed-tls' else ('strix-system',):
        cluster.cli('-n', ns, 'wait', 'certificate', '--all', '--for=condition=Ready', '--timeout=90s')
    if profile == 'managed-tls':
        for bundle in ('strix-controller-ca', 'strix-driver-ca'):
            cluster.cli('wait', f'bundle/{bundle}', '--for=condition=Synced', '--timeout=90s')
            cluster.cli('-n', 'strix', 'wait', f'configmap/{bundle}', '--for=create', '--timeout=90s')
            assert cluster.get('-n', 'strix', f'configmap/{bundle}')['data']['ca.crt'].strip() == ca.strip()
    return objects, ca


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
            existing_claim_uid=None, storage_config=None, runtime_approval=None):
    tokens = {name: secrets.token_hex(32) for name in ('operator', 'viewer', 'controller', 'driver', 'gateway', 'provider')}
    profile = getattr(args, 'tls_profile', 'manual')
    if profile == 'manual':
        controller_ca, controller_tls = tls_material(work, 'controller', 'strix-controller.strix.svc')
        driver_ca, driver_tls = tls_material(work, 'driver', 'strix-kubernetes-driver.strix.svc')
        admission_ca, admission_tls = tls_material(work, 'admission', 'strix-admission.strix-system.svc', 'strix-system')
        cluster.apply(controller_tls, driver_tls, admission_tls,
                      config_map('strix-controller-ca', 'ca.crt', controller_ca.read_text()),
                      config_map('strix-driver-ca', 'ca.crt', driver_ca.read_text()))
        objects = [obj for name in ('controller', 'console', 'driver', 'admission-service', 'admission',
                                     'authorization', 'network-policy') for obj in examples(name)]
        ca = admission_ca.read_text()
    else:
        objects, ca = managed_profile(cluster, profile)
    (work / 'admission-ca.pem').write_text(ca)
    cluster.apply(secret('strix-console-auth', operator=tokens['operator'], viewer=tokens['viewer']),
                  secret('strix-controller-auth', token=tokens['controller']),
                  secret('strix-driver-auth', token=tokens['driver']),
                  secret('strix-gateway-credential', token=tokens['gateway']),
                  secret('runtime-key', **{'api-key': tokens['provider']}))

    image = 'ghcr.io/REPLACE/strix-manager@sha256:REPLACE_WITH_64_HEX_DIGEST'
    api_ip = cluster.get('-n', 'default', 'svc/kubernetes')['spec']['clusterIP']
    origin = f'http://127.0.0.1:{console_port}'
    replacements = {image: args.manager, '10.0.0.20': '10.96.0.20', 'REPLACE_WITH_STATE_CLAIM': 'state',
                    'https://REPLACE_WITH_CONSOLE_ORIGIN': origin, 'REPLACE_WITH_DRIVER_JOURNAL_CLAIM': 'journal',
                    'ghcr.io/REPLACE/strix-kubernetes-driver@sha256:REPLACE_WITH_64_HEX_DIGEST': args.driver,
                    'REPLACE_BASE64_CA': base64.b64encode(ca.encode()).decode()}
    rendered = yaml.safe_dump_all(objects)
    for before, after in replacements.items():
        rendered = rendered.replace(before, after)
    objects = list(yaml.safe_load_all(rendered))
    by_kind = {}
    for obj in objects:
        by_kind.setdefault(obj['kind'], []).append(obj)
    cluster.apply(*by_kind['ServiceAccount'], *by_kind['Service'])
    service = cluster.get('-n', 'strix', 'svc/strix-node-1')
    backend = json.loads((EXAMPLES / 'backend.example.json').read_text())
    backend['workload'].update(gpu_resource=gpu_resource, service_cluster_ip=service['spec']['clusterIP'])
    backend['import']['image'] = cluster.digest_ref(args.manager)
    backend.update(api_host=api_ip, plans=plans, service_uid=service['metadata']['uid'],
                   existing_claim_uid=existing_claim_uid)
    if storage_config is not None:
        backend['workload']['storage'] = storage_config
    if runtime_approval is not None:
        base_backend, base_catalog = work / 'base-backend.json', work / 'base-catalog.json'
        base_backend.write_text(json.dumps(backend))
        base_catalog.write_text(json.dumps(catalog))
        output = work / 'deployment-config'
        subprocess.run([sys.executable, ROOT / 'scripts/configure-runtime.py', 'kubernetes',
                        '--backend', base_backend, '--catalog', base_catalog,
                        '--approval', runtime_approval, '--output', output], check=True)
        backend = json.loads((output / 'backend.json').read_text())
        documents = {path.name: path.read_text() for path in output.glob('*.json')}
    else:
        guard = {field: backend[field] for field in ('workload', 'import', 'plans')}
        guard['manager_service_account'] = 'strix-kubernetes-driver'
        documents = {'backend.json': json.dumps(backend), 'catalog.json': json.dumps(catalog),
                     'approval.json': json.dumps({'plans': plans}), 'guard.json': json.dumps(guard)}
    cluster.apply(config_map('strix-controller-catalog', 'catalog.json', documents['catalog.json']),
                  config_map('strix-import-approval', 'approval.json', documents['approval.json']),
                  config_map('strix-kubernetes-driver-config', 'backend.json', documents['backend.json']),
                  config_map('strix-admission-config', 'guard.json', documents['guard.json'], 'strix-system'))
    deployments = {obj['metadata']['name']: obj for obj in by_kind['Deployment']}
    cluster.apply(deployments.pop('strix-admission'))
    cluster.rollout('strix-system', 'strix-admission')
    cluster.apply(*by_kind['ValidatingWebhookConfiguration'])
    if profile != 'manual':
        cluster.cli('wait', 'validatingwebhookconfiguration/strix-manager.example.invalid',
                    '--for=jsonpath={.webhooks[0].clientConfig.caBundle}', '--timeout=90s')
    for kind in ('Role', 'RoleBinding', 'NetworkPolicy', 'PeerAuthentication', 'AuthorizationPolicy'):
        if kind in by_kind:
            cluster.apply(*by_kind[kind])

    rendered = cluster.node_exec('crictl', 'images', '-q', args.driver)
    assert rendered.strip(), 'load the driver image into kind first'
    template = json.loads(subprocess.run(
        ['podman', 'run', '--rm', '--network', 'none', '--pull', 'never', '-i', '--entrypoint', '/strix-kube-templates',
         args.driver], input=json.dumps({field: backend[field] for field in ('workload', 'import', 'plans')}),
        check=True, capture_output=True, text=True, timeout=30).stdout)[0]
    check_admission(cluster, template)
    (work / 'admission-templates.json').write_text(json.dumps(template))
    deployments['strix-console']['spec']['template']['spec']['containers'][0]['env'].append(
        {'name': 'STRIX_ALLOW_HTTP', 'value': '1'})
    cluster.apply(*deployments.values())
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
    for item in ('deployment', 'import', 'verify', 'delete'):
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


def check_mounts(cluster, profile='manual'):
    found = {}
    pods = cluster.get('-n', 'strix', 'pods')['items']
    for pod in pods:
        role = pod['spec']['serviceAccountName']
        if role not in ('strix-console', 'strix-controller', 'strix-kubernetes-driver'):
            continue
        assert pod['spec']['automountServiceAccountToken'] is False
        for container in pod['status']['containerStatuses']:
            if container['name'] == 'istio-proxy':
                continue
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
    if profile == 'istio':
        for role, paths in {'console': ['/controller-ca'], 'controller': ['/driver-ca', '/controller-tls'],
                            'driver': ['/driver-tls']}.items():
            assert found[role].isdisjoint(paths)
    print('PASS: running console, controller and gateway are tokenless, and only the driver mounts the projected token',
          flush=True)


def check_renewal(cluster, args, work):
    endpoints = [('strix-system', 'strix-admission', 9443)]
    if args.tls_profile == 'managed-tls':
        endpoints += [('strix', 'strix-controller', 8091), ('strix', 'strix-kubernetes-driver', 8092)]
    ca_path = '/tmp/strix-tls-fixture-ca.pem'
    cluster.node_exec('tee', ca_path, data=(work / 'admission-ca.pem').read_bytes())

    def current(namespace, name, port):
        [pod] = cluster.get('-n', namespace, 'pods', '-l', f'app={name}')['items']
        ip = pod['status']['podIP']
        dns = f'{name}.{namespace}.svc'
        output = cluster.node_exec('openssl', 's_client', '-connect', f'{ip}:{port}', '-servername', dns,
                                   '-verify_hostname', dns, '-verify_return_error', '-CAfile', ca_path,
                                   data=b'').decode()
        start, end = '-----BEGIN CERTIFICATE-----', '-----END CERTIFICATE-----'
        pem = start + output.split(start, 1)[1].split(end, 1)[0] + end
        return pod['metadata']['uid'], ssl.PEM_cert_to_DER_cert(pem)

    previous = {endpoint: current(*endpoint) for endpoint in endpoints}
    for namespace, name, _ in endpoints:
        subprocess.run([args.cmctl, 'renew', '--kubeconfig', str(args.kubeconfig),
                        '--context', f'kind-{args.cluster}', '-n', namespace, name], check=True, timeout=30)

    def renewed(endpoint):
        uid, certificate = current(*endpoint)
        old_uid, old_certificate = previous[endpoint]
        assert uid == old_uid, (endpoint, old_uid, uid)
        if certificate == old_certificate:
            time.sleep(1)
            return False
        return True

    for endpoint in endpoints:
        wait_for(lambda: renewed(endpoint), f'{endpoint[1]} to serve its renewed certificate', timeout=160)
    check_admission(cluster, json.loads((work / 'admission-templates.json').read_text()))
    print(f'PASS: {len(endpoints)} TLS endpoints served renewed, CA-verified certificates with unchanged Pod UIDs',
          flush=True)


def check_mesh_denials(cluster, args, tokens):
    cluster.apply(resource('NetworkPolicy', 'strix-mesh-test-peers', api='networking.k8s.io/v1', spec={
        'podSelector': {'matchExpressions': [{'key': 'app', 'operator': 'In',
                                               'values': ['strix-controller', 'strix-kubernetes-driver']}]},
        'policyTypes': ['Ingress'], 'ingress': [{'from': [
            {'namespaceSelector': {'matchLabels': {'kubernetes.io/metadata.name': 'strix-edge'}},
             'podSelector': {'matchLabels': {'strix-mesh-test': 'denied'}}}],
            'ports': [{'port': port, 'protocol': 'TCP'} for port in (8091, 8092)]}]}))
    for name, inject in [('mesh-denied', 'true'), ('plaintext-denied', 'false')]:
        pod = resource('Pod', name, 'strix-edge', spec={
            'automountServiceAccountToken': False,
            'containers': [{'name': 'probe', 'image': args.probe, 'command': ['sleep', '600']}]})
        pod['metadata']['labels'] = {'strix-mesh-test': 'denied', 'sidecar.istio.io/inject': inject}
        cluster.apply(pod)
        cluster.cli('-n', 'strix-edge', 'wait', f'pod/{name}', '--for=condition=Ready', '--timeout=90s')
        spec = cluster.get('-n', 'strix-edge', f'pod/{name}')['spec']
        sidecars = spec['containers'] + spec.get('initContainers', [])
        assert any(c['name'] == 'istio-proxy' for c in sidecars) == (inject == 'true')
        probes = [('controller', (), 'http://strix-controller.strix.svc:8091/internal/v1/status'),
                  ('driver', ('--http2-prior-knowledge', '-H', 'Content-Type: application/grpc',
                              '--data-binary', ''),
                   'http://strix-kubernetes-driver.strix.svc:8092/strix.driver.v1.PlatformDriver/Observe')]
        for role, options, url in probes:
            result = cluster.cli('-n', 'strix-edge', 'exec', name, '-c', 'probe', '--', 'curl', '-isS',
                                 '--max-time', '4', '-H', f'Authorization: Bearer {tokens[role]}',
                                 '-w', '\n%{http_code}', *options, url, check=False)
            if inject == 'true':
                assert result.returncode == 0 and (result.stdout.endswith('\n403') or
                                                   'grpc-status: 7' in result.stdout.lower()), (name, role, result.stdout, result.stderr)
            else:
                assert result.returncode and result.stdout.endswith('\n000'), (name, role, result.stdout, result.stderr)
    cluster.cli('-n', 'strix', 'delete', 'networkpolicy/strix-mesh-test-peers')
    print('PASS: both private APIs rejected an unauthorized mesh identity and a plaintext peer with valid bearers',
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

    def wait_job(job_id, phase='succeeded', error=None):
        def complete():
            log = body(request(origin, client, f'/api/v1/jobs/{job_id}/log'), 200)
            job = log['job']
            if job['phase'] in ('succeeded', 'failed', 'cancelled'):
                assert job['phase'] == phase and job['error'] == error, log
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
    wait_job(queue('delete_model', model=model['reference']), 'failed', 'model_in_use')
    verify_alias(first)
    wait_job(queue('stop'))
    assert cluster.cli('-n', 'strix', 'get', 'deploy/strix-node-1', check=False).returncode == 1
    print('PASS: browser import, verified activation, streaming, switch, rollback and Stop on the synthetic node',
          flush=True)
    reference = model['reference']
    claim_uid = cluster.get('-n', 'strix', 'pvc/models')['metadata']['uid']
    managed = f'/var/local/strix-7b/models/models/{reference["id"]}'
    source = f'/var/local/strix-7b/offline-source/{reference["id"]}/{reference["revision"]}/model.gguf'
    sibling = f'{managed}/{"b" * 64}'
    data = (ROOT / 'fixtures/model.bin').read_bytes()
    cluster.node_exec('install', '-d', '-m', '0700', '-o', '65532', '-g', '65532', sibling)
    cluster.node_exec('tee', sibling + '/model.gguf', data=data)
    assert body(request(origin, client, '/api/v1/catalog'), 200)['model_deletion']
    wait_job(queue('delete_model', model=reference))
    cluster.node_exec('test', '!', '-e', f'{managed}/{reference["revision"]}')
    assert cluster.node_exec('cat', sibling + '/model.gguf') == cluster.node_exec('cat', source) == data
    assert cluster.get('-n', 'strix', 'pvc/models')['metadata']['uid'] == claim_uid
    catalog = body(request(origin, client, '/api/v1/catalog'), 200)
    assert not catalog['models'] and not catalog['profiles'] and not catalog['imports']
    assert not cluster.get('-n', 'strix', 'jobs')['items']
    print('PASS: Kubernetes model deletion rejected active use and reclaimed only the selected revision', flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--kubectl', default='kubectl')
    parser.add_argument('--kubeconfig', type=Path, required=True)
    parser.add_argument('--cluster', required=True)
    parser.add_argument('--manager', required=True)
    parser.add_argument('--driver', required=True)
    parser.add_argument('--provider', required=True)
    parser.add_argument('--probe', required=True)
    parser.add_argument('--tls-profile', choices=('manual', 'managed-tls', 'istio'), default='manual')
    parser.add_argument('--cmctl', default='cmctl', help='cert-manager CLI for forcing fixture certificate renewal')
    args = parser.parse_args()
    console_port, gateway_port = reserve_ports(2)
    with ExitStack() as stack:
        work = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix='strix-kube-split-')))
        cluster = Cluster(args)
        origin, tokens, model, profiles = fixtures(cluster, args, work, console_port)
        check_mounts(cluster, args.tls_profile)
        if args.tls_profile != 'manual':
            check_renewal(cluster, args, work)
        if args.tls_profile == 'istio':
            check_mesh_denials(cluster, args, tokens)
        lifecycle(cluster, args, origin, tokens, model, profiles, console_port, gateway_port, stack)


if __name__ == '__main__':
    main()
