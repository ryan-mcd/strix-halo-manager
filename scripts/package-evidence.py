#!/usr/bin/env python3
"""Package the indexed local source and evidence for an offline reviewer."""
import gzip
import hashlib
import io
import json
import os
from pathlib import Path
import re
import sys
import tarfile

ROOT = Path(__file__).resolve().parent.parent
INDEXES = (Path('out/chain/SOURCE-SHA256SUMS'), Path('out/chain/SHA256SUMS'))


def checked_paths(index):
    for line in (ROOT / index).read_text().splitlines():
        match = re.fullmatch(r'([0-9a-f]{64})  ([^\n]+)', line)
        if not match:
            raise ValueError(f'invalid checksum entry in {index}')
        expected, name = match.groups()
        relative = Path(name)
        if relative.is_absolute() or '..' in relative.parts or relative == Path('.'):
            raise ValueError(f'unsafe evidence path: {name}')
        path = ROOT / relative
        if path.is_symlink() or not path.is_file() or not path.resolve().is_relative_to(ROOT):
            raise ValueError(f'missing or unsafe evidence file: {name}')
        with path.open('rb') as source:
            if hashlib.file_digest(source, 'sha256').hexdigest() != expected:
                raise ValueError(f'checksum mismatch: {name}')
        yield relative


def main():
    if len(sys.argv) != 2:
        raise SystemExit('usage: package-evidence.py OUTPUT.tar.gz')
    output = Path(sys.argv[1]).resolve()
    if output.exists():
        raise FileExistsError(f'output already exists: {output}')
    paths = sorted(set(INDEXES).union(*(set(checked_paths(index)) for index in INDEXES)))
    if output.is_relative_to(ROOT) and output.relative_to(ROOT) in paths:
        raise ValueError('output overlaps an indexed input')
    note = json.dumps({'scope': 'indexed local source and evidence; not a signed release',
                       'limitations': ['See out/chain/linked-evidence.json for linked files excluded by size or missing at indexing time.',
                                       'Hardware diagnostics include fixtures and unlabeled test containers.',
                                       'Review contents before sharing.'],
                       'verification': 'Run sha256sum --check out/chain/SOURCE-SHA256SUMS and out/chain/SHA256SUMS.'},
                      indent=2).encode() + b'\n'
    output.parent.mkdir(parents=True, exist_ok=True)
    temporary = output.with_name(output.name + '.partial-' + str(os.getpid()))
    try:
        with temporary.open('xb') as raw, gzip.GzipFile(filename='', fileobj=raw, mode='wb', mtime=0) as compressed:
            with tarfile.open(fileobj=compressed, mode='w|') as archive:
                info = tarfile.TarInfo('EVIDENCE-BUNDLE.json')
                info.size, info.mode, info.mtime = len(note), 0o644, 0
                archive.addfile(info, io.BytesIO(note))
                for relative in paths:
                    path = ROOT / relative
                    info = archive.gettarinfo(str(path), arcname=relative.as_posix())
                    if not info.isfile():
                        raise ValueError(f'evidence changed while packaging: {relative}')
                    info.uid = info.gid = info.mtime = 0
                    info.uname = info.gname = ''
                    with path.open('rb') as source:
                        archive.addfile(info, source)
        os.link(temporary, output)
    finally:
        temporary.unlink(missing_ok=True)
    print(f'Packaged {len(paths)} indexed files in {output}')


if __name__ == '__main__':
    main()
