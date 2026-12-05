#!/usr/bin/env python3
"""Exercise the production binaries, forced SSH, Bifrost and physical vLLM in a disposable container."""
import concurrent.futures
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
import sys
import tempfile
import threading
import time
import urllib.request
from unittest.mock import patch

if not __debug__:
    raise RuntimeError('Cross-engine diagnostics require Python assertions to be enabled')

FIXTURE = Path(__file__).resolve().parent
HOST = FIXTURE / 'host/system_files/usr/share/ai-box'
OUTPUT = Path('/evidence')
ORIGIN = 'https://localhost:8443'
GATEWAY = 'http://127.0.0.1:8081'
RENDER = Path('/dev/dri/renderD128')
PROFILES = ('chain-llama', 'chain-vllm', 'chain-broken')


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


def engine(operation, **values):
    request = {'operation': operation, **values}
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as channel:
        channel.settimeout(30)
        channel.connect('/controller/control.sock')
        channel.sendall((json.dumps(request) + '\n').encode())
        with channel.makefile('rb') as response:
            result = json.loads(response.readline(65537))
    if not result['ok']:
        raise RuntimeError('fixture controller: ' + result['error'])
    return result['result']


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
            state = engine('status')
            info = f"ActiveEnterTimestampMonotonic={state['epoch']}\n" if state['running'] else ''
            return subprocess.CompletedProcess(command, 0, info, '')
        elif operation == 'stop' and unit == bridge.UNIT:
            engine('stop')
            return subprocess.CompletedProcess(command, 0, '', '')
        if operation == 'is-active' and command[-1] == 'ai-box-bifrost.service':
            return subprocess.CompletedProcess(command, 0 if running('gateway') else 3)
        raise RuntimeError(f'unexpected fixture Systemd command {command}')

    def fixture_status():
        return {'linger': True, 'service': {'ActiveState': 'active' if engine('status')['running'] else 'inactive'}}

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
        adapter = 'vllm' if config.get('adapter') == 'vllm_rocm_v1' else 'llama'
        engine('start', adapter=adapter, alias=config['model_alias'])
        if running('gateway') is None:
            start_gateway()

    def check_image(config, **_):
        assert config['image'] in {json.loads((FIXTURE / name).read_text())['image'] for name in ('runtime.json', 'llama-runtime.json')}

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
    source = FIXTURE / 'model'
    runtime = json.loads((FIXTURE / 'runtime.json').read_text())
    llama_runtime = json.loads((FIXTURE / 'llama-runtime.json').read_text())
    model = json.loads((FIXTURE / 'model.json').read_text())
    model['source'] = {'kind': 'offline'}
    vllm_profile = json.loads((FIXTURE / 'profile.json').read_text())
    vllm_profile['settings'].update(context=512, memory_gib=10, parallel=1, gpu_memory_percent=5)
    gguf = FIXTURE / 'model.gguf'
    with gguf.open('rb') as stream:
        gguf_digest = hashlib.file_digest(stream, 'sha256').hexdigest()
    assert gguf_digest == '2e8040ceae7815abe0dcb3540b9995eaa1fa0d2ca9e797d0a635ae4433c68c2d'
    llama_model = {'schema': 1, 'reference': {'id': 'chain-smollm2', 'revision': gguf_digest},
                   'name': 'SmolLM2 135M Instruct Q4_K_M', 'architecture': 'LlamaForCausalLM', 'format': 'gguf',
                   'quantization': 'Q4_K_M', 'tokenizer': 'smollm2-135m-instruct', 'source': {'kind': 'offline'},
                   'files': [{'path': 'model.gguf', 'digest': gguf_digest, 'bytes': gguf.stat().st_size, 'role': 'weights'}]}
    llama_profile = {'schema': 1, 'id': PROFILES[0], 'alias': PROFILES[0], 'model': llama_model['reference'],
                     'runtime': llama_runtime['reference'], 'settings': {'context': 512, 'memory_gib': 4}}
    profiles = [llama_profile, dict(vllm_profile, id=PROFILES[1], alias=PROFILES[1]),
                dict(vllm_profile, id=PROFILES[2], alias=PROFILES[2])]
    digest = model['reference']['revision']
    model_dir = transport.SERVING_HOME / '.local/share/ai-box/models' / model['reference']['id'] / digest
    llama_dir = transport.SERVING_HOME / '.local/share/ai-box/models' / llama_model['reference']['id'] / gguf_digest
    model_dir.mkdir(parents=True)
    llama_dir.mkdir(parents=True)
    shutil.copyfile(gguf, llama_dir / 'model.gguf')
    for entry in model['files']:
        path = source / entry['path']
        with path.open('rb') as stream:
            assert hashlib.file_digest(stream, 'sha256').hexdigest() == entry['digest']
        assert path.stat().st_size == entry['bytes']
        shutil.copyfile(path, model_dir / entry['path'])
    for path in [model_dir, llama_dir, *model_dir.parents[:5], *llama_dir.parents[:5],
                 *model_dir.iterdir(), *llama_dir.iterdir()]:
        os.chown(path, serving_uid, serving_gid)
    private_file(settings / 'api-key', (FIXTURE / 'backend-key').read_text().strip(), serving_uid, serving_gid)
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
        'approved': [{'profile': profiles[0], 'model': llama_model, 'runtime': llama_runtime, 'model_directory': str(llama_dir)},
                     *[{'profile': item, 'model': model, 'runtime': runtime, 'model_directory': str(model_dir)} for item in profiles[1:]]],
    }))
    (work / 'catalog.json').write_text(json.dumps({'models':[llama_model, model], 'runtimes':[llama_runtime, runtime]}))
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
        verification = run_scenarios(work, profiles, context, settings, transport, ssh_client, console, broker, env, processes)
    manager = os.environ.get('STRIX_FIXTURE_SYSTEMD', '0')
    verification.update(model_revision=digest, pci=pci,
                        runtime_image=runtime['image'], compiled_console_scope='production executable from OCI archive',
                        service_manager={'0': 'fixture controller for separate runtime containers',
                                         '1': 'fixture controller with transient systemd units',
                                         'quadlet': 'fixture controller with host-rendered diagnostic Quadlets'}[manager],
                        model_source='verified offline fixture',
                        runtime_options=('host-rendered vLLM settings; eager mode not requested' if manager == 'quadlet'
                                         else 'vLLM enforce eager'),
                        selinux_container_label='disabled for diagnostic')
    filename = 'cross-engine-chain.json'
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


