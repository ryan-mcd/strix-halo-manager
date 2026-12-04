#!/usr/bin/env python3
"""Run the actual broker and loopback sshd in a disposable, network-isolated Fedora container."""
import importlib.util
import json
import os
from pathlib import Path
import secrets
import shutil
import socket
import subprocess
import sys
import tempfile
import time
from unittest.mock import patch

FIXTURE = Path(__file__).resolve().parent
ACCOUNT = 'strix-fixture-serving'
SERVING_HOME = Path('/var/home') / ACCOUNT
CONSOLE_UID = 65532


def serve():
    source = FIXTURE / 'host/system_files/usr/share/ai-box/service.py'
    spec = importlib.util.spec_from_file_location('serving_rpc_fixture', source)
    service = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(service)
    service.__file__ = __file__

    def transfer(_):
        (SERVING_HOME / 'started').touch()
        while not (SERVING_HOME / 'finish').exists():
            with (SERVING_HOME / 'ticks').open('ab') as out:
                out.write(b'.')
            time.sleep(.03)
        (SERVING_HOME / 'finished').touch()
        return {'verified': True}

    with patch.object(service, 'console_import', side_effect=transfer):
        return service.main(worker=sys.argv[1:] == ['--import-worker'])


def client():
    path, option = sys.argv[2:]
    request = sys.stdin.buffer.readline()
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as channel:
        channel.settimeout(15)
        channel.connect(path)
        channel.sendall(len(request).to_bytes(4, 'big') + request)
        if sys.stdin.buffer.read(1) and option == 'cancel':
            channel.sendall(b'\x01')
            with channel.makefile('rb') as response:
                size = int.from_bytes(response.read(4), 'big')
                sys.stdout.buffer.write(response.read(size))


def wait_for(check, description):
    for _ in range(200):
        if check():
            return
        time.sleep(.025)
    raise AssertionError(description)


def as_console(command, **kwargs):
    return subprocess.Popen(command, user=CONSOLE_UID, group=CONSOLE_UID, extra_groups=[], **kwargs)


def start_ssh(work, handler=__file__):
    Path('/run/sshd').mkdir(parents=True, exist_ok=True)
    Path('/var/spool/mail').mkdir(parents=True, exist_ok=True)
    subprocess.run(['useradd', '-m', '-d', str(SERVING_HOME), ACCOUNT], check=True)
    subprocess.run(['useradd', '-M', '-u', str(CONSOLE_UID), 'strix-fixture-console'], check=True)
    subprocess.run(['passwd', '-d', ACCOUNT], stdout=subprocess.DEVNULL, check=True)
    (SERVING_HOME / '.config/ai-box').mkdir(parents=True)
    shutil.chown(SERVING_HOME / '.config', user=ACCOUNT, group=ACCOUNT)
    shutil.chown(SERVING_HOME / '.config/ai-box', user=ACCOUNT, group=ACCOUNT)
    identity, host = work / 'console-key', work / 'host-key'
    for key in (identity, host):
        subprocess.run(['ssh-keygen', '-q', '-N', '', '-t', 'ed25519', '-f', str(key)], check=True)
    os.chown(identity, CONSOLE_UID, CONSOLE_UID)
    ssh_directory = SERVING_HOME / '.ssh'
    ssh_directory.mkdir(mode=0o700)
    shutil.chown(ssh_directory, user=ACCOUNT, group=ACCOUNT)
    authorized = ssh_directory / 'authorized_keys'
    authorized.write_text('restrict ' + identity.with_suffix('.pub').read_text())
    authorized.chmod(0o600)
    shutil.chown(authorized, user=ACCOUNT, group=ACCOUNT)
    known = work / 'known_hosts'
    known.write_text('localhost,127.0.0.1 ' + host.with_suffix('.pub').read_text())
    ssh_client = work / 'ssh_client'
    ssh_client.write_text(f'Host *\n  IdentitiesOnly yes\n  IdentityFile {identity}\n  UserKnownHostsFile {known}\n')
    ssh_server = work / 'sshd_config'
    ssh_server.write_text(f'''ListenAddress 127.0.0.1
Port 22
HostKey {host}
AuthorizedKeysFile {authorized}
AllowUsers {ACCOUNT}
PasswordAuthentication no
KbdInteractiveAuthentication no
PermitRootLogin no
ForceCommand {sys.executable} {handler} --serve
''')
    # Use the same forced command in the supervising session and a worker invocation.
    sshd = subprocess.Popen(['/usr/sbin/sshd', '-D', '-e', '-f', str(ssh_server)], stderr=subprocess.DEVNULL)
    return sshd, ssh_client


