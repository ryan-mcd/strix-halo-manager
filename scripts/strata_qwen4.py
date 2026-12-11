#!/usr/bin/env python3
"""Prepare a verified Strata Qwen4 runtime bundle for Strix Manager."""

import argparse
import hashlib
import json
from pathlib import Path
import re
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
MODEL = 'qwen4-35b-a3b'
ALIAS = f'{MODEL}-ud-q8_k_xl'
PROVIDER = re.compile(r'([a-zA-Z0-9_-][a-zA-Z0-9_.-]*/)+[a-zA-Z0-9_-][a-zA-Z0-9_.-]*@sha256:[a-f0-9]{64}')


def approval(image):
    if not PROVIDER.fullmatch(image):
        raise ValueError('Use a repository-qualified provider image pinned as name@sha256:DIGEST')
    model = json.loads((ROOT / 'fixtures/strata-qwen4.model.json').read_text())
    runtime = json.loads((ROOT / 'fixtures/strata-qwen4.runtime.json').read_text())
    runtime['image'] = image
    runtime['reference']['revision'] = image.split('@sha256:')[1]
    reference = runtime['reference']
    settings = {key: value['default'] for key, value in runtime['parameters'].items()}
    return {'model': model, 'runtime': runtime, 'profile': {
        'schema': 1, 'id': ALIAS, 'model': model['reference'], 'runtime': reference,
        'alias': ALIAS, 'settings': settings,
    }}


def stage(model, data_dir, offline):
    """Publish the pinned model revision under the configured offline source."""
    data_dir = data_dir.resolve(strict=True)
    weights = data_dir / 'models' / MODEL
    pack = data_dir / 'packs' / ALIAS
    paths = {
        'dense.gguf': weights / 'trunk40-UD-Q8_K_XL.gguf',
        'ple.gguf': weights / 'Qwen4-35B-A3B-UD-Q6_K_XL-00002-of-00002.gguf',
        'expert-profile.bin': weights / 'expert-profile-40x256.bin',
    }
    files = []
    for item in model['files']:
        path = item['path']
        if path.startswith('pack/'):
            source = pack / path.removeprefix('pack/')
        elif path.startswith('draft/'):
            source = weights / 'mtp-rt' / path.removeprefix('draft/')
        else:
            source = paths[path]
        if source.resolve() != source or not source.is_file():
            raise ValueError(f'Missing regular file in the prepared pack: {source}')
        if source.stat().st_size != item['bytes']:
            raise ValueError(f'Wrong size for {path}: expected {item["bytes"]} bytes')
        files.append((item, source))

    ref = model['reference']
    parent = offline / ref['id']
    directory = parent / ref['revision']
    if directory.exists() or directory.is_symlink():
        raise FileExistsError(f'Model revision already staged: {directory}')
    parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=parent, prefix='.pending-') as temp:
        staged = Path(temp) / 'revision'
        for item, source in files:
            target = staged / item['path']
            target.parent.mkdir(parents=True, exist_ok=True)
            subprocess.run(['cp', '--reflink=auto', '--', source, target], check=True)
            with target.open('rb') as stream:
                digest = hashlib.file_digest(stream, 'sha256').hexdigest()
            if target.stat().st_size != item['bytes'] or digest != item['digest']:
                raise ValueError(f'Wrong size or SHA-256 for {item["path"]}')
            target.chmod(0o644)
        for folder in staged.rglob('*'):
            if folder.is_dir():
                folder.chmod(0o755)
        staged.chmod(0o755)
        staged.rename(directory)
    # The offline-source claim is mounted by an unprivileged import worker.
    parent.chmod(0o755)
    offline.chmod(0o755)
    return directory


def prepare(plan, data_dir, output):
    if output.exists() or output.is_symlink():
        raise FileExistsError(f'Choose an output directory that does not exist: {output}')
    documents = {
        'catalog.json': {'models': [plan['model']], 'runtimes': [plan['runtime']]},
        'approval.json': {'plans': [plan]},
        'profile.json': plan['profile'],
    }
    with tempfile.TemporaryDirectory(dir=output.parent, prefix='.strix-qwen4-') as temp:
        candidate = Path(temp) / 'bundle'
        candidate.mkdir(mode=0o700)
        stage(plan['model'], data_dir, candidate / 'offline')
        for filename, document in documents.items():
            (candidate / filename).write_text(json.dumps(document, indent=2) + '\n')
        if output.exists() or output.is_symlink():
            raise FileExistsError(f'Output directory appeared during preparation: {output}')
        candidate.rename(output)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--prepared', type=Path, required=True,
                        help="Strata's data directory containing models/ and packs/")
    parser.add_argument('--provider', required=True, help='provider repository@sha256:digest')
    parser.add_argument('--pull-image', action='store_true', help='also pull this digest into the local Podman store')
    parser.add_argument('--output', type=Path, required=True,
                        help='new bundle directory inside an existing working directory')
    args = parser.parse_args()
    try:
        plan = approval(args.provider)
        if args.pull_image:
            subprocess.run(['podman', 'pull', args.provider], check=True)
        prepare(plan, args.prepared, args.output)
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        parser.exit(1, f'Strata bundle preparation failed: {error}\n')
    print(f'Verified Strata bundle: {args.output}')
    print('Review catalog.json, approval.json, and profile.json before deploying.')


if __name__ == '__main__':
    main()
