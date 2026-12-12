#!/usr/bin/env python3
"""Prepare a reviewed Unsloth Flash Next UD-IQ2_XS bundle with the unified Strata image."""

import argparse
import hashlib
import json
from pathlib import Path
import re
import subprocess
import tempfile


ROOT = Path(__file__).resolve().parent.parent
MODEL_ID = 'qwen38-flash-next-ud-iq2-xs'
REPOSITORY = 'unsloth/Qwen3.8-Flash-Next-GGUF'
COMMIT = 'd96201194f103c906994f283f504209dc8d2a10c'
WEIGHTS = (
    (10946618, '91e8dc8f1428ce25d48fd1f711e4bf1f42215c5bac0f32eeb5608e6ec7ae91e9'),
    (47021008288, '11a67c82f54a9edf683d6b708062de78d803921a18a6cb2bf1dd55949b4ef9bd'),
    (28800138432, '05716382c280d999b81afff92b2d527fadbfd926ac225ffdc273f2d1d13331c6'),
)
PACK_ROLES = {
    'pack/dense.bin': 'weights',
    'pack/index.txt': 'config',
    'pack/native_experts.txt': 'config',
    'pack/tokenizer/vocab.json': 'tokenizer',
    'pack/tokenizer/merges.txt': 'tokenizer',
    'pack/tokenizer/token_type.json': 'tokenizer',
    'pack/tokenizer/tokenizer.json': 'tokenizer',
    'pack/tokenizer/chat_template.jinja': 'tokenizer',
}


def describe(root, path, role):
    file = root / path
    if file.is_symlink() or not file.is_file():
        raise ValueError(f'Missing regular file {file}')
    with file.open('rb') as stream:
        digest = hashlib.file_digest(stream, 'sha256').hexdigest()
    return {'path': path, 'bytes': file.stat().st_size, 'digest': digest, 'role': role}


def verify_and_copy_shards(source, staging):
    files = []
    for index, pin in enumerate(WEIGHTS, 1):
        name = f'Qwen3.8-Flash-Next-UD-IQ2_XS-{index:05d}-of-00003.gguf'
        original = source / name
        if original.is_symlink() or not original.is_file() or original.stat().st_size != pin[0]:
            raise ValueError(f'Wrong or missing shard {original}')
        subprocess.run(['cp', '--reflink=auto', '--', original, staging / name], check=True)
        file = describe(staging, name, 'weights')
        if (file['bytes'], file['digest']) != pin:
            raise ValueError(f'Shard differs from the pinned Unsloth release: {original}')
        files.append(file)
    return files


def prepare(source, provider, output):
    if not re.fullmatch(r'[^\s@]+@sha256:[a-f0-9]{64}', provider):
        raise ValueError('Use a digest-pinned unified Strata provider reference')
    if output.exists() or output.is_symlink():
        raise FileExistsError(f'Choose a new bundle directory: {output}')
    with tempfile.TemporaryDirectory(dir=output.parent, prefix='.strix-flash-next-') as temp:
        candidate = Path(temp) / 'bundle'
        parent = candidate / 'offline' / MODEL_ID
        staging = parent / 'working'
        staging.mkdir(parents=True)
        weights = verify_and_copy_shards(source, staging)
        subprocess.run([
            'podman', 'run', '--rm', '--pull=never', '--network', 'none',
            '--userns', 'keep-id', '--security-opt', 'label=disable',
            '--cap-drop', 'ALL', '--security-opt', 'no-new-privileges',
            '--read-only', '--tmpfs', '/tmp:rw', '-e', 'HOME=/tmp',
            '-v', f'{staging}:/inputs:rw', provider,
            '/opt/strata/control/tools/iq_pack.py', '--gguf', '/inputs/' + weights[0]['path'],
            '--out', '/inputs/pack', '--compat-bf16',
        ], check=True)
        roles = PACK_ROLES.copy()
        if (staging / 'pack/hadamard.txt').is_file():
            roles['pack/hadamard.txt'] = 'config'
        pack = [describe(staging, path, role) for path, role in roles.items()]
        sources = {'repo': REPOSITORY, 'commit': COMMIT, 'quantization': 'UD-IQ2_XS', 'files': weights}
        for file in staging.rglob('*'):
            if file.is_symlink():
                raise ValueError(f'Unexpected symlink {file}')
            if file.is_file() and file.relative_to(staging).as_posix() not in roles and file.parent != staging:
                file.unlink()
        files = sorted([*weights, *pack], key=lambda item: item['path'])
        revision = hashlib.sha256(json.dumps(files, sort_keys=True, separators=(',', ':')).encode()).hexdigest()
        model = {
            'schema': 1, 'reference': {'id': MODEL_ID, 'revision': revision},
            'name': 'Qwen3.8 Flash Next UD-IQ2_XS', 'architecture': 'Qwen3.8 Flash Next',
            'format': 'strata_flash_next_pack_v1', 'quantization': 'UD-IQ2_XS',
            'tokenizer': 'qwen38-flash-next', 'source': {'kind': 'offline'}, 'files': files,
        }
        runtime = json.loads((ROOT / 'fixtures/strata-flash-next.runtime.json').read_text())
        runtime['image'] = provider
        runtime['reference']['revision'] = provider.rsplit(':', 1)[1]
        profile = {
            'schema': 1, 'id': MODEL_ID, 'alias': MODEL_ID, 'model': model['reference'], 'runtime': runtime['reference'],
            'settings': {key: value['default'] for key, value in runtime['parameters'].items()},
        }
        for entry in (staging, *staging.rglob('*')):
            entry.chmod(0o755 if entry.is_dir() else 0o644)
        staging.rename(parent / revision)
        plan = {'model': model, 'runtime': runtime, 'profile': profile}
        for name, document in {
            'approval.json': {'plans': [plan]}, 'catalog.json': {'models': [model], 'runtimes': [runtime]},
            'profile.json': profile, 'source.json': sources,
        }.items():
            (candidate / name).write_text(json.dumps(document, indent=2) + '\n')
        if output.exists() or output.is_symlink():
            raise FileExistsError(f'Output directory appeared during preparation: {output}')
        candidate.rename(output)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--gguf-dir', required=True, type=Path)
    parser.add_argument('--provider', required=True)
    parser.add_argument('--output', required=True, type=Path)
    args = parser.parse_args()
    try:
        prepare(args.gguf_dir.resolve(), args.provider, args.output.absolute())
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        parser.exit(1, f'Flash Next preparation failed: {error}\n')
    print(f'Prepared Flash Next bundle in {args.output}')


if __name__ == '__main__':
    main()
