"""Run the packaged Qwen4 engine with an approved offline model and profile."""

import argparse
import json
import os
import re
import sys
import tempfile
from pathlib import Path


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--credential-file', type=Path, default=Path('/run/secrets/ai-box-api-key'),
                        choices=(Path('/run/secrets/ai-box-api-key'), Path('/run/strix-api-key')))
    parser.add_argument('alias')
    parser.add_argument('context', type=int, choices=range(512, 131_073), metavar='512..131072')
    parser.add_argument('parallel', type=int, choices=range(1, 9))
    parser.add_argument('drafting', choices=('mtp', 'off'))
    profile = parser.parse_args()
    if not re.fullmatch(r'[a-z0-9][a-z0-9_-]{0,63}', profile.alias):
        parser.error('invalid model alias')

    with profile.credential_file.open() as source:
        raw = source.read(258)
    token = raw.strip()
    if len(raw) > 257 or not re.fullmatch(r'[A-Za-z0-9_-]{32,256}', token):
        parser.error('invalid serving credential')
    os.environ['STRATA_API_KEY'] = token

    engine = '/opt/strata/hip'
    args = [
        '--pack', '/models/pack', '--native', '/models/dense.gguf',
        '--native-dense-gguf', '/models/dense.gguf', '--ple-gguf', '/models/ple.gguf',
        '--expert-profile', '/models/expert-profile.bin', '--expert-cache', '1024',
        '--prefill', '256', '--vram-reserve-mib', '12288', '--kv', 'int8',
        '--max-context', str(profile.context), '--spec', '2', '--mmap-experts', '--ple-io', 'direct',
        '--ram-keep-gib', '16',
    ]
    config = {
        'exe': f'{engine}/strata', 'args': args, 'cwd': '/tmp', 'lib_dirs': [engine],
        'tokenizer': '/models/pack/tokenizer', 'model_name': profile.alias,
        'arch': 'qwen4exp_q4_lite', 'backend': 'hip', 'drafting': 'off',
        'thinking': 'off', 'effort': 'off', 'log': '/tmp/qwen4-engine.log',
        'api_monitor': False, 'max_queue': 16, 'queue_timeout': 30,
    }
    if profile.drafting == 'mtp':
        config.update(qwen4_mtp='/models/draft', qwen4_mtp_mode='on', qwen4_mtp_spec=3)
    else:
        config['qwen4_mtp_mode'] = 'off'
    with tempfile.NamedTemporaryFile(mode='w', prefix='strix-qwen4-', suffix='.json',
                                     dir='/tmp', delete=False) as output:
        json.dump(config, output)
    command = [
        sys.executable, '/opt/strata/control/serve/server.py', '--engine', 'strata',
        '--config', output.name, '--offline', '--strict-model', '--host', '0.0.0.0',
        '--port', '8080', '--parallel', str(profile.parallel),
    ]
    os.execv(sys.executable, command)


if __name__ == '__main__':
    main()
