"""Serve an approved Flash Next native GGUF pack with the packaged HIP engine."""

import argparse
import json
import os
import re
import sys
import tempfile
from pathlib import Path

DEFAULT_WEIGHTS = 'Qwen3.8-Flash-Next-UD-IQ2_XS-00001-of-00003.gguf'


def native_paths(filename):
    sys.path.insert(0, '/opt/strata/control/tools')
    from gguf_reader import GGUFFile

    weights = Path('/models') / filename
    split = re.fullmatch(r'(.+)-00001-of-([0-9]{5})\.gguf', filename)
    paths = [weights]
    if split:
        prefix, total = split.groups()
        if not 2 <= int(total) <= 128:
            raise ValueError('unsupported Flash Next shard count')
        paths = [weights.with_name(f'{prefix}-{index:05d}-of-{total}.gguf')
                 for index in range(1, int(total) + 1)]
    elif '-of-' in filename:
        raise ValueError('expected the first Flash Next GGUF shard')

    headers = [GGUFFile(path) for path in paths]
    if headers[0].metadata.get('general.architecture') != 'qwen4exp':
        raise ValueError('expected a Flash Next qwen4exp GGUF')
    ple = [path for path, header in zip(paths, headers)
           if any(tensor.name == 'per_layer_token_embd.weight' for tensor in header.tensors)]
    if len(ple) != 1:
        raise ValueError('expected exactly one Flash Next PLE table')
    return str(weights), str(ple[0])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--credential-file', type=Path, default=Path('/run/secrets/ai-box-api-key'),
                        choices=(Path('/run/secrets/ai-box-api-key'), Path('/run/strix-api-key')))
    parser.add_argument('alias')
    parser.add_argument('context', type=int, choices=range(512, 131_073), metavar='512..131072')
    parser.add_argument('parallel', type=int, choices=range(1, 9))
    parser.add_argument('drafting', choices=('off', 'mtp'))
    parser.add_argument('--weights', default=DEFAULT_WEIGHTS)
    parser.add_argument('--prefill', default='auto')
    parser.add_argument('--expert-cache', default='auto')
    parser.add_argument('--kv', choices=('fp16', 'int8', 'q4_0', 'k8v4'))
    parser.add_argument('--vram-reserve-mib', type=int, choices=range(65_537), metavar='0..65536')
    parser.add_argument('--ple-io', choices=('direct', 'mmap', 'ram'), default='direct')
    parser.add_argument('--spec', type=int, choices=range(2, 9), default=4)
    profile = parser.parse_args()
    if not re.fullmatch(r'[a-z0-9][a-z0-9_-]{0,63}', profile.alias):
        parser.error('invalid model alias')
    if not re.fullmatch(r'[A-Za-z0-9][A-Za-z0-9._-]*\.gguf', profile.weights):
        parser.error('expected an approved GGUF basename')
    for name, value, limit in (
        ('prefill', profile.prefill, 32768), ('expert cache', profile.expert_cache, 24576),
    ):
        if value != 'auto' and (not re.fullmatch(r'[0-9]{1,5}', value) or not 1 <= int(value) <= limit):
            parser.error(f'{name} must be auto or an integer from 1 to {limit}')

    with profile.credential_file.open() as source:
        raw = source.read(258)
    token = raw.strip()
    if len(raw) > 257 or not re.fullmatch(r'[A-Za-z0-9_-]{32,256}', token):
        parser.error('invalid serving credential')
    os.environ['STRATA_API_KEY'] = token

    engine = '/opt/strata/flash-next'
    try:
        weights, ple = native_paths(profile.weights)
    except (OSError, ValueError) as error:
        parser.error(str(error))
    args = [
        '--pack', '/models/pack', '--native', weights,
        '--ple-gguf', ple,
        '--expert-profile', '/opt/strata/control/data/expert-profile.bin',
        '--max-context', str(profile.context), '--prefill', profile.prefill,
        '--expert-cache', profile.expert_cache, '--ple-io', profile.ple_io,
        # Native IQ packs require a verify window even in prompt-lookup mode.
        '--spec', str(profile.spec),
    ]
    if profile.kv:
        args.extend(['--kv', profile.kv])
    if profile.vram_reserve_mib is not None:
        args.extend(['--vram-reserve-mib', str(profile.vram_reserve_mib)])
    if profile.drafting == 'mtp':
        args.extend(['--mtp', '/models/draft'])

    config = {
        'exe': f'{engine}/strata', 'args': args, 'cwd': '/tmp', 'lib_dirs': [engine],
        'tokenizer': '/models/pack/tokenizer', 'model_name': profile.alias, 'family': 'unsloth',
        'backend': 'hip', 'drafting': profile.drafting, 'vision_mode': 'off',
        'log': '/tmp/flash-next-engine.log', 'api_monitor': False, 'max_queue': 16, 'queue_timeout': 30,
    }
    with tempfile.NamedTemporaryFile(mode='w', prefix='strix-flash-next-', suffix='.json',
                                     dir='/tmp', delete=False) as output:
        json.dump(config, output)
    os.execv(sys.executable, [
        sys.executable, '/opt/strata/control/serve/server.py', '--engine', 'strata',
        '--config', output.name, '--offline', '--strict-model', '--host', '0.0.0.0',
        '--port', '8080', '--parallel', str(profile.parallel),
    ])


if __name__ == '__main__':
    main()
