#!/usr/bin/env python3
"""Exercise the fixed Strata launcher with a synthetic server and credential."""
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile

source = Path(__file__).resolve().parents[1] / 'src/podman.rs'
match = re.search(r'const STRATA_LAUNCHER: &str = r#"(.*?)"#;', source.read_text(), re.S)
assert match, 'fixed launcher not found'

with tempfile.TemporaryDirectory() as directory:
    root = Path(directory)
    key = root / 'key'
    server = root / 'server.py'
    output = root / 'result.json'
    key.write_text('x' * 32)
    server.write_text('''import json, os, pathlib, stat, sys
path = pathlib.Path(sys.argv[sys.argv.index('--config') + 1])
pathlib.Path(os.environ['STRIX_TEST_RESULT']).write_text(json.dumps({
    'config': json.loads(path.read_text()), 'mode': stat.S_IMODE(path.stat().st_mode),
    'key_matches': os.environ.get('STRATA_API_KEY') == 'x' * 32,
    'args': sys.argv[1:],
}))
path.unlink()
''')
    launcher = match.group(1).replace('/run/secrets/ai-box-api-key', str(key))
    launcher = launcher.replace('/opt/strata/terminal/serve/server.py', str(server))
    launcher = launcher.replace("dir='/tmp'", f'dir={str(root)!r}')
    env = dict(os.environ, STRIX_TEST_RESULT=str(output))
    configuration = {'model_name': 'fixture', 'args': ['--pack', '/models/pack']}
    result = subprocess.run(['python3', '-c', launcher, json.dumps(configuration)], env=env,
                            capture_output=True, text=True)
    assert result.returncode == 0, result.stderr
    observed = json.loads(output.read_text())
    assert observed['config'] == configuration and observed['mode'] == 0o600
    assert observed['key_matches'] and '--offline' in observed['args'] and '--strict-model' in observed['args']
    key.write_text('invalid')
    result = subprocess.run(['python3', '-c', launcher, json.dumps(configuration)], env=env,
                            capture_output=True, text=True)
    assert result.returncode != 0 and 'Invalid serving credential' in result.stderr
print('PASS: fixed Strata launcher writes a private configuration and enforces its credential')
