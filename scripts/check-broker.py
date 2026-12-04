#!/usr/bin/env python3
"""A disposable Linux test of the actual unprivileged host broker's socket boundary."""
import json
import os
from pathlib import Path
import secrets
import subprocess
import sys
import tempfile
import time

CONSOLE_UID = 65532
assert sys.platform == 'linux' and os.getuid() == 0, 'run only in an isolated Linux test container'
binary = str(Path(sys.argv[1]).resolve())
request_program = """
import json, socket, struct, sys
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(2)
try:
    s.connect(sys.argv[1])
    request = sys.stdin.buffer.read()
    s.sendall(struct.pack('!I',len(request))+request)
    with s.makefile('rb') as stream:
        head = stream.read(4)
        if len(head) == 4:
            sys.stdout.buffer.write(stream.read(struct.unpack('!I',head)[0]))
except (PermissionError, ConnectionResetError, BrokenPipeError):
    pass
"""

with tempfile.TemporaryDirectory(prefix='strix-broker-test-') as directory:
    root = Path(directory)
    root.chmod(0o755)
    run = root / 'run'
    run.mkdir(mode=0o700)
    os.chown(run, CONSOLE_UID, CONSOLE_UID)
    socket = run / 'control.sock'
    config = root / 'config.json'
    config.write_text(json.dumps({'serving_account':'serving','console_uid':CONSOLE_UID,
                                  'render_device':'/dev/dri/renderD128','reserve_gib':4,
                                  'approved':[], 'power_device':None}))
    secret = root / 'token'
    token = secrets.token_hex(32)
    secret.write_text(token)
    secret.chmod(0o400)
    os.chown(secret, CONSOLE_UID, CONSOLE_UID)
    daemon = subprocess.Popen([binary, str(socket), str(config), str(secret), str(root / 'ssh-config')],
                              user=CONSOLE_UID, group=CONSOLE_UID, extra_groups=[])
    try:
        for _ in range(100):
            if socket.exists() and socket.stat().st_mode & 0o777 == 0o600:
                break
            assert daemon.poll() is None, 'broker unexpectedly quit'
            time.sleep(0.03)
        else:
            raise AssertionError('broker socket readiness timed out')

        model = {'schema':1,'reference':{'id':'unapproved','revision':'a'*64},
                 'name':'Sample','architecture':'fixture','quantization':'none','tokenizer':'fixture',
                 'format':'gguf','source':{'kind':'offline'},
                 'files':[{'path':'weights.gguf','digest':'b'*64,'bytes':16,'role':'weights'}]}

        def invoke(uid, provided):
            return subprocess.run([sys.executable,'-c',request_program,str(socket)],
                                  input=json.dumps({'protocol':1,'token':provided,
                                                    'command':{'verb':'import','model':model}}),
                                  text=True,capture_output=True,check=True,
                                  user=uid,group=uid,extra_groups=[]).stdout

        assert not invoke(0, token), 'correct token bypassed peer UID validation'
        assert not invoke(CONSOLE_UID, secrets.token_hex(32)), 'incorrect token was accepted'
        assert json.loads(invoke(CONSOLE_UID, token))['error'] == 'host_manifest_unapproved'
    finally:
        daemon.terminate()
        daemon.wait(timeout=5)
print('PASS: actual broker rejects wrong peer UID, wrong token and unapproved model')
