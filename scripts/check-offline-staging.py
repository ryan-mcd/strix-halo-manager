#!/usr/bin/env python3
"""Check atomic offline publication and failed verification against disposable files."""
import errno
import hashlib
import json
from pathlib import Path
import runpy
import sys
import tempfile
from unittest.mock import patch

stage = runpy.run_path(str(Path(__file__).with_name('stage-offline.py')))['stage']
with tempfile.TemporaryDirectory(prefix='strix-offline-test-') as directory:
    home = Path(directory).resolve()
    bundle = home / 'bundle'
    bundle.mkdir()
    file = bundle / 'ready.bin'
    file.write_bytes(b'prepared bundle')
    approved = {'path':file.name, 'bytes':file.stat().st_size, 'digest':hashlib.sha256(file.read_bytes()).hexdigest()}
    model = {'schema':1, 'format':'strata_pack', 'source':{'kind':'offline'}, 'files':[approved]}
    manifest = home / 'manifest.json'
    manifest.write_text(json.dumps(model))
    with patch.object(Path, 'home', return_value=home):
        root = home / '.local/share/ai-box/models'
        good = root / 'good'
        stage(manifest, bundle, good, False)
        assert (good / file.name).read_bytes() == file.read_bytes()
        file.write_bytes(b'corrupt payload')
        bad = root / 'bad'
        try:
            stage(manifest, bundle, bad, False)
        except ValueError:
            assert not bad.exists() and not list(root.glob('.offline-*'))
        else:
            raise AssertionError('A failed artifact appeared in the model store')
print('PASS: successful atomic offline publication and failed artifact cleanup')

if len(sys.argv) == 2:
    # Exercise a real ENOSPC after the free-space check in a disposable 1 MiB tmpfs.
    with tempfile.TemporaryDirectory() as source_dir, tempfile.TemporaryDirectory(dir=sys.argv[1]) as model_dir:
        bundle = Path(source_dir)
        home = Path(model_dir).resolve()
        payload = b'x' * (768 * 1024)
        (bundle / 'weights.gguf').write_bytes(payload)
        manifest = bundle / 'manifest.json'
        manifest.write_text(json.dumps({
            'schema': 1, 'source': {'kind': 'offline'}, 'files': [
                {'path': 'weights.gguf', 'bytes': len(payload), 'digest': hashlib.sha256(payload).hexdigest()},
            ],
        }))
        root = home / '.local/share/ai-box/models'
        previous = root / 'previous/weights.gguf'
        previous.parent.mkdir(parents=True)
        previous.write_bytes(b'known-good')
        filler = home / 'competing-write'
        destination = root / 'candidate'
        original_copy = stage.__globals__['copy_file']

        def copy_with_competing_write(*args):
            filler.write_bytes(b'y' * (512 * 1024))
            original_copy(*args)

        with patch.object(Path, 'home', return_value=home):
            with patch.dict(stage.__globals__, copy_file=copy_with_competing_write):
                try:
                    stage(manifest, bundle, destination, False)
                except OSError as error:
                    assert error.errno == errno.ENOSPC, error
                else:
                    raise AssertionError('The limited filesystem did not report ENOSPC')
            assert previous.read_bytes() == b'known-good'
            assert not destination.exists() and not list(root.glob('.offline-*'))
            filler.unlink()
            stage(manifest, bundle, destination, False)
            assert (destination / 'weights.gguf').read_bytes() == payload
    print('PASS: real disk exhaustion preserved the prior artifact and allowed a clean retry')