def exercise(work):
    sshd, ssh_client = start_ssh(work)
    try:
        approved = json.loads((FIXTURE / 'host.example.json').read_text())
        entry = next(item for item in approved['approved'] if item['runtime']['adapter'] == 'vllm_rocm_v1')
        config = work / 'config'
        config.write_text(json.dumps(dict(approved, serving_account=ACCOUNT, console_uid=CONSOLE_UID, approved=[entry])))
        token = secrets.token_hex(32)
        secret_path = work / 'token'
        secret_path.write_text(token)
        secret_path.chmod(0o400)
        os.chown(secret_path, CONSOLE_UID, CONSOLE_UID)
        run = work / 'run'
        run.mkdir(mode=0o700)
        os.chown(run, CONSOLE_UID, CONSOLE_UID)
        channel = run / 'control.sock'
        daemon = as_console([str(FIXTURE / 'strix-host'), str(channel), str(config), str(secret_path), str(ssh_client)])
        try:
            wait_for(lambda: channel.exists() and channel.stat().st_mode & 0o777 == 0o600, 'broker socket did not start')
            request = {'protocol':1, 'token':token, 'command':{'verb':'import', 'model':entry['model'], 'cancellable':True}}
            for option in ('cancel', 'disconnect'):
                started = SERVING_HOME / 'started'
                ticker = SERVING_HOME / 'ticks'
                finished = SERVING_HOME / 'finished'
                user = as_console([sys.executable, __file__, '--client', str(channel), option],
                                  stdin=subprocess.PIPE, stdout=subprocess.PIPE)
                try:
                    user.stdin.write(json.dumps(request).encode() + b'\n')
                    user.stdin.flush()
                    wait_for(lambda: started.exists() and ticker.exists(), 'forced SSH worker did not start')
                    size = ticker.stat().st_size
                    result, _ = user.communicate(b'1', timeout=15)
                    assert user.returncode == 0
                    if option == 'cancel':
                        assert json.loads(result)['error'] == 'host_import_cancelled'
                        stopped = ticker.stat().st_size
                        time.sleep(.15)
                        assert ticker.stat().st_size == stopped and not finished.exists()
                        started.unlink()
                        ticker.unlink()
                    else:
                        wait_for(lambda: ticker.stat().st_size > size, 'console disconnect unexpectedly cancelled the import')
                        (SERVING_HOME / 'finish').touch()
                        wait_for(finished.exists, 'disconnected import did not finish')
                finally:
                    if user.poll() is None:
                        user.kill()
                        user.wait(timeout=5)
        finally:
            daemon.terminate()
            daemon.wait(timeout=5)
    finally:
        sshd.terminate()
        sshd.wait(timeout=5)


if __name__ == '__main__':
    if sys.argv[1:] in (['--serve'], ['--import-worker']):
        sys.exit(serve())
    if sys.argv[1:2] == ['--client']:
        sys.exit(client())
    assert sys.platform == 'linux' and os.getuid() == 0, 'run only in the disposable Fedora container'
    with tempfile.TemporaryDirectory(prefix='strix-transport-fixture-') as directory:
        work = Path(directory)
        work.chmod(0o755)
        exercise(work)
    print('PASS: the actual authenticated broker cancelled a serving import over SSH and kept a disconnected import running')
