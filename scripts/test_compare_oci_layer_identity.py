#!/usr/bin/env python3
"""Check OCI identity comparison against a valid and tampered layer."""
import gzip
import hashlib
import io
import json
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile
import unittest

SCRIPT = Path(__file__).with_name('compare-oci-layer-identity.py')


def sha(data):
    return 'sha256:' + hashlib.sha256(data).hexdigest()


class LayerIdentityTest(unittest.TestCase):
    def test_valid_and_tampered_archive(self):
        plain = b'fixture payload' * 1000
        compressed = gzip.compress(plain, mtime=0)
        config = json.dumps({'rootfs': {'diff_ids': [sha(plain)]}}).encode()
        source = {'schemaVersion': 2, 'config': {'digest': sha(config)},
                  'layers': [{'mediaType': 'application/vnd.oci.image.layer.v1.tar+gzip',
                              'digest': sha(compressed), 'size': len(compressed)}]}
        storage = dict(source, layers=[{'mediaType': 'application/vnd.oci.image.layer.v1.tar',
                                       'digest': sha(plain), 'size': len(plain)}])
        manifest = json.dumps(source).encode()
        index = json.dumps({'manifests': [{'digest': sha(manifest)}]}).encode()
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / 'storage.json').write_text(json.dumps(storage))
            for corrupt in (False, True):
                with self.subTest(corrupt=corrupt):
                    payload = compressed if not corrupt else compressed[:-1] + bytes([compressed[-1] ^ 1])
                    with tarfile.open(root / 'archive.tar', 'w') as archive:
                        for name, data in [('index.json', index), ('blobs/sha256/' + sha(manifest)[7:], manifest),
                                           ('blobs/sha256/' + sha(config)[7:], config),
                                           ('blobs/sha256/' + sha(compressed)[7:], payload)]:
                            entry = tarfile.TarInfo(name)
                            entry.size = len(data)
                            archive.addfile(entry, io.BytesIO(data))
                    result = subprocess.run([sys.executable, str(SCRIPT), str(root / 'archive.tar'),
                                             str(root / 'storage.json')], capture_output=True, text=True)
                    self.assertEqual(result.returncode == 0, not corrupt, result.stderr)
                    if not corrupt:
                        self.assertEqual(json.loads(result.stdout)['verified_layers'], 1)


if __name__ == '__main__':
    unittest.main()
