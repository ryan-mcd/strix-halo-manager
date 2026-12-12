#!/usr/bin/env python3
"""Bind the default vLLM approval to a built image's manifest digest."""

import argparse
import hashlib
import json
from pathlib import Path
import re


DEPLOY = Path(__file__).resolve().parent.parent / 'deploy'


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('image', help='immutable image reference for the built vLLM provider')
    parser.add_argument('--version', required=True, help='vLLM version from the built image')
    args = parser.parse_args()
    image = args.image
    if not re.fullmatch(r'[a-z0-9][a-z0-9._:/-]{0,254}@sha256:[a-f0-9]{64}', image):
        parser.error('use a complete repository@sha256:digest image reference')

    plan = {name: json.loads((DEPLOY / f'vllm.{name}.example.json').read_text())
            for name in ('model', 'runtime', 'profile')}
    runtime = plan['runtime']
    runtime['image'] = image
    runtime['version'] = f'{args.version} · ROCm 10.1 · Python 3.14'
    runtime['capabilities'].append('vllm_python314')
    revision = hashlib.sha256(image.encode()).hexdigest()
    runtime['reference']['revision'] = revision
    profile = plan['profile']
    profile['id'] = f'{profile["id"]}-vllm-{revision[:12]}'
    profile['runtime'] = runtime['reference']
    print(json.dumps({'plans': [plan]}, indent=2))


if __name__ == '__main__':
    main()
