#!/usr/bin/env python3
"""Verify that the builder comparison rejects changed release executables."""
import hashlib
import io
import json
from pathlib import Path
import subprocess
import tarfile
import tempfile


def descriptor(data, media_type):
    return {'mediaType':media_type, 'digest':'sha256:' + hashlib.sha256(data).hexdigest(), 'size':len(data)}


def archive_file(path, name, data):
    info = tarfile.TarInfo(name)
    info.size = len(data)
    path.addfile(info, io.BytesIO(data))


with tempfile.TemporaryDirectory() as directory:
    root = Path(directory)
    layer_buffer = io.BytesIO()
    with tarfile.open(fileobj=layer_buffer, mode='w') as layer:
        archive_file(layer, 'strix-manager', b'console executable')
    layer = layer_buffer.getvalue()
    config = json.dumps({'os':'linux', 'architecture':'amd64', 'config':{'User':'65532:65532'}}).encode()
    manifest = json.dumps({
        'schemaVersion':2,
        'config':descriptor(config, 'application/vnd.oci.image.config.v1+json'),
        'layers':[descriptor(layer, 'application/vnd.oci.image.layer.v1.tar')],
    }).encode()
    index = json.dumps({'schemaVersion':2, 'manifests':[
        descriptor(manifest, 'application/vnd.oci.image.manifest.v1+json')]}).encode()
    oci = root / 'image.tar'
    with tarfile.open(oci, 'w') as archive:
        archive_file(archive, 'index.json', index)
        for data in (config, manifest, layer):
            archive_file(archive, 'blobs/sha256/' + hashlib.sha256(data).hexdigest(), data)
    console, helper, builder_helper = (root / name for name in ('console', 'helper', 'builder-helper'))
    console.write_bytes(b'console executable')
    helper.write_bytes(b'helper executable')
    builder_helper.write_bytes(b'helper executable')

    def check(success):
        result = subprocess.run(['python3', str(Path(__file__).with_name('check-builder-artifacts.py')),
                                 str(oci), str(console), str(helper), str(builder_helper)],
                                capture_output=True, text=True)
        assert (result.returncode == 0) == success, result.stderr

    check(True)
    console.write_bytes(b'altered executable')
    check(False)
    console.write_bytes(b'console executable')
    builder_helper.write_bytes(b'altered helper')
    check(False)
print('PASS: artifact comparison rejects mismatched console and broker binaries')
