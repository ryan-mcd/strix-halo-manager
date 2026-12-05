#!/usr/bin/env python3
"""Exercise the production binaries, forced SSH, Bifrost and physical llama.cpp in a disposable container."""
import concurrent.futures
import base64
from contextlib import ExitStack, contextmanager
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import re
import secrets
import shlex
import shutil
import signal
import socket
import ssl
import subprocess
import struct
import sys
import tempfile
import threading
import time
import urllib.request
import zlib
from unittest.mock import patch

FIXTURE = Path(__file__).resolve().parent
HOST = FIXTURE / 'host/system_files/usr/share/ai-box'
OUTPUT = Path('/evidence')
ORIGIN = 'https://localhost:8443'
GATEWAY = 'http://127.0.0.1:8081'
RENDER = Path('/dev/dri/renderD128')
PROFILES = ('chain-first', 'chain-second', 'chain-broken', 'chain-no-metrics')


def module(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    result = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(result)
    return result


def pidfile(service):
    return Path.home() / '.config' / 'ai-box' / f'fixture-{service}.pid'


def process_state(pid):
    try:
        fields = Path(f'/proc/{pid}/stat').read_text().rsplit(')', 1)[1].split()
        return fields[19] if fields[0] != 'Z' else None
    except FileNotFoundError:
        return None


def running(service):
    record = pidfile(service)
    if record.is_file():
        pid, epoch = record.read_text().split()
        if process_state(int(pid)) == epoch:
            return int(pid)
    return None


def stop(service):
    if pid := running(service):
        os.kill(pid, signal.SIGTERM)
        deadline = time.monotonic() + 8
        while running(service) and time.monotonic() < deadline:
            time.sleep(.05)
        if running(service):
            raise RuntimeError(f'fixture {service} did not terminate')
    pidfile(service).unlink(missing_ok=True)


def start(service, command, cwd, env=None):
    with pidfile(service).with_suffix('.log').open('ab') as log:
        process = subprocess.Popen(command, cwd=cwd, env=env, stdin=subprocess.DEVNULL,
                                   stdout=log, stderr=log, start_new_session=True)
    epoch = process_state(process.pid)
    if epoch is None:
        raise RuntimeError(f'fixture {service} exited at startup')
    pidfile(service).write_text(f'{process.pid} {epoch}')


def serve():
    # Replace the service manager and image acquisition only. Exercise the real serving
    # dispatcher, operation locks, verifier, probes, drain logic and benchmark adapter.
    bridge = module('patched_chain_bridge', HOST / 'service.py')
    gateway = module('patched_chain_gateway', HOST / 'bifrost.py')
    bridge.__file__ = __file__
    settings = Path.home() / '.config' / 'ai-box'
    run_command = subprocess.run

    def fixture_systemctl(command, **kwargs):
        if command[:2] != ['systemctl', '--user']:
            return run_command(command, **kwargs)
        operation, unit = command[2:4]
        if unit == 'ai-box-bifrost.service':
            active = bool(running('gateway'))
            if operation == 'show':
                return subprocess.CompletedProcess(command, 0, 'active\n' if active else 'inactive\n', '')
        elif operation == 'show' and unit == bridge.UNIT:
            pid = running('backend')
            # Systemd cgroup metrics are outside this experiment.
            scale = os.sysconf('SC_CLK_TCK')
            info = f'ActiveEnterTimestampMonotonic={int(process_state(pid)) * 1_000_000 // scale}\n' if pid else ''
            return subprocess.CompletedProcess(command, 0, info, '')
        elif operation == 'stop' and unit == bridge.UNIT:
            stop('backend')
            return subprocess.CompletedProcess(command, 0, '', '')
        if operation == 'is-active' and command[-1] == 'ai-box-bifrost.service':
            return subprocess.CompletedProcess(command, 0 if running('gateway') else 3)
        raise RuntimeError(f'unexpected fixture Systemd command {command}')

    def fixture_status():
        return {'linger': True, 'service': {'ActiveState': 'active' if running('backend') else 'inactive'}}

    def fixture_doctor():
        report = original_doctor()
        report['ready'] = any(device['vendor'] == '0x1002' and device['accessible']
                              for device in report['render_devices'])
        return report

    def start_gateway():
        app = settings / 'bifrost'
        app.mkdir(exist_ok=True)
        config = gateway.configuration(8080)
        config['framework']['pricing']['pricing_url'] = (FIXTURE / 'empty-catalog.json').as_uri()
        config['framework']['pricing']['model_parameters_url'] = (FIXTURE / 'empty-catalog.json').as_uri()
        (app / 'config.json').write_text(json.dumps(config))
        env = {'HOME': str(app), 'PATH': '/usr/bin', 'GOMEMLIMIT': '450MiB',
               'AI_BOX_BACKEND_KEY': (settings / 'api-key').read_text().strip(),
               'AI_BOX_BIFROST_KEY': (settings / 'gateway-key').read_text().strip(),
               'AI_BOX_BIFROST_ADMIN_PASSWORD': (settings / 'admin-key').read_text().strip(),
               'AI_BOX_BIFROST_ENCRYPTION_KEY': (settings / 'encryption-key').read_text().strip()}
        start('gateway', [str(FIXTURE / 'bifrost'), '-app-dir', str(app), '-host', '127.0.0.1', '-port', '8081',
                          '-log-level', 'warn'], app, env)

    def fixture_install(filename, activate):
        assert activate
        config = bridge.runtime.validated(bridge.runtime.read_config(filename))
        if config['model_alias'] == 'chain-broken':
            raise ValueError('intentional post-drain fixture failure')
        unit = bridge.runtime.render(config)
        launch = next(line.removeprefix('Exec=') for line in unit.splitlines() if line.startswith('Exec='))
        argv = shlex.split(launch)
        argv[argv.index('/models/' + config['model_file'])] = str(Path(config['model_dir']) / config['model_file'])
        if config.get('vision_file'):
            argv[argv.index('/models/' + config['vision_file'])] = str(Path(config['model_dir']) / config['vision_file'])
        if config.get('draft_file'):
            argv[argv.index('/models/' + config['draft_file'])] = str(Path(config['model_dir']) / config['draft_file'])
        argv[argv.index('/run/secrets/ai-box-api-key')] = str(settings / 'api-key')
        argv[argv.index('0.0.0.0')] = '127.0.0.1'
        if config['model_alias'] == 'chain-no-metrics':
            argv.remove('--metrics')
        argv.extend(['--verbosity', '5'])
        start('backend', argv, settings)
        if running('gateway') is None:
            start_gateway()

    def check_image(config, **_):
        assert config['image'] == json.loads((FIXTURE / 'runtime.json').read_text())['image']

    original_doctor = bridge.runtime.doctor
    original_dispatch = bridge.dispatch

    def trace_dispatch(request):
        try:
            return original_dispatch(request)
        except Exception as error:
            with (settings / 'fixture-rpc-errors.log').open('a') as log:
                print(request.get('operation'), type(error).__name__, error, file=log)
            raise

    with ExitStack() as guards:
        for namespace, name, implementation in [
            (bridge, 'status', fixture_status), (bridge, 'dispatch', trace_dispatch),
            (bridge.runtime, 'doctor', fixture_doctor),
            (bridge.runtime, 'install', fixture_install), (bridge.runtime, 'acquire_runtime_image', check_image),
            (bridge.subprocess, 'run', fixture_systemctl),
        ]:
            guards.enter_context(patch.object(namespace, name, implementation))
        return bridge.main(worker=sys.argv[1:] == ['--import-worker'])


def exercise(work):
    transport = module('isolated_ssh', FIXTURE / 'check-cancel-transport.py')
    sshd, ssh_client = transport.start_ssh(work, __file__)
    try:
        _exercise(work, transport, ssh_client)
    finally:
        for name in ('fixture-rpc-errors.log', 'fixture-backend.log', 'fixture-gateway.log'):
            path = transport.SERVING_HOME / '.config' / 'ai-box' / name
            if path.is_file():
                # The fixture uses only generated credentials and synthetic inference inputs.
                shutil.copyfile(path, OUTPUT / name)
        sshd.terminate()
        sshd.wait(timeout=6)


def _exercise(work, transport, ssh_client):
    settings = transport.SERVING_HOME / '.config' / 'ai-box'
    serving_uid = settings.stat().st_uid
    serving_gid = settings.stat().st_gid
    source = FIXTURE / 'model.gguf'
    runtime = json.loads((FIXTURE / 'runtime.json').read_text())
    metadata = json.loads((FIXTURE / 'model-metadata.json').read_text())
    with source.open('rb') as model_stream:
        digest = hashlib.file_digest(model_stream, 'sha256').hexdigest()
    assert digest == metadata['file']['sha256'] and source.stat().st_size == metadata['file']['size']
    import_only = sys.argv[1:] == ['--import-only']
    vision_mode = sys.argv[1:] == ['--vision']
    draft_mode = sys.argv[1:] == ['--draft']
    extension_mode = sys.argv[1:] in (['--extension'], ['--extension-browser'])
    if not import_only and not vision_mode and not draft_mode:
        assert digest == '2e8040ceae7815abe0dcb3540b9995eaa1fa0d2ca9e797d0a635ae4433c68c2d'
    model = {'schema':1, 'reference':{'id':'chain-smollm2', 'revision':digest},
             'name':'SmolLM2 135M Instruct Q4_K_M', 'architecture':'LlamaForCausalLM', 'format':'gguf',
             'quantization':'Q4_K_M', 'tokenizer':'smollm2-135m-instruct', 'source':{'kind':'offline'},
             'files':[{'path':'model.gguf', 'digest':digest, 'bytes':source.stat().st_size, 'role':'weights'}]}
    if vision_mode:
        projector = FIXTURE / 'projector.gguf'
        with projector.open('rb') as stream:
            projector_digest = hashlib.file_digest(stream, 'sha256').hexdigest()
        assert projector_digest == metadata['projector']['sha256'] and projector.stat().st_size == metadata['projector']['size']
        model.update(name='SmolVLM 256M Instruct Q8_0', architecture='SmolVLM', quantization='Q8_0',
                     tokenizer='smolvlm-256m-instruct')
        model['reference'] = {'id':'chain-smolvlm',
                              'revision':hashlib.sha256((digest + projector_digest).encode()).hexdigest()}
        model['files'].append({'path':'projector.gguf', 'digest':projector_digest,
                               'bytes':projector.stat().st_size, 'role':'vision'})
    if draft_mode:
        draft = FIXTURE / 'draft.gguf'
        with draft.open('rb') as stream:
            draft_digest = hashlib.file_digest(stream, 'sha256').hexdigest()
        assert draft_digest == metadata['draft']['sha256'] and draft.stat().st_size == metadata['draft']['size']
        model['reference'] = {'id':'chain-smollm2-draft',
                              'revision':hashlib.sha256((digest + draft_digest).encode()).hexdigest()}
        model['files'].append({'path':'draft.gguf', 'digest':draft_digest,
                               'bytes':draft.stat().st_size, 'role':'draft'})
    if import_only:
        model.update({field:metadata['manifest'][field] for field in ('name', 'architecture', 'quantization', 'tokenizer')})
        model['reference']['id'] = 'qualification-gguf'
    profiles = [{'schema':1, 'id':alias, 'alias':alias, 'model':model['reference'], 'runtime':runtime['reference'],
                 'settings':{'context':2048, 'memory_gib':4}} for alias in PROFILES]
    model_dir = transport.SERVING_HOME / '.local/share/ai-box/models' / model['reference']['id'] / model['reference']['revision']
    model_dir.mkdir(parents=True)
    shutil.copyfile(source, model_dir / 'model.gguf')
    if vision_mode:
        shutil.copyfile(projector, model_dir / 'projector.gguf')
    if draft_mode:
        shutil.copyfile(draft, model_dir / 'draft.gguf')
    for path in [model_dir, *model_dir.parents[:5], *model_dir.iterdir()]:
        os.chown(path, serving_uid, serving_gid)
    private_file(settings / 'api-key', secrets.token_hex(32), serving_uid, serving_gid)
    private_file(settings / 'gateway-key', 'sk-bf-' + secrets.token_hex(32), serving_uid, serving_gid)
    private_file(settings / 'admin-key', secrets.token_hex(32), serving_uid, serving_gid)
    private_file(settings / 'encryption-key', secrets.token_hex(16), serving_uid, serving_gid)

    control = work / 'socket'
    state = work / 'state'
    for path in (control, state):
        path.mkdir(mode=0o700)
        os.chown(path, transport.CONSOLE_UID, transport.CONSOLE_UID)
    broker_config = work / 'host.json'
    pci = (Path('/sys/class/drm') / RENDER.name / 'device').resolve(strict=True).name
    broker_config.write_text(json.dumps({
        'serving_account':transport.ACCOUNT, 'console_uid':transport.CONSOLE_UID,
        'render_device':str(RENDER), 'reserve_gib':4, 'power_device':pci,
        'approved':[{'profile':profile, 'model':model, 'runtime':runtime, 'model_directory':str(model_dir)}
                    for profile in profiles],
    }))
    (work / 'catalog.json').write_text(json.dumps({'models':[] if extension_mode else [model], 'runtimes':[runtime]}))
    if extension_mode:
        (work / 'extension-model.json').write_text(json.dumps(model))
        (work / 'extension-runtime.json').write_text(json.dumps(runtime))
    for role in ('operator', 'viewer', 'broker'):
        private_file(work / role, secrets.token_hex(32), transport.CONSOLE_UID, transport.CONSOLE_UID)

    channel = control / 'control.sock'
    env = {**os.environ, 'STRIX_STATE':str(state), 'STRIX_LISTEN':'127.0.0.1:8090', 'STRIX_ORIGIN':ORIGIN,
           'STRIX_SOCKET':str(channel), 'STRIX_CATALOG_FILE':str(work / 'catalog.json'),
           'STRIX_OPERATOR_FILE':str(work / 'operator'), 'STRIX_VIEWER_FILE':str(work / 'viewer'),
           'STRIX_BROKER_TOKEN_FILE':str(work / 'broker')}
    config = work / 'Caddyfile'
    config.write_text('''{
    admin off
    auto_https disable_redirects
}
https://localhost:8443 {
    bind 127.0.0.1
    tls /fixture/tls/cert.pem /fixture/tls/key.pem
    reverse_proxy 127.0.0.1:8090 {
        flush_interval -1
    }
}
''')
    context = ssl.create_default_context(cafile=FIXTURE / 'tls/cert.pem')
    with ExitStack() as processes, (work / 'caddy.log').open('wb') as caddy_log:
        proxy = subprocess.Popen([str(FIXTURE / 'caddy'), 'run', '--config', str(config), '--adapter', 'caddyfile'],
                                 env={**os.environ, 'XDG_DATA_HOME':str(work), 'XDG_CONFIG_HOME':str(work)},
                                 stdout=caddy_log, stderr=caddy_log)
        processes.callback(terminate, proxy)
        broker = transport.as_console([str(FIXTURE / 'strix-host'), str(channel), str(broker_config),
                                       str(work / 'broker'), str(ssh_client)])
        processes.callback(terminate, broker)
        transport.wait_for(channel.exists, 'broker socket did not start')
        console = transport.as_console([str(FIXTURE / 'strix-manager')], env=env)
        processes.callback(terminate, console)
        await_console(context)
        if sys.argv[1:] == ['--extension-browser']:
            control_dir = Path('/control')
            shutil.copyfile(work / 'extension-model.json', control_dir / 'model.json')
            shutil.copyfile(work / 'extension-runtime.json', control_dir / 'runtime.json')
            shutil.copyfile(work / 'operator', control_dir / 'operator')
            (control_dir / 'ready').touch()
            deadline = time.monotonic() + 180
            while not (control_dir / 'done.json').is_file():
                if time.monotonic() >= deadline:
                    raise RuntimeError('browser extension test did not finish')
                time.sleep(.1)
            result = json.loads((control_dir / 'done.json').read_text())
            assert all(result.get(key) is True for key in ('model_registered', 'runtime_registered',
                       'typed_settings', 'unapproved_preview', 'incompatible_explained'))
        if sys.argv[1:] in (['--idle-closed'], ['--idle-viewer']):
            verification = run_idle(work, context, console, broker, sys.argv[1] == '--idle-viewer')
        else:
            verification = run_scenarios(work, profiles, context, settings, transport, ssh_client, console, broker, env, processes)
    verification.update(model_sha256=digest, model_bytes=source.stat().st_size, pci=pci,
                        runtime_image=runtime['image'], compiled_console_scope='production executable from OCI archive',
                        service_manager='fixture child processes on an isolated Podman network')
    filename = ('extension-browser-chain.json' if sys.argv[1:] == ['--extension-browser'] else
                'extension-chain.json' if extension_mode else 'vision-chain.json' if vision_mode else 'draft-chain.json' if draft_mode else 'idle-chain.json' if sys.argv[1:] in (['--idle-closed'], ['--idle-viewer'])
                else 'import-chain.json' if import_only else 'llama-chain.json')
    (OUTPUT / filename).write_text(json.dumps(verification, indent=2) + '\n')


def private_file(path, contents, uid, gid):
    path.write_text(contents + '\n')
    path.chmod(0o600)
    os.chown(path, uid, gid)


def terminate(process):
    if process.poll() is None:
        process.terminate()
        process.wait(timeout=8)


def await_console(context):
    from qualify_hardware import http, session

    deadline = time.monotonic() + 25
    while time.monotonic() < deadline:
        try:
            http(session(tls=context), ORIGIN, '/healthz', expected=204)
            return
        except RuntimeError:
            time.sleep(.2)
    raise RuntimeError('console HTTPS endpoint did not become ready')


def run_idle(work, context, console, broker, viewer):
    from measure_linux import measure
    from qualify_hardware import http, session

    scenario = 'idle_viewer' if viewer else 'idle_closed'
    stop_viewer, connected = threading.Event(), threading.Event()
    observations, reconnects = [], []

    def watch():
        client = session(tls=context)
        assert http(client, ORIGIN, '/api/v1/login', {'token': (work / 'viewer').read_text().strip()})['role'] == 'viewer'
        while not stop_viewer.is_set():
            with client.open(ORIGIN + '/api/v1/events', timeout=30) as events:
                assert events.headers.get_content_type() == 'text/event-stream'
                reconnects.append(time.monotonic())
                connected.set()
                while not stop_viewer.is_set():
                    line = events.readline(256)
                    if not line:
                        break  # The server expires streams; EventSource reconnects.
                    if line.startswith(b'data: '):
                        status = http(client, ORIGIN, '/api/v1/status')
                        assert status['role'] == 'viewer' and not status['simulated']
                        observations.append(status['now'])
            stop_viewer.wait(.5)

    with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
        watcher = pool.submit(watch) if viewer else None
        try:
            if viewer:
                assert connected.wait(20), 'viewer could not open the event stream'
            report = measure([console.pid, broker.pid], scenario, 600)
        finally:
            stop_viewer.set()
        if watcher:
            watcher.result(timeout=40)
            assert len(observations) >= 50, 'viewer missed expected telemetry updates'
    (OUTPUT / f'resource-{scenario}.json').write_text(json.dumps(report, indent=2) + '\n')
    return {'scenario': scenario, 'live_viewer_status_reads': len(observations), 'viewer_stream_connections': len(reconnects),
            'telemetry_interval_seconds': 10, 'serving_runtime': 'inactive fixture',
            'sampler': f'resource-{scenario}.json'}


def run_scenarios(work, profiles, context, settings, transport, ssh_client, console, broker, env, processes):
    from qualify_hardware import has_completion, http, run_job, session, verify_console_ingress

    viewer_key, operator_key = ((work / role).read_text().strip() for role in ('viewer', 'operator'))
    verify_console_ingress(ORIGIN, viewer_key, tls=context)

    def login():
        opener = session(tls=context)
        assert http(opener, ORIGIN, '/api/v1/login', {'token':operator_key})['role'] == 'operator'
        return opener

    def state(client):
        return http(client, ORIGIN, '/api/v1/status')

    def job(client, action, **values):
        return run_job(client, ORIGIN, {'action':action, **values}, 70)

    def failure(client, target, expected):
        submitted = http(client, ORIGIN, '/api/v1/jobs', {'action':'activate', 'profile':target},
                         key=secrets.token_hex(16), expected=202)['job_id']
        deadline = time.monotonic() + 75
        while time.monotonic() < deadline:
            log = http(client, ORIGIN, f'/api/v1/jobs/{submitted}/log')
            if log['job']['phase'] in ('failed', 'cancelled', 'succeeded'):
                assert log['job']['error'] == expected, log['job']
                return [event['event'] for event in log['events']]
            time.sleep(.5)
        raise RuntimeError('expected failure did not terminate')

    def completion(alias, count=8):
        key = (settings / 'gateway-key').read_text().strip()
        opener = session()
        deadline = time.monotonic() + 25
        while True:
            try:
                http(opener, GATEWAY, '/health')
                break
            except RuntimeError:
                if time.monotonic() >= deadline:
                    raise
                time.sleep(.2)
        value = http(opener, GATEWAY, '/v1/chat/completions', {'model':'local/' + alias,
                     'messages':[{'role':'user', 'content':'Count slowly from one to one hundred.'}],
                     'max_tokens': count}, key)
        assert has_completion(value) and value['usage']['completion_tokens'] > 0
        return value['usage']['completion_tokens']

    def quiesce():
        env = {**os.environ, 'HOME':str(transport.SERVING_HOME)}
        subprocess.run([sys.executable, __file__, '--stop-gateway'], check=True,
                       user=transport.ACCOUNT, env=env)
        with socket.socket() as probe:
            assert probe.connect_ex(('127.0.0.1', 8081)) != 0, 'Bifrost still accepts connections'

    def active_requests():
        backend_key = (settings / 'api-key').read_text().strip()
        req = urllib.request.Request('http://127.0.0.1:8080/metrics',
                                     headers={'Authorization':'Bearer ' + backend_key})
        with session().open(req, timeout=2) as response:
            counts = re.search(rb'^llamacpp:requests_processing\s+([0-9]+)', response.read(65536), re.M)
            return int(counts[1]) if counts else 0

    @contextmanager
    def measured(scenario):
        from measure_linux import measure

        started = threading.Event()
        stop_sampling = threading.Event()

        def sampling_interval(seconds):
            started.set()
            return stop_sampling.wait(seconds)

        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
            recording = pool.submit(measure, [console.pid, broker.pid], scenario, 180, sampling_interval, .25)
            try:
                assert started.wait(5), 'resource sampler did not start'
                yield
            finally:
                stop_sampling.set()
            report = recording.result()
        (OUTPUT / f'resource-{scenario}.json').write_text(json.dumps(report, indent=2) + '\n')

    operator = login()
    if sys.argv[1:] == ['--extension-browser']:
        model = json.loads((work / 'extension-model.json').read_text())
        browser_catalog = http(operator, ORIGIN, '/api/v1/catalog')
        assert any(item['reference'] == model['reference'] for item in browser_catalog['models'])
        browser_runtimes = {item['manifest']['reference']['id']:item for item in browser_catalog['runtimes']}
        assert browser_runtimes['browser-extension']['approved'] is False
        assert browser_runtimes['browser-incompatible']['approved'] is False and not state(operator)['jobs']
    if sys.argv[1:] == ['--extension']:
        model = json.loads((work / 'extension-model.json').read_text())
        original_runtime = json.loads((work / 'extension-runtime.json').read_text())
        before = http(operator, ORIGIN, '/api/v1/catalog')
        assert not before['models'] and not state(operator)['jobs']
        http(operator, ORIGIN, '/api/v1/models', model, expected=201)
        extension_runtime = json.loads(json.dumps(original_runtime))
        extension_runtime['reference'] = {'id':'llama-extension', 'revision':hashlib.sha256(b'llama-extension').hexdigest()}
        extension_runtime['name'] = 'Unapproved llama extension'
        http(operator, ORIGIN, '/api/v1/runtimes', extension_runtime, expected=201)
        extension_profile = {**profiles[0], 'id':'chain-extension', 'alias':'chain-extension',
                             'runtime':extension_runtime['reference']}
        preview = http(operator, ORIGIN, '/api/v1/preview', extension_profile)
        assert preview['approved'] is False and preview['imported'] is False
        incompatible = json.loads(json.dumps(extension_runtime))
        incompatible['reference'] = {'id':'llama-incompatible', 'revision':hashlib.sha256(b'llama-incompatible').hexdigest()}
        incompatible['formats'] = ['hf_snapshot']
        http(operator, ORIGIN, '/api/v1/runtimes', incompatible, expected=201)
        rejected = http(operator, ORIGIN, '/api/v1/preview', {**extension_profile, 'runtime':incompatible['reference']}, expected=422)
        assert rejected == {'error':'unsupported_format'} and not state(operator)['jobs']
    for profile in profiles:
        assert http(operator, ORIGIN, '/api/v1/preview', profile)['approved']
        http(operator, ORIGIN, '/api/v1/profiles', profile, expected=201)
    with measured('import'):
        imported, _ = job(operator, 'import', model=profiles[0]['model'])
    assert http(operator, ORIGIN, '/api/v1/preview', profiles[0])['imported']
    if sys.argv[1:] == ['--import-only']:
        return {'jobs':{'import':imported}, 'source':'offline', 'scope':'verified import over forced SSH'}
    with measured('logs'):
        for _ in range(16):
            assert http(operator, ORIGIN, f'/api/v1/jobs/{imported}/log')['events']
            time.sleep(.25)
    staged, _ = job(operator, 'stage', profile=PROFILES[0])
    activated, _ = job(operator, 'activate', profile=PROFILES[0])
    assert state(operator)['deployment']['active'] == PROFILES[0]
    first_reply = completion(PROFILES[0])
    assert 'offloaded 31/31 layers to GPU' in (settings / 'fixture-backend.log').read_text()
    if sys.argv[1:] in (['--extension'], ['--extension-browser']):
        benchmark_id, after = job(operator, 'benchmark')
        benchmark = after['benchmarks'][0]
        assert benchmark['profile'] == PROFILES[0] and benchmark['output_tokens'] > 0
        return {'jobs':{'import':imported, 'stage':staged, 'activate':activated, 'benchmark':benchmark_id},
                'post_start_model_registered':True, 'post_start_runtime_preview_unapproved':True,
                'browser_extension':sys.argv[1:] == ['--extension-browser'],
                'invalid_pairing_rejected_before_jobs':True, 'gateway_completion_tokens':first_reply,
                'benchmark':benchmark, 'source':'verified offline model'}
    if sys.argv[1:] == ['--draft']:
        log = (settings / 'fixture-backend.log').read_text()
        assert re.search(r'"speculative"\s*:\s*true', log) and 'called impl draft-simple' in log
        benchmark_id, after = job(operator, 'benchmark')
        benchmark = after['benchmarks'][0]
        assert benchmark['profile'] == PROFILES[0] and benchmark['output_tokens'] > 0
        return {'jobs':{'import':imported, 'stage':staged, 'activate':activated, 'benchmark':benchmark_id},
                'speculative_decoding_invoked':True, 'gateway_completion_tokens':first_reply, 'benchmark':benchmark,
                'source':'verified offline target and draft'}
    if sys.argv[1:] == ['--vision']:
        def chunk(kind, data):
            return struct.pack('>I', len(data)) + kind + data + struct.pack('>I', zlib.crc32(kind + data))
        pixels = b''.join(b'\x00' + b'\xff\x00\x00' * 64 for _ in range(64))
        png = (b'\x89PNG\r\n\x1a\n' + chunk(b'IHDR', struct.pack('>IIBBBBB', 64, 64, 8, 2, 0, 0, 0))
               + chunk(b'IDAT', zlib.compress(pixels)) + chunk(b'IEND', b''))
        picture = 'data:image/png;base64,' + base64.b64encode(png).decode()
        gateway_key = (settings / 'gateway-key').read_text().strip()
        answer = http(session(), GATEWAY, '/v1/chat/completions', {'model':'local/' + PROFILES[0],
            'messages':[{'role':'user', 'content':[{'type':'text', 'text':'What is the main color in this image? Answer in one word.'},
                                                   {'type':'image_url', 'image_url':{'url':picture}}]}],
            'max_tokens':24, 'temperature':0}, gateway_key)
        assert re.search(r'\bred\b', answer['choices'][0]['message']['content'], re.IGNORECASE)
        log = (settings / 'fixture-backend.log').read_text()
        assert 'image decoded (batch' in log and 'mtmd_backends: using Vulkan' in log
        benchmark_id, after = job(operator, 'benchmark')
        benchmark = after['benchmarks'][0]
        assert benchmark['profile'] == PROFILES[0] and benchmark['output_tokens'] > 0
        return {'jobs':{'import':imported, 'stage':staged, 'activate':activated, 'benchmark':benchmark_id},
                'image_color_recognized':True, 'vulkan_image_encoding':True, 'benchmark':benchmark,
                'source':'verified offline model and projector', 'input':'synthetic red image'}
    second_operator = login()
    with concurrent.futures.ThreadPoolExecutor() as workers:
        inference = workers.submit(completion, PROFILES[0], 512)
        concurrent_requests = 0
        while not inference.done() and not concurrent_requests:
            concurrent_requests = active_requests()
            time.sleep(.01)
        assert concurrent_requests > 0, 'the runtime did not confirm in-flight inference'
        keep_current = workers.submit(job, second_operator, 'activate', profile=PROFILES[0])
        gate_events = failure(operator, PROFILES[1], 'host_drain_failed_or_external_change')
        guarded_reply = inference.result()
        assert guarded_reply > 0
        kept, _ = keep_current.result()
    assert state(operator)['deployment']['active'] == PROFILES[0]

    quiesce()
    failure_events = failure(operator, PROFILES[2], 'host_load_failed')
    assert 'previous_profile_restored' in failure_events
    assert state(operator)['deployment']['active'] == PROFILES[0]
    restored_reply = completion(PROFILES[0])

    quiesce()
    with measured('switch'):
        switched, _ = job(operator, 'activate', profile=PROFILES[1])
    assert state(operator)['deployment']['active'] == PROFILES[1]
    terminate(console)
    offline_reply = completion(PROFILES[1])
    console = transport.as_console([str(FIXTURE / 'strix-manager')], env=env)
    processes.callback(terminate, console)
    await_console(context)
    operator = login()
    benchmark_id, after = job(operator, 'benchmark')
    benchmark = after['benchmarks'][0]
    assert benchmark['profile'] == PROFILES[1] and benchmark['output_tokens'] > 0
    assert benchmark['decode_tokens_per_second'] > 0 and benchmark['prefill_tokens_per_second'] > 0
    assert benchmark['ttft_ms'] > 0 and benchmark['simulated'] is False
    quiesce()
    metrics_disabled, _ = job(operator, 'activate', profile=PROFILES[3])
    deadline = time.monotonic() + 20
    while time.monotonic() < deadline:
        history = state(operator)['history']
        if history and history[-1]['active_profile'] == PROFILES[3]:
            break
        time.sleep(.2)
    else:
        raise RuntimeError('no telemetry arrived for the runtime with metrics disabled')
    sample = history[-1]
    assert sample['backend_status'] == 'ready' and sample['active_requests'] is None
    assert sample['queued_requests'] is None and sample['decode_tokens_per_second'] is None
    metrics_off_reply = completion(PROFILES[3])
    before_stop = state(operator)
    # Use the host's existing terminal stop operation through its restricted SSH entry point.
    reply = subprocess.run(['ssh', '-T', '-F', str(ssh_client), '-o', 'BatchMode=yes',
                            '-o', 'StrictHostKeyChecking=yes', transport.ACCOUNT + '@localhost'],
                           user=transport.CONSOLE_UID, group=transport.CONSOLE_UID, extra_groups=[],
                           input=json.dumps({'operation':'stop', 'args':{}}), text=True,
                           capture_output=True, timeout=15, check=True)
    stopped = json.loads(reply.stdout)
    assert stopped['ok'] and stopped['result']['service']['ActiveState'] == 'inactive'
    deadline = time.monotonic() + 25
    while time.monotonic() < deadline:
        after_stop = state(operator)
        if after_stop['deployment']['active'] is None and after_stop['history'][-1]['backend_status'] == 'inactive':
            break
        time.sleep(.2)
    else:
        raise RuntimeError('console did not reconcile the external SSH stop')
    assert before_stop['deployment']['active'] == PROFILES[3]
    assert after_stop['deployment']['desired'] == after_stop['deployment']['last_good'] == PROFILES[3]
    assert [j['id'] for j in before_stop['jobs']] == [j['id'] for j in after_stop['jobs']]

    return {'jobs':{'import':imported, 'stage':staged, 'activate':activated, 'switch':switched,
                    'benchmark':benchmark_id, 'keep_current':kept, 'activate_without_metrics':metrics_disabled},
            'completion_output_tokens':{'initial':first_reply, 'restored':restored_reply,
                                         'while_console_stopped':offline_reply, 'guarded_switch':guarded_reply,
                                         'metrics_disabled':metrics_off_reply},
            'runtime_active_requests_before_switch':concurrent_requests,
            'external_ssh_stop':{'before':before_stop['deployment']['active'], 'after':after_stop['deployment']['active'],
                                 'desired':after_stop['deployment']['desired'], 'backend_status':'inactive'},
            'metrics_disabled':{name:sample[name] for name in ('backend_status', 'active_requests',
                                                             'queued_requests', 'decode_tokens_per_second')},
            'gateway_admission_failure':gate_events, 'rollback':failure_events, 'benchmark':benchmark}


if __name__ == '__main__':
    if sys.argv[1:] in (['--serve'], ['--import-worker']):
        sys.exit(serve())
    if sys.argv[1:] == ['--stop-gateway']:
        stop('gateway')
        sys.exit(0)
    assert Path('/run/.containerenv').is_file() and os.geteuid() == 0
    assert {name for _, name in socket.if_nameindex()} == {'lo'}, 'run in a disposable network-disabled container'
    with tempfile.TemporaryDirectory(prefix='strix-chain-') as path:
        directory = Path(path)
        directory.chmod(0o755)
        exercise(directory)
    if sys.argv[1:] == ['--import-only']:
        print('PASS: authenticated offline import through the production console, broker and forced SSH')
        sys.exit(0)
    if sys.argv[1:] == ['--vision']:
        print('PASS: console import, activation and Bifrost vision inference')
        sys.exit(0)
    if sys.argv[1:] == ['--draft']:
        print('PASS: console import, activation and Bifrost draft-model inference')
        sys.exit(0)
    if sys.argv[1:] == ['--extension']:
        print('PASS: post-start extension registration, safe preview and approved runtime inference')
        sys.exit(0)
    if sys.argv[1:] == ['--extension-browser']:
        print('PASS: browser extension registration, safe preview and approved runtime inference')
        sys.exit(0)
    if sys.argv[1:] in (['--idle-closed'], ['--idle-viewer']):
        print('PASS: ten-minute console and broker resource measurement')
        sys.exit(0)
    print('PASS: production console over TLS, restricted SSH, verified import, GPU inference via Bifrost, guarded switch, rollback, console restart and benchmark')
