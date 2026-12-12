"""Serve the approved Inkling GGUF using the packaged Strata HIP engine."""

import argparse
import json
import os
import re
import sys
import tempfile
from pathlib import Path

DEFAULT_WEIGHTS = 'Inkling-2-Mini-UD-Q8_K_XL.gguf'


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--credential-file', type=Path, default=Path('/run/secrets/ai-box-api-key'),
                        choices=(Path('/run/secrets/ai-box-api-key'), Path('/run/strix-api-key')))
    parser.add_argument('alias')
    parser.add_argument('context', type=int, choices=range(512, 32_769), metavar='512..32768')
    parser.add_argument('--weights')
    parser.add_argument('--parallel', type=int, choices=range(1, 17), default=1)
    parser.add_argument('--kv', choices=('auto', 'fp16', 'fp8'))
    parser.add_argument('--kv-offload', choices=('auto', 'off', 'on'))
    profile = parser.parse_args()
    if not re.fullmatch(r'[a-z0-9][a-z0-9_-]{0,63}', profile.alias):
        parser.error('invalid model alias')
    if profile.weights is not None and not re.fullmatch(r'[A-Za-z0-9][A-Za-z0-9._-]*\.gguf', profile.weights):
        parser.error('expected an approved GGUF basename')

    with profile.credential_file.open() as source:
        raw = source.read(258)
    token = raw.strip()
    if len(raw) > 257 or not re.fullmatch(r'[A-Za-z0-9_-]{32,256}', token):
        parser.error('invalid serving credential')
    os.environ['STRATA_API_KEY'] = token

    engine = '/opt/strata/inkling'
    weights = Path('/models') / (profile.weights or DEFAULT_WEIGHTS)
    tokenizer = '/opt/strata/tokenizer'
    if profile.weights is not None:
        sys.path.insert(0, '/opt/strata/control/tools')
        from gguf_reader import GGUFFile
        from strata_tokenizer import extract

        metadata = GGUFFile(weights).metadata
        if metadata.get('general.architecture') != 'inkling2_loop' or not metadata.get('tokenizer.chat_template'):
            parser.error('expected an Inkling 2 GGUF with an embedded chat template')
        tokenizer_root = tempfile.mkdtemp(prefix='strix-inkling-tokenizer-', dir='/tmp')
        extract(weights, tokenizer_root)
        tokenizer = f'{tokenizer_root}/tokenizer'
    args = ['--native', str(weights),
            '--max-context', str(profile.context), '--draft', 'off']
    if profile.kv is not None:
        args.extend(['--kv', profile.kv])
    if profile.kv_offload is not None:
        args.extend(['--kv-offload', profile.kv_offload])
    config = {
        'exe': f'{engine}/strata-inkling',
        'args': args,
        'cwd': '/tmp', 'lib_dirs': [engine], 'tokenizer': tokenizer,
        'model_name': profile.alias, 'arch': 'inkling2_loop', 'backend': 'hip',
        'drafting': 'off', 'vision_mode': 'off', 'log': '/tmp/inkling-engine.log',
        'api_monitor': False, 'max_queue': 16, 'queue_timeout': 30,
    }
    with tempfile.NamedTemporaryFile(mode='w', prefix='strix-inkling-', suffix='.json',
                                     dir='/tmp', delete=False) as output:
        json.dump(config, output)
    os.execv(sys.executable, [
        sys.executable, '/opt/strata/control/serve/server.py', '--engine', 'strata',
        '--config', output.name, '--offline', '--strict-model', '--host', '0.0.0.0',
        '--port', '8080', '--parallel', str(profile.parallel),
    ])


if __name__ == '__main__':
    main()
