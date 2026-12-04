#!/usr/bin/env python3
"""Add local evidence linked by documentation to the reviewer checksum index."""
import hashlib
import json
from pathlib import Path
import re

ROOT = Path(__file__).resolve().parent.parent
INDEX = Path('out/chain/SHA256SUMS')
REPORT = Path('out/chain/linked-evidence.json')
INDEX_FILES = {INDEX, Path('out/chain/SOURCE-SHA256SUMS')}
MAX_FILE_BYTES = 50 * 1024 * 1024


def digest(path):
    with path.open('rb') as source:
        return hashlib.file_digest(source, 'sha256').hexdigest()


def main():
    checksums = {}
    for line in (ROOT / INDEX).read_text().splitlines():
        match = re.fullmatch(r'([0-9a-f]{64})  (.+)', line)
        if not match:
            raise ValueError('invalid evidence checksum entry')
        expected, name = match.groups()
        path = Path(name)
        if path.is_absolute() or '..' in path.parts or not (ROOT / path).resolve().is_relative_to(ROOT):
            raise ValueError(f'unsafe indexed path: {name}')
        if digest(ROOT / path) != expected:
            raise ValueError(f'existing evidence changed: {name}')
        if path not in INDEX_FILES:
            checksums[path] = expected

    references = set()
    for document in (ROOT / 'docs').rglob('*.md'):
        for target in re.findall(r'\]\(([^)]+)\)', document.read_text()):
            if target.startswith('../out/'):
                relative = Path(target[3:].split('#', 1)[0])
                if '..' in relative.parts:
                    raise ValueError(f'unsafe documentation reference: {target}')
                references.add(relative)

    missing, excluded, included = [], [], []
    for reference in sorted(references):
        absolute = ROOT / reference
        if not absolute.exists():
            missing.append(str(reference))
            continue
        if not absolute.resolve().is_relative_to(ROOT / 'out'):
            raise ValueError(f'evidence reference escapes output directory: {reference}')
        paths = sorted(p for p in absolute.rglob('*') if p.is_file()) if absolute.is_dir() else [absolute]
        for path in paths:
            relative = path.relative_to(ROOT)
            if relative in INDEX_FILES:
                continue  # The packager includes both indexes directly.
            if path.is_symlink() or not path.resolve().is_relative_to(ROOT / 'out'):
                raise ValueError(f'unsafe evidence file: {relative}')
            if relative in checksums:
                included.append(str(relative))
                continue
            if path.stat().st_size > MAX_FILE_BYTES:
                excluded.append({'path': str(relative), 'bytes': path.stat().st_size})
                continue
            checksums[relative] = digest(path)
            included.append(str(relative))

    report = {'scope': 'local out/ links in docs/*.md, including files in linked directories',
              'max_added_file_bytes': MAX_FILE_BYTES, 'included': sorted(set(included)),
              'missing_references': missing, 'excluded_large_files': excluded}
    (ROOT / REPORT).write_text(json.dumps(report, indent=2) + '\n')
    checksums[REPORT] = digest(ROOT / REPORT)
    (ROOT / INDEX).write_text(''.join(f'{value}  {path}\n' for path, value in sorted(checksums.items())))
    print(f'Indexed {len(set(included))} linked files; {len(missing)} missing references; {len(excluded)} large files excluded')


if __name__ == '__main__':
    main()
