#!/usr/bin/env python3
"""Exercise the serving supervisor over pipes with an isolated worker and process group."""
import importlib.util
import json
import os
from pathlib import Path
import select
import subprocess
import sys
import tempfile
import time
from unittest.mock import patch


def serve(source, root):
    spec = importlib.util.spec_from_file_location('serving_rpc_fixture', source)
    service = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(service)
    service.__file__ = __file__

    def import_fixture(args):
        if args['slow']:
            marker = root / 'worker-running'
            ticker = root / 'worker-ticks'
            program = ("import pathlib, sys, time\n"
                       "path = pathlib.Path(sys.argv[1])\n"
                       "while True:\n"
                       "    with path.open('ab') as out: out.write(b'.')\n"
                       "    time.sleep(.02)\n")
            with subprocess.Popen([sys.executable, '-c', program, str(ticker)]) as child:
                marker.touch()
                child.wait()
        return {'verified': True}

    with patch.object(service.Path, 'home', return_value=root), \
         patch.object(service, 'console_import', side_effect=import_fixture):
        return service.main(worker=sys.argv[1:] == ['--import-worker'])


def supervised(environment, slow):
    process = subprocess.Popen([sys.executable, __file__], env=environment,
                               stdin=subprocess.PIPE, stdout=subprocess.PIPE)
    process.stdin.write(b'STRIX-IMPORT/1\n' + request(slow) + b'\n')
    process.stdin.flush()
    ready, _, _ = select.select([process.stdout], [], [], 5)
    assert ready and process.stdout.read(1) == b'\x01', 'missing supervisor acknowledgement'
    return process


def request(slow):
    return json.dumps({'operation': 'console_import', 'args': {'slow': slow}}).encode()


def result(process):
    # A successful worker can reply while its control channel stays open.
    ready, _, _ = select.select([process.stdout], [], [], 5)
    assert ready, 'the worker did not finish'
    return json.loads(process.stdout.readline())


if 'STRIX_TEST_SERVING_RPC' in os.environ:
    sys.exit(serve(Path(os.environ['STRIX_TEST_SERVING_RPC']),
                   Path(os.environ['STRIX_TEST_SERVING_HOME'])))

source = Path(sys.argv[1]).resolve() / 'system_files/usr/share/ai-box/service.py'
with tempfile.TemporaryDirectory(prefix='strix-cancel-fixture-') as directory:
    root = Path(directory)
    environment = dict(os.environ, STRIX_TEST_SERVING_RPC=str(source), STRIX_TEST_SERVING_HOME=directory)
    marker, ticker = root / 'worker-running', root / 'worker-ticks'
    for control in (b'\x01', None):
        with supervised(environment, True) as process:
            try:
                for _ in range(200):
                    if marker.is_file() and ticker.is_file():
                        break
                    time.sleep(.025)
                assert marker.is_file() and ticker.is_file()
                if control is None:
                    process.stdin.close()
                else:
                    process.stdin.write(control)
                    process.stdin.flush()
                assert result(process) == {'ok': True, 'result': {'cancelled': True}}
                assert process.wait(timeout=5) == 0
                stopped_at = ticker.stat().st_size
                time.sleep(.1)
                assert ticker.stat().st_size == stopped_at, 'a transfer child kept running'
            finally:
                if process.poll() is None:
                    process.kill()
                marker.unlink(missing_ok=True)
                ticker.unlink(missing_ok=True)
    with supervised(environment, False) as process:
        try:
            assert result(process) == {'ok': True, 'result': {'verified': True}}
            assert process.wait(timeout=5) == 0
        finally:
            if process.poll() is None:
                process.kill()
    legacy = subprocess.run([sys.executable, __file__], env=environment,
                            input=request(False), capture_output=True, timeout=5, check=True)
    assert json.loads(legacy.stdout) == {'ok': True, 'result': {'verified': True}}
print('PASS: explicit cancellation and broker disconnect stop the transfer process group, release its lock, and preserve the legacy import path')
