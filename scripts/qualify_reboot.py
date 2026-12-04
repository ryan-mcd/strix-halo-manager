#!/usr/bin/env python3
"""Collect pre- and post-reboot Bifrost acceptance evidence on an isolated host."""
import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parent


def boot_id():
    value = Path('/proc/sys/kernel/random/boot_id').read_text().strip()
    if not re.fullmatch(r'[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}', value):
        raise ValueError('invalid Linux boot ID')
    return value


def baseline(commit, directory):
    before = boot_id()
    with tempfile.TemporaryDirectory(prefix='.reboot-baseline-', dir=directory) as temporary:
        subprocess.run(['python3', str(ROOT / 'qualify_hardware.py'), commit, temporary], check=True)
        data = json.loads((Path(temporary) / 'baseline.json').read_text())
    if before != boot_id():
        raise ValueError('boot changed while collecting the baseline')
    if data['commit'] != commit or data['image_digest'] != os.environ['STRIX_QUALIFIED_DIGEST']:
        raise ValueError('baseline identity differs from the requested candidate')
    return {'boot_id':before, 'baseline':data}


def write_new(path, value):
    temporary = None
    try:
        with tempfile.NamedTemporaryFile(mode='w', encoding='utf-8', dir=path.parent,
                                         prefix='.reboot-record-', delete=False) as output:
            temporary = Path(output.name)
            json.dump(value, output, indent=2)
            output.write('\n')
            output.flush()
            os.fsync(output.fileno())
        os.link(temporary, path)
        directory = os.open(path.parent, os.O_RDONLY | os.O_DIRECTORY)
        try:
            os.fsync(directory)
        finally:
            os.close(directory)
    finally:
        if temporary is not None:
            temporary.unlink(missing_ok=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('phase', choices=['before', 'after'])
    parser.add_argument('commit')
    parser.add_argument('directory', type=Path)
    args = parser.parse_args()
    if not re.fullmatch(r'[a-f0-9]{40}', args.commit):
        parser.error('commit must be a full lowercase Git SHA')
    digest = os.environ.get('STRIX_QUALIFIED_DIGEST', '')
    if not re.fullmatch(r'sha256:[a-f0-9]{64}', digest):
        parser.error('STRIX_QUALIFIED_DIGEST must identify the exact console image')
    args.directory.mkdir(parents=True, exist_ok=True)
    before_path = args.directory / 'reboot-before.json'
    after_path = args.directory / 'reboot-after.json'
    if args.phase == 'before':
        if before_path.exists() or after_path.exists():
            raise ValueError('reboot evidence already exists in this directory')
        write_new(before_path, baseline(args.commit, args.directory))
        print('Pre-reboot acceptance recorded')
        return
    before = json.loads(before_path.read_text())
    if after_path.exists():
        raise ValueError('post-reboot evidence already exists in this directory')
    if before['boot_id'] == boot_id():
        raise ValueError('the host has not rebooted since the pre-reboot baseline')
    if before['baseline']['commit'] != args.commit or before['baseline']['image_digest'] != digest:
        raise ValueError('pre-reboot evidence identifies a different candidate')
    after = baseline(args.commit, args.directory)
    if after['baseline']['alias'] != before['baseline']['alias']:
        raise ValueError('serving alias differs from the pre-reboot baseline')
    if after['baseline']['active_profile'] != before['baseline']['active_profile']:
        raise ValueError('serving profile differs from the pre-reboot baseline')
    write_new(after_path, after)
    print('Post-reboot acceptance recorded with the same candidate and serving alias')


if __name__ == '__main__':
    main()
