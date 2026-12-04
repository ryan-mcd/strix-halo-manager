#!/usr/bin/env python3
"""Reject workflow action references that are not full commit hashes."""
from pathlib import Path
import re
import sys

bad = []
for path in sorted(Path('.github/workflows').glob('*.yml')):
    for number, line in enumerate(path.read_text().splitlines(), 1):
        match = re.match(r'^\s*-?\s*uses:\s*([^\s#]+)', line)
        if not match:
            continue
        reference = match.group(1).strip('"\'')
        if reference.startswith('./'):
            continue
        if not re.fullmatch(r'[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+(?:/[A-Za-z0-9_./-]+)?@[0-9a-f]{40}', reference):
            bad.append(f'{path}:{number}: action must use a full commit SHA: {reference}')
if bad:
    print('\n'.join(bad), file=sys.stderr)
    sys.exit(1)
print('PASS: workflow actions are pinned to full commit hashes')
