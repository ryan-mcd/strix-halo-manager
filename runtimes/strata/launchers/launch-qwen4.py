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
    parser.add_argument('--prefill', default='256')
    parser.add_argument('--expert-cache', type=int, choices=range(128, 8193), default=1024, metavar='128..8192')
    parser.add_argument('--vram-reserve-mib', type=int, choices=range(65537), default=12288, metavar='0..65536')
    parser.add_argument('--kv', choices=('fp16', 'int8'), default='int8')
    parser.add_argument('--ple-io', choices=('direct', 'mmap', 'ram'), default='direct')
    parser.add_argument('--ram-keep-gib', type=int, choices=range(4, 65), default=16, metavar='4..64')
    parser.add_argument('--mtp-draft-tokens', type=int, choices=range(1, 9), default=3)
    profile = parser.parse_args()
    if not re.fullmatch(r'[a-z0-9][a-z0-9_-]{0,63}', profile.alias):
        parser.error('invalid model alias')
    if profile.prefill != 'auto' and (
        not re.fullmatch(r'[0-9]{1,5}', profile.prefill) or not 1 <= int(profile.prefill) <= 32768
    ):
        parser.error('prefill must be auto or an integer from 1 to 32768')

    with profile.credential_file.open() as source:
        raw = source.read(258)
    token = raw.strip()
    if len(raw) > 257 or not re.fullmatch(r'[A-Za-z0-9_-]{32,256}', token):
        parser.error('invalid serving credential')
    os.environ['STRATA_API_KEY'] = token

    engine = '/opt/strata/qwen4'
    args = [
        '--pack', '/models/pack', '--native', '/models/dense.gguf',
        '--native-dense-gguf', '/models/dense.gguf', '--ple-gguf', '/models/ple.gguf',
        '--expert-profile', '/models/expert-profile.bin', '--expert-cache', str(profile.expert_cache),
        '--prefill', profile.prefill, '--vram-reserve-mib', str(profile.vram_reserve_mib), '--kv', profile.kv,
        '--max-context', str(profile.context), '--spec', '2', '--mmap-experts', '--ple-io', profile.ple_io,
        '--ram-keep-gib', str(profile.ram_keep_gib),
    ]
    config = {
        'exe': f'{engine}/strata', 'args': args, 'cwd': '/tmp', 'lib_dirs': [engine],
        'tokenizer': '/models/pack/tokenizer', 'model_name': profile.alias,
        'arch': 'qwen4exp_q4_lite', 'backend': 'hip', 'drafting': 'off',
        'thinking': 'off', 'effort': 'off', 'log': '/tmp/qwen4-engine.log',
        'api_monitor': False, 'max_queue': 16, 'queue_timeout': 30,
    }
    if profile.drafting == 'mtp':
        config.update(qwen4_mtp='/models/draft', qwen4_mtp_mode='on', qwen4_mtp_spec=profile.mtp_draft_tokens)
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