def run_scenarios(work, profiles, context, settings, transport, ssh_client, console, broker, env, processes):
    from qualify_hardware import has_completion, http, run_job, session, verify_console_ingress
    verify_console_ingress(ORIGIN, (work / 'viewer').read_text().strip(), tls=context)
    client = session(tls=context)
    assert http(client, ORIGIN, '/api/v1/login', {'token': (work / 'operator').read_text().strip()})['role'] == 'operator'
    profile = profiles[0]
    for item in profiles:
        assert http(client, ORIGIN, '/api/v1/preview', item)['approved']
        http(client, ORIGIN, '/api/v1/profiles', item, expected=201)
    def job(action, *, opener=None, **values):
        return run_job(opener or client, ORIGIN, {'action': action, **values}, 180)
    def state():
        return http(client, ORIGIN, '/api/v1/status')
    def failure(target, expected, require_active=False):
        submitted = http(client, ORIGIN, '/api/v1/jobs', {'action': 'activate', 'profile': target},
                         key=secrets.token_hex(16), expected=202)['job_id']
        if require_active:
            assert active_requests() > 0, 'no active request at conflicting activation submission'
        deadline = time.monotonic() + 180
        while time.monotonic() < deadline:
            log = http(client, ORIGIN, f'/api/v1/jobs/{submitted}/log')
            if log['job']['phase'] in ('failed', 'cancelled', 'succeeded'):
                assert log['job']['error'] == expected, log['job']
                return [event['event'] for event in log['events']]
            time.sleep(.5)
        raise RuntimeError('expected activation failure did not terminate')
    def completion(alias, count=16):
        answer = http(session(), GATEWAY, '/v1/chat/completions', {'model': 'local/' + alias,
            'messages': [{'role': 'user', 'content': 'Count slowly from one to one hundred.'}],
            'max_tokens': count, 'ignore_eos': True}, (settings / 'gateway-key').read_text().strip())
        assert has_completion(answer) and answer['usage']['completion_tokens'] > 0
        return answer['usage']['completion_tokens']
    def active_requests():
        req = urllib.request.Request('http://127.0.0.1:8080/metrics',
                                     headers={'Authorization': 'Bearer ' + (settings / 'api-key').read_text().strip()})
        with session().open(req, timeout=2) as response:
            match = re.search(rb'^llamacpp:requests_processing\s+([0-9]+(?:\.[0-9]+)?)',
                              response.read(1024 * 1024), re.M)
        return float(match[1]) if match else 0
    def quiesce():
        process_env = {**os.environ, 'HOME': str(transport.SERVING_HOME)}
        subprocess.run([sys.executable, __file__, '--stop-gateway'], check=True,
                       user=transport.ACCOUNT, env=process_env)
        with socket.socket() as probe:
            assert probe.connect_ex(('127.0.0.1', 8081)) != 0
    @contextmanager
    def measured(scenario):
        from measure_linux import measure
        started, stop_sampling = threading.Event(), threading.Event()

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

    with measured('import'):
        imported, _ = job('import', model=profile['model'])
        imported_vllm, _ = job('import', model=profiles[1]['model'])
    assert http(client, ORIGIN, '/api/v1/preview', profile)['imported']
    assert http(client, ORIGIN, '/api/v1/preview', profiles[1])['imported']
    with measured('logs'):
        for _ in range(16):
            assert http(client, ORIGIN, f'/api/v1/jobs/{imported}/log')['events']
            time.sleep(.25)
    staged, _ = job('stage', profile=profile['id'])
    staged_vllm, _ = job('stage', profile=profiles[1]['id'])
    activated, _ = job('activate', profile=profile['id'])
    assert state()['deployment']['active'] == profile['id']
    initial_reply = completion(profile['alias'])
    llama_benchmark_id, llama_state = job('benchmark')
    llama_benchmark = llama_state['benchmarks'][0]
    assert llama_benchmark['profile'] == profile['id'] and llama_benchmark['output_tokens'] > 0
    assert llama_benchmark['ttft_ms'] > 0 and llama_benchmark['simulated'] is False
    second = session(tls=context)
    assert http(second, ORIGIN, '/api/v1/login', {'token': (work / 'operator').read_text().strip()})['role'] == 'operator'
    with concurrent.futures.ThreadPoolExecutor(max_workers=10) as workers:
        inference = [workers.submit(completion, profile['alias'], 300) for _ in range(8)]
        concurrent_requests = 0
        while any(not item.done() for item in inference) and not concurrent_requests:
            concurrent_requests = active_requests()
            time.sleep(.01)
        assert concurrent_requests > 0, 'llama.cpp did not confirm in-flight inference'
        keep = workers.submit(job, 'activate', opener=second, profile=profile['id'])
        gate_events = failure(profiles[1]['id'], 'host_drain_failed_or_external_change', require_active=True)
        guarded_reply = sum(item.result() for item in inference)
        kept, _ = keep.result()
    assert state()['deployment']['active'] == profile['id']
    quiesce()
    rollback_events = failure(profiles[2]['id'], 'host_load_failed')
    assert 'previous_profile_restored' in rollback_events
    assert state()['deployment']['active'] == profile['id']
    restored_reply = completion(profile['alias'])
    quiesce()
    with measured('switch'):
        switched, _ = job('activate', profile=profiles[1]['id'])
    assert state()['deployment']['active'] == profiles[1]['id']
    terminate(console)
    offline_reply = completion(profiles[1]['alias'])
    console = transport.as_console([str(FIXTURE / 'strix-manager')], env=env)
    processes.callback(terminate, console)
    await_console(context)
    client = session(tls=context)
    assert http(client, ORIGIN, '/api/v1/login', {'token': (work / 'operator').read_text().strip()})['role'] == 'operator'
    benchmark_id, after = job('benchmark')
    benchmark = after['benchmarks'][0]
    assert benchmark['profile'] == profiles[1]['id'] and benchmark['output_tokens'] > 0
    assert benchmark['ttft_ms'] > 0 and benchmark['simulated'] is False
    previous = next(item for item in after['benchmarks'] if item['profile'] == profile['id'])
    assert previous == llama_benchmark
    assert benchmark['context'] == previous['context'] == 512
    assert benchmark['concurrency'] == previous['concurrency'] == 1
    assert benchmark['warm'] is True and previous['warm'] is True
    assert benchmark['runtime_image'] != previous['runtime_image']
    before_stop = state()
    reply = subprocess.run(['ssh', '-T', '-F', str(ssh_client), '-o', 'BatchMode=yes',
                            '-o', 'StrictHostKeyChecking=yes', transport.ACCOUNT + '@localhost'],
                           user=transport.CONSOLE_UID, group=transport.CONSOLE_UID, extra_groups=[],
                           input=json.dumps({'operation': 'stop', 'args': {}}), text=True,
                           capture_output=True, timeout=30, check=True)
    stopped = json.loads(reply.stdout)
    assert stopped['ok'] and stopped['result']['service']['ActiveState'] == 'inactive'
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        after_stop = state()
        if (after_stop['deployment']['active'] is None and after_stop['history']
                and after_stop['history'][-1]['backend_status'] == 'inactive'):
            break
        time.sleep(.2)
    else:
        raise RuntimeError('console did not reconcile the external vLLM stop')
    assert before_stop['deployment']['active'] == profiles[1]['id']
    assert after_stop['deployment']['desired'] == after_stop['deployment']['last_good'] == profiles[1]['id']
    assert [item['id'] for item in before_stop['jobs']] == [item['id'] for item in after_stop['jobs']]
    return {'jobs': {'import': imported, 'import_vllm': imported_vllm, 'stage': staged, 'stage_vllm': staged_vllm, 'activate': activated,
                     'llama_benchmark': llama_benchmark_id, 'benchmark': benchmark_id,
                     'keep_current': kept, 'switch': switched}, 'runtime_active_requests_before_switch': concurrent_requests,
            'completion_output_tokens': {'initial': initial_reply, 'guarded': guarded_reply,
                                         'restored': restored_reply, 'while_console_stopped': offline_reply},
            'gateway_admission_failure': gate_events, 'rollback': rollback_events, 'benchmark': benchmark,
            'llama_benchmark': llama_benchmark,
            'external_ssh_stop': {'before': before_stop['deployment']['active'],
                                  'after': after_stop['deployment']['active'],
                                  'desired': after_stop['deployment']['desired'],
                                  'backend_status': 'inactive'}}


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
        try:
            exercise(directory)
        finally:
            engine('stop')
    print('PASS: cross-engine import, guarded switch, rollback, console restart, benchmark and terminal-stop reconciliation')
