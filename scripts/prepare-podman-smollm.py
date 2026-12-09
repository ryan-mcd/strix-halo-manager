#!/usr/bin/env python3
"""Prepare a new private rootless test directory for Hub or offline models.

This is administrator setup, not an API available to browser users. It does not
download a model, contact Podman, or modify an existing destination.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import secrets
import shlex
import shutil
import stat
import subprocess
import tempfile
from urllib.parse import urlsplit

MODEL_SHA = '2e8040ceae7815abe0dcb3540b9995eaa1fa0d2ca9e797d0a635ae4433c68c2d'
MODEL_SIZE = 105454432
IMAGE = ('docker.io/kyuz0/amd-strix-halo-toolboxes@'
         'sha256:c76750126c1adde03f0e6b1b3bce9497d4619bf6f5884a7b58d86724610cfe20')
RUNTIME_REVISION = IMAGE.rsplit(':', 1)[1]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--root', required=True, type=Path, help='new private directory; must not exist')
    parser.add_argument('--model', type=Path, help='optional existing verified SmolLM2 GGUF')
    parser.add_argument('--ca-bundle', type=Path, default=Path('/etc/ssl/certs/ca-certificates.crt'), help='system TLS CA bundle for public Hub downloads')
    parser.add_argument('--socket', required=True, type=Path, help='rootless Podman API Unix socket path')
    parser.add_argument('--installation', default='smollm-test')
    parser.add_argument('--provider-port', type=int, default=8080)
    parser.add_argument('--gateway-control-port', type=int, default=9091)
    parser.add_argument('--controller-port', type=int, default=8091)
    parser.add_argument('--driver-port', type=int, default=8092)
    parser.add_argument('--origin', help='external HTTP or HTTPS origin; stored in the setup environment file')
    parser.add_argument('--proxy-port', type=int, help='nginx listener port (default: explicit origin port, otherwise 8443)')
    parser.add_argument('--tls-cert', type=Path, help='PEM certificate chain for the separate nginx pod')
    parser.add_argument('--tls-key', type=Path, help='PEM private key for the separate nginx pod')
    parser.add_argument('--image', default='ghcr.io/ryan-mcd/strix-halo-manager:test', help='console, controller and gateway image')
    parser.add_argument('--driver-image', default='localhost/strix-podman-driver:test')
    args = parser.parse_args()
    if bool(args.tls_cert) != bool(args.tls_key) or ((args.tls_cert or args.tls_key) and not args.origin):
        parser.error('--tls-cert and --tls-key must be provided together with --origin')
    if args.origin:
        origin = urlsplit(args.origin)
        try:
            origin_port = origin.port
        except ValueError:
            parser.error('origin port must be valid')
        if (origin.scheme not in ('http', 'https') or not origin.hostname or origin.username or origin.password
                or origin.path or origin.query or origin.fragment):
            parser.error('origin must be an HTTP or HTTPS origin without a path, credentials, query or fragment')
        if args.tls_cert and (not args.tls_cert.is_file() or not args.tls_key.is_file()):
            parser.error('TLS certificate and key must be readable files')
        if args.tls_cert and origin.scheme != 'https':
            parser.error('a TLS-enabled proxy requires an HTTPS origin')
        args.proxy_port = args.proxy_port if args.proxy_port is not None else (origin_port or 8443)
        if not 1 <= args.proxy_port <= 65535:
            parser.error('proxy port must be between 1 and 65535')
    elif args.proxy_port is not None:
        parser.error('--proxy-port requires --origin')
    service_ports = (args.provider_port, args.gateway_control_port, args.controller_port, args.driver_port)
    if not all(1 <= port <= 65535 for port in service_ports):
        parser.error('ports must be between 1 and 65535')
    if len(set(service_ports)) != len(service_ports):
        parser.error('provider, gateway control, controller and driver ports must differ')
    if os.geteuid() == 0:
        parser.error('this setup is for a non-root Podman account')
    if not re.fullmatch(r'[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?', args.installation):
        parser.error('installation must be a lowercase identifier')
    if not args.root.is_absolute() or not args.socket.is_absolute():
        parser.error('root and socket must be absolute paths')
    parent = args.root.parent.resolve(strict=True)
    root = parent / args.root.name
    if args.root != root or args.root.name in ('.', '..'):
        parser.error('root must have a canonical parent and a simple final name')
    if args.socket != args.socket.resolve(strict=False):
        parser.error('socket path must be canonical')
    if args.origin and args.socket.parent != root / 'api':
        parser.error('kube play requires a dedicated socket inside ROOT/api to avoid relabeling a shared Podman socket directory')
    if args.origin and args.proxy_port in (8090, 18081):
        parser.error('proxy port must differ from console port 8090 and gateway port 18081')
    if args.origin and (set(service_ports) & {8090, args.proxy_port, 18081}):
        parser.error(f'provider, gateway control and controller ports must differ from 8090, {args.proxy_port} and 18081')
    model_path = None
    if args.model is not None:
        if args.model.is_symlink() or not args.model.is_file():
            parser.error('model must be a regular file, not a symlink')
        model_path = args.model.resolve(strict=True)
        metadata = model_path.stat()
        if not stat.S_ISREG(metadata.st_mode) or metadata.st_size != MODEL_SIZE:
            parser.error('model size does not match the test manifest')
    ca_bundle = args.ca_bundle.resolve(strict=True)
    if not ca_bundle.is_file() or not 0 < ca_bundle.stat().st_size <= 4 * 1024 * 1024:
        parser.error('CA bundle must be a readable PEM file of at most 4 MiB')
    model_ref = {'id': 'smollm2-135m-q4', 'revision': MODEL_SHA}
    runtime_ref = {'id': 'llama-vulkan-test', 'revision': RUNTIME_REVISION}
    filename = 'model.gguf' if model_path else 'SmolLM2-135M-Instruct-Q4_K_M.gguf'
    source_spec = ({'kind': 'offline'} if model_path else {'kind': 'hugging_face',
        'repo': 'bartowski/SmolLM2-135M-Instruct-GGUF',
        'commit': '09816acd5d99df7be770d85ea30822623dab342c', 'first': filename})
    model = {
        'schema': 1, 'reference': model_ref, 'name': 'SmolLM2 135M Instruct Q4_K_M',
        'architecture': 'SmolLM2', 'format': 'gguf', 'quantization': 'Q4_K_M',
        'tokenizer': 'smollm2-gguf', 'source': source_spec,
        'files': [{'path': filename, 'digest': MODEL_SHA, 'bytes': MODEL_SIZE, 'role': 'weights'}],
        # 30 layers, 192 K and 192 V values per token, using f16 cache.
        'estimated_kv_bytes_per_token': 23040, 'compatibility': [],
    }
    runtime = {
        'schema': 1, 'reference': runtime_ref, 'name': 'llama.cpp Vulkan test',
        'version': 'pinned platform image', 'image': IMAGE, 'adapter': 'ai_box_gguf_v1',
        'target': 'gfx1151', 'formats': ['gguf'], 'capabilities': ['chat', 'api_metrics', 'fixed_benchmark'],
        'parameters': {'context': {'label': 'Context (tokens)', 'min': 512, 'max': 4096, 'default': 2048}},
    }
    profile = {'schema': 1, 'id': 'smollm-test', 'model': model_ref, 'runtime': runtime_ref,
               'alias': 'smollm-test', 'settings': {'context': 2048}}
    alternate = {'schema': 1, 'id': 'smollm-small', 'model': model_ref, 'runtime': runtime_ref,
                 'alias': 'smollm-test', 'settings': {'context': 1024}}
    os.umask(0o077)
    root.mkdir(mode=0o700)  # Fail if anything already exists at the destination.
    try:
        for name in ('models', 'offline', 'journal', 'state', 'secrets', 'api'):
            (root / name).mkdir(mode=0o700)
        if model_path:
            source = root / 'offline' / model_ref['id'] / model_ref['revision']
            source.mkdir(mode=0o700, parents=True)
            digest = hashlib.sha256()
            with model_path.open('rb') as original, (source / 'model.gguf').open('xb') as target:
                while chunk := original.read(1024 * 1024):
                    digest.update(chunk)
                    target.write(chunk)
            if digest.hexdigest() != MODEL_SHA or (source / 'model.gguf').stat().st_size != MODEL_SIZE:
                raise ValueError('model content does not match the test manifest')
        shutil.copyfile(ca_bundle, root / 'hub-ca.pem')
        for name in ('operator', 'viewer', 'gateway', 'provider', 'controller', 'driver'):
            (root / 'secrets' / name).write_text(secrets.token_hex(32))
        for role in ('controller', 'driver'):
            write_private_tls(root, role)
        config = {
            'socket': str(args.socket), 'installation_id': args.installation,
            'artifact_store': str(root / 'models'), 'offline_source': str(root / 'offline'),
            'hub_ca_bundle': str(root / 'hub-ca.pem'), 'operator_hub_gguf': True, 'journal': str(root / 'journal'),
            'serving_credential': str(root / 'secrets/provider'),
            'gateway_credential': str(root / 'secrets/gateway'),
            'gateway_control': f'127.0.0.1:{args.gateway_control_port}',
            'provider': f'127.0.0.1:{args.provider_port}',
            'artifact_owner_uid': os.geteuid(), 'selinux_shared_relabel': True,
            'memory_reserve_bytes': 2147483648, 'runtime_overhead_bytes': 1073741824,
            'gpu': {'kind': 'direct', 'render_node': '/dev/dri/renderD128'},
            'api_mode': 'rootless', 'network': 'pasta',
            'plans': [{'profile': item, 'model': model, 'runtime': runtime}
                      for item in (profile, alternate)],
        }
        for name, value in [('backend.json', config), ('catalog.json', {'models': [model], 'runtimes': [runtime]}),
                            ('profile.json', profile), ('profile-alternate.json', alternate)]:
            (root / name).write_text(json.dumps(value, indent=2) + '\n')
        if args.origin:
            write_environment(root, args)
    except BaseException:
        shutil.rmtree(root)
        raise
    print(f'Prepared {root}. Review backend.json and the SELinux relabel choice before use.')
    print(f'Operator token file: {root / "secrets/operator"}')
    print(f'Import the model, then save the profile described in {root / "profile.json"}.')
    print(f'For switching and rollback, also save {root / "profile-alternate.json"}.')


def write_private_tls(root, role):
    """Issue a role-specific certificate for its private loopback listener."""
    tls = root / f'{role}-tls'
    tls.mkdir(mode=0o700)

    def openssl(*args):
        result = subprocess.run(['openssl', *args], capture_output=True, text=True, timeout=30)
        if result.returncode:
            raise ValueError(f'could not prepare {role} TLS: {result.stderr.strip()}')

    with tempfile.TemporaryDirectory(dir=tls) as directory:
        scratch = Path(directory)
        ca = scratch / 'ca.pem'
        signing_key = scratch / 'ca-key.pem'
        csr = scratch / 'server.csr'
        extensions = scratch / 'server.ext'
        extensions.write_text(
            'basicConstraints=critical,CA:FALSE\n'
            'keyUsage=critical,digitalSignature\n'
            'extendedKeyUsage=serverAuth\n'
            'subjectKeyIdentifier=hash\n'
            'authorityKeyIdentifier=keyid\n'
            'subjectAltName=IP:127.0.0.1\n'
        )
        new_key = ('-newkey', 'ec', '-pkeyopt', 'ec_paramgen_curve:P-256', '-noenc')
        openssl('req', '-new', '-x509', *new_key, '-sha256', '-days', '365',
                '-subj', f'/CN=Strix {role} CA',
                '-addext', 'basicConstraints=critical,CA:TRUE,pathlen:0',
                '-addext', 'keyUsage=critical,keyCertSign', '-keyout', signing_key, '-out', ca)
        openssl('req', '-new', *new_key, '-subj', f'/CN=Strix {role}',
                '-keyout', tls / 'server-key.pem', '-out', csr)
        openssl('x509', '-req', '-in', csr, '-CA', ca, '-CAkey', signing_key,
                '-CAcreateserial', '-sha256', '-days', '365', '-extfile', extensions,
                '-out', tls / 'server.pem')
        shutil.copyfile(ca, tls / 'ca.pem')


def write_environment(root, args):
    """Prepare files and settings for the kube-play manifests."""
    (root / 'nginx-tmp').mkdir(mode=0o700)
    if args.tls_cert:
        tls = root / 'tls'
        tls.mkdir(mode=0o700)
        shutil.copyfile(args.tls_cert, tls / 'fullchain.pem')
        shutil.copyfile(args.tls_key, tls / 'privkey.pem')
    if Path('/sys/fs/selinux/enforce').exists():
        # kube play leaves existing hostPath files with their host labels.
        shared = ('secrets/operator', 'secrets/viewer', 'secrets/controller',
                  'secrets/gateway', 'secrets/provider', 'secrets/driver', 'controller-tls/ca.pem',
                  'controller-tls/server.pem', 'controller-tls/server-key.pem', 'driver-tls/ca.pem',
                  'catalog.json', 'state')
        result = subprocess.run(['chcon', '-t', 'container_file_t', '-l', 's0',
                                 *(root / name for name in shared)],
                                capture_output=True, text=True, timeout=10)
        if result.returncode:
            raise ValueError(f'could not label the console and gateway mounts: {result.stderr.strip()}')
    values = {
        'STRIX_ROOT': str(root), 'STRIX_API_SOCKET': str(args.socket),
        'STRIX_UID': str(os.geteuid()), 'STRIX_GID': str(os.getegid()),
        'STRIX_ORIGIN': args.origin, 'STRIX_PROXY_PORT': str(args.proxy_port),
        'STRIX_PROVIDER_PORT': str(args.provider_port),
        'STRIX_GATEWAY_CONTROL_PORT': str(args.gateway_control_port),
        'STRIX_CONTROLLER_PORT': str(args.controller_port),
        'STRIX_DRIVER_PORT': str(args.driver_port),
        'STRIX_DRIVER_INSTALLATION': args.installation,
        'STRIX_DRIVER_HUB_DISCOVERY': '1',
        'STRIX_IMAGE': args.image,
        'STRIX_DRIVER_IMAGE': args.driver_image,
        'STRIX_ALLOW_HTTP': '1' if args.origin.startswith('http://') else '0',
        'STRIX_TLS': '1' if args.tls_cert else '0',
    }
    (root / '.env').write_text(''.join(f'{key}={shlex.quote(value)}\n' for key, value in values.items()))


if __name__ == '__main__':
    main()
