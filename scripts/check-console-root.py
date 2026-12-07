#!/usr/bin/env python3
"""Exercise the root opt-in only inside a disposable, network-isolated container."""
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import time
import urllib.request


def main():
    if os.geteuid() != 0:
        raise SystemExit('run this fixture as root inside an isolated test container')
    binary = str(Path(sys.argv[1]).resolve())
    with tempfile.TemporaryDirectory(prefix='strix-root-') as directory:
        state = Path(directory)
        operator, viewer = state / 'operator', state / 'viewer'
        operator.write_text('1' * 64)
        viewer.write_text('2' * 64)
        with socket.socket() as probe:
            probe.bind(('127.0.0.1', 0))
            port = probe.getsockname()[1]
        env = dict(os.environ, STRIX_STATE=str(state), STRIX_OPERATOR_FILE=str(operator),
                   STRIX_VIEWER_FILE=str(viewer), STRIX_LISTEN=f'127.0.0.1:{port}')
        env.pop('STRIX_ALLOW_ROOT', None)
        denied = subprocess.run([binary, '--demo'], env=env, capture_output=True, text=True, timeout=10)
        assert denied.returncode != 0 and 'STRIX_ALLOW_ROOT=1' in denied.stderr
        env['STRIX_ALLOW_ROOT'] = '1'
        with subprocess.Popen([binary, '--demo'], env=env, stdout=subprocess.DEVNULL,
                              stderr=subprocess.PIPE, text=True) as server:
            try:
                opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
                for _ in range(100):
                    if server.poll() is not None:
                        raise RuntimeError(f'root fixture exited: {server.stderr.read()}')
                    try:
                        with opener.open(f'http://127.0.0.1:{port}/healthz', timeout=1) as reply:
                            assert reply.status == 204
                            break
                    except OSError:
                        time.sleep(0.05)
                else:
                    raise RuntimeError('root fixture did not become ready')
            finally:
                server.terminate()
                server.wait(timeout=10)
            assert 'console is running as root' in server.stderr.read()
    print('PASS: root startup requires explicit opt-in and serves the isolated demo')


if __name__ == '__main__':
    main()
