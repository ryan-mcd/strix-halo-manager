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

FIXTURE = Path(__file__).resolve().parent
HOST = FIXTURE / 'host/system_files/usr/share/ai-box'
OUTPUT = Path('/evidence')
ORIGIN = 'https://localhost:8443'
GATEWAY = 'http://127.0.0.1:8081'
RENDER = Path('/dev/dri/renderD128')
PROFILES = ('chain-vllm', 'chain-vllm-next', 'chain-vllm-broken')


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
        if config['model_alias'] == 'chain-vllm-broken':
            raise ValueError('intentional post-drain fixture failure')
        argv = ['/opt/venv/bin/python', '-m', 'vllm.entrypoints.openai.api_server',
                *bridge.runtime.runtime_adapter().vllm_arguments(config), '--enforce-eager', '--api-key',
                (settings / 'api-key').read_text().strip()]
        argv[argv.index('/models')] = config['model_dir']
        argv[argv.index('/models')] = config['model_dir']
        argv[argv.index('0.0.0.0')] = '127.0.0.1'
        env = {**os.environ, 'HOME': str(settings), 'PATH': '/opt/venv/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin', 'HF_HUB_OFFLINE': '1',
               'TRANSFORMERS_OFFLINE': '1', 'HIP_VISIBLE_DEVICES': '0',
               'LD_LIBRARY_PATH': '/opt/venv/lib/python3.12/site-packages/_rocm_sdk_core/lib:/opt/venv/lib/python3.12/site-packages/_rocm_sdk_libraries/lib'}
        start('backend', argv, settings, env)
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
    source = FIXTURE / 'model'
    runtime = json.loads((FIXTURE / 'runtime.json').read_text())
    model = json.loads((FIXTURE / 'model.json').read_text())
    model['source'] = {'kind': 'offline'}
    profile = json.loads((FIXTURE / 'profile.json').read_text())
    profile['settings'].update(context=512, memory_gib=10, parallel=1, gpu_memory_percent=5)
    profiles = [dict(profile, id=alias, alias=alias) for alias in PROFILES]
    digest = model['reference']['revision']
    model_dir = transport.SERVING_HOME / '.local/share/ai-box/models' / model['reference']['id'] / digest
    model_dir.mkdir(parents=True)
    for entry in model['files']:
        path = source / entry['path']
        with path.open('rb') as stream:
            assert hashlib.file_digest(stream, 'sha256').hexdigest() == entry['digest']
        assert path.stat().st_size == entry['bytes']
        shutil.copyfile(path, model_dir / entry['path'])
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
    (work / 'catalog.json').write_text(json.dumps({'models':[model], 'runtimes':[runtime]}))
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
    verification.update(model_revision=digest, pci=pci,
                        runtime_image=runtime['image'], compiled_console_scope='production executable from OCI archive',
                        service_manager='fixture child processes on an isolated Podman network',
                        model_source='verified offline fixture', runtime_options='enforce eager',
                        selinux_container_label='disabled for diagnostic')
    filename = 'vllm-chain.json'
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
    def failure(target, expected):
        submitted = http(client, ORIGIN, '/api/v1/jobs', {'action': 'activate', 'profile': target},
                         key=secrets.token_hex(16), expected=202)['job_id']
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
            match = re.search(rb'^vllm:num_requests_running(?:\{[^}]*\})?\s+([0-9]+(?:\.[0-9]+)?)',
                              response.read(1024 * 1024), re.M)
        return float(match[1]) if match else 0
    def quiesce():
        process_env = {**os.environ, 'HOME': str(transport.SERVING_HOME)}
        subprocess.run([sys.executable, __file__, '--stop-gateway'], check=True,
                       user=transport.ACCOUNT, env=process_env)
        with socket.socket() as probe:
            assert probe.connect_ex(('127.0.0.1', 8081)) != 0
    imported, _ = job('import', model=profile['model'])
    assert http(client, ORIGIN, '/api/v1/preview', profile)['imported']
    staged, _ = job('stage', profile=profile['id'])
    activated, _ = job('activate', profile=profile['id'])
    assert state()['deployment']['active'] == profile['id']
    initial_reply = completion(profile['alias'])
    second = session(tls=context)
    assert http(second, ORIGIN, '/api/v1/login', {'token': (work / 'operator').read_text().strip()})['role'] == 'operator'
    with concurrent.futures.ThreadPoolExecutor() as workers:
        inference = workers.submit(completion, profile['alias'], 300)
        concurrent_requests = 0
        while not inference.done() and not concurrent_requests:
            concurrent_requests = active_requests()
            time.sleep(.01)
        assert concurrent_requests > 0, 'vLLM did not confirm in-flight inference'
        keep = workers.submit(job, 'activate', opener=second, profile=profile['id'])
        gate_events = failure(profiles[1]['id'], 'host_drain_failed_or_external_change')
        guarded_reply = inference.result()
        kept, _ = keep.result()
    assert state()['deployment']['active'] == profile['id']
    quiesce()
    rollback_events = failure(profiles[2]['id'], 'host_load_failed')
    assert 'previous_profile_restored' in rollback_events
    assert state()['deployment']['active'] == profile['id']
    restored_reply = completion(profile['alias'])
    quiesce()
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
    return {'jobs': {'import': imported, 'stage': staged, 'activate': activated, 'benchmark': benchmark_id,
                     'keep_current': kept, 'switch': switched}, 'runtime_active_requests_before_switch': concurrent_requests,
            'completion_output_tokens': {'initial': initial_reply, 'guarded': guarded_reply,
                                         'restored': restored_reply, 'while_console_stopped': offline_reply},
            'gateway_admission_failure': gate_events, 'rollback': rollback_events, 'benchmark': benchmark}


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
    print('PASS: vLLM import, activation, guarded switch, rollback, console restart and benchmark')
