#!/usr/bin/env python3
"""Publish approved files from a local bundle into the serving account's artifact store."""
import argparse
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import stat
import tempfile

MAX_BYTES = 160 * 1024 ** 3
PACK_NAMES = {'dense.gguf': 'qwen-nvfp4-gptq-dense.gguf',
              'ple.gguf': 'ple-fp8.gguf', 'embd.gguf': 'token-embd-bf16.gguf'}


def relative(path):
    return (isinstance(path, str) and 1 <= len(path) <= 256
            and all(re.fullmatch(r'[A-Za-z0-9_-][A-Za-z0-9_.-]*', piece) for piece in path.split('/')))


def copy_file(source, target, count, expected):
    if source.resolve() != source:
        raise ValueError('Local bundle contains a symlink')
    digest = hashlib.sha256()
    fd = os.open(source, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(fd, 'rb') as source_file:
        disk = os.fstat(source_file.fileno())
        if not stat.S_ISREG(disk.st_mode) or disk.st_size != count:
            raise ValueError('Bundle file differs from the approved size or is not a regular file')
        target.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
        with target.open('xb') as output:
            for chunk in iter(lambda: source_file.read(1024 * 1024), b''):
                count -= len(chunk)
                if count < 0:
                    raise ValueError('Bundle member grew during staging')
                digest.update(chunk)
                output.write(chunk)
            if count or digest.hexdigest() != expected:
                raise ValueError('Local bundle differs from the approved digest')
            output.flush()
            os.fsync(output.fileno())


def stage(manifest, source, destination, publisher_paths):
    model_root = Path.home().resolve() / '.local/share/ai-box/models'
    if (destination.resolve() != destination or not destination.is_relative_to(model_root)
            or destination == model_root or not relative(destination.relative_to(model_root).as_posix())
            or destination.relative_to(model_root).parts[0] in ('console-incoming', '.incoming')):
        raise ValueError('Destination must be a canonical path inside the serving model store')
    if not source.is_dir() or source.resolve() != source:
        raise ValueError('Source must be a canonical directory')
    with manifest.open('rb') as stream:
        payload = stream.read(65537)
    if len(payload) > 65536:
        raise ValueError('Model manifest exceeds the limit')
    model = json.loads(payload)
    files = model['files']
    if (model.get('schema') != 1 or model.get('source') != {'kind': 'offline'} or not isinstance(files, list)
            or not 1 <= len(files) <= 128 or any(
                not relative(file.get('path')) or type(file.get('bytes')) is not int
                or not 1 <= file['bytes'] <= MAX_BYTES or not isinstance(file.get('digest'), str)
                or not re.fullmatch(r'[0-9a-f]{64}', file['digest']) for file in files)
            or len({file['path'] for file in files}) != len(files)
            or sum(file['bytes'] for file in files) > MAX_BYTES):
        raise ValueError('A bounded version 1 offline manifest with unique canonical file paths is required')
    if publisher_paths and model.get('format') != 'strata_pack':
        raise ValueError('The prepared publisher layout is only for the bundled Strata example')
    private = Path.home().resolve() / '.config/ai-box'
    if private.resolve() != private:
        raise ValueError('Serving configuration must be canonical')
    private.mkdir(mode=0o700, parents=True, exist_ok=True)
    lock = os.open(private / '.download.lock', os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW, 0o600)
    with os.fdopen(lock, 'wb') as guard:
        fcntl.flock(guard, fcntl.LOCK_EX | fcntl.LOCK_NB)
        if destination.exists():
            raise FileExistsError('The approved artifact path already exists')
        destination.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
        if shutil.disk_usage(destination.parent).free < sum(file['bytes'] for file in files):
            raise OSError('Insufficient free space to copy the offline artifact')
        with tempfile.TemporaryDirectory(prefix='.offline-', dir=destination.parent) as temporary:
            pending = Path(temporary) / 'artifact'
            pending.mkdir(mode=0o700)
            for file in files:
                name = file['path']
                presented = PACK_NAMES.get(name, name) if publisher_paths else name
                copy_file(source / presented, pending / name, file['bytes'], file['digest'])
            for folder, _, _ in os.walk(pending, topdown=False):
                fd = os.open(folder, os.O_RDONLY)
                try:
                    os.fsync(fd)
                finally:
                    os.close(fd)
            if destination.exists():
                raise FileExistsError('The approved artifact path already exists')
            pending.rename(destination)
            fd = os.open(destination.parent, os.O_RDONLY)
            try:
                os.fsync(fd)
            finally:
                os.close(fd)


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument('manifest', type=Path)
    cli.add_argument('source', type=Path)
    cli.add_argument('destination', type=Path)
    cli.add_argument('--strata-publisher-layout', action='store_true')
    args = cli.parse_args()
    if os.geteuid() == 0:
        cli.error('Run this as the unprivileged serving account')
    try:
        stage(args.manifest, args.source, args.destination, args.strata_publisher_layout)
    except (ValueError, OSError, KeyError, TypeError, AttributeError) as error:
        cli.exit(1, f'Offline staging failed: {error}\n')
    print('Verified offline artifact published. Import it in Library to register the verified bundle.')


if __name__ == '__main__':
    main()
