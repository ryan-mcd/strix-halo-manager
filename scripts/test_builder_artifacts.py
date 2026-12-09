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
        archive_file(layer, 'strix-gateway', b'gateway executable')
        archive_file(layer, 'strix-admission', b'admission executable')
    layer = layer_buffer.getvalue()
    oci = root / 'image.tar'

    def write_image(layers, entrypoint=None, command=None):
        config = json.dumps({'os':'linux', 'architecture':'amd64', 'config':{
            'User':'65532:65532', 'Entrypoint':entrypoint if entrypoint is not None else ['/strix-manager'],
            'Cmd':command,
        }}).encode()
        manifest = json.dumps({
            'schemaVersion':2,
            'config':descriptor(config, 'application/vnd.oci.image.config.v1+json'),
            'layers':[descriptor(item, 'application/vnd.oci.image.layer.v1.tar') for item in layers],
        }).encode()
        index = json.dumps({'schemaVersion':2, 'manifests':[
            descriptor(manifest, 'application/vnd.oci.image.manifest.v1+json')]}).encode()
        with tarfile.open(oci, 'w') as archive:
            archive_file(archive, 'index.json', index)
            for data in (config, manifest, *layers):
                archive_file(archive, 'blobs/sha256/' + hashlib.sha256(data).hexdigest(), data)

    write_image([layer])
    console, helper, builder_helper = (root / name for name in ('console', 'helper', 'builder-helper'))
    console.write_bytes(b'console executable')
    gateway, admission = root / 'gateway', root / 'admission'
    gateway.write_bytes(b'gateway executable')
    admission.write_bytes(b'admission executable')
    helper.write_bytes(b'helper executable')
    builder_helper.write_bytes(b'helper executable')

    def check(success):
        result = subprocess.run(['python3', str(Path(__file__).with_name('check-builder-artifacts.py')),
                                 str(oci), str(console), str(gateway), str(admission), str(helper), str(builder_helper)],
                                capture_output=True, text=True)
        assert (result.returncode == 0) == success, result.stderr

    def check_image(success):
        result = subprocess.run(['python3', str(Path(__file__).with_name('check-builder-artifacts.py')),
                                 '--image-only', str(oci)], capture_output=True, text=True)
        assert (result.returncode == 0) == success, result.stderr

    check(True)
    check_image(True)
    write_image([layer], entrypoint=['/strix-gateway'])
    check_image(False)
    write_image([layer], command=['console'])
    check_image(False)
    write_image([layer])
    console.write_bytes(b'altered executable')
    check(False)
    console.write_bytes(b'console executable')
    gateway.write_bytes(b'altered gateway')
    check(False)
    gateway.write_bytes(b'gateway executable')
    admission.write_bytes(b'altered admission')
    check(False)
    admission.write_bytes(b'admission executable')
    builder_helper.write_bytes(b'altered helper')
    check(False)
    builder_helper.write_bytes(b'helper executable')
    whiteout_buffer = io.BytesIO()
    with tarfile.open(fileobj=whiteout_buffer, mode='w') as whiteout:
        archive_file(whiteout, '.wh.strix-gateway', b'')
    write_image([layer, whiteout_buffer.getvalue()])
    check(False)
    check_image(False)
    opaque_buffer = io.BytesIO()
    with tarfile.open(fileobj=opaque_buffer, mode='w') as opaque:
        archive_file(opaque, '.wh..wh..opq', b'')
    write_image([layer, opaque_buffer.getvalue()])
    check(False)
    check_image(False)
    replacement_buffer = io.BytesIO()
    with tarfile.open(fileobj=replacement_buffer, mode='w') as replacement:
        archive_file(replacement, 'strix-manager', b'console executable')
        archive_file(replacement, 'strix-gateway', b'gateway executable')
        archive_file(replacement, 'strix-admission', b'admission executable')
        archive_file(replacement, '.wh..wh..opq', b'')
    write_image([layer, replacement_buffer.getvalue()])
    check(True)
    check_image(True)
    empty_buffer = io.BytesIO()
    with tarfile.open(fileobj=empty_buffer, mode='w') as empty:
        archive_file(empty, 'strix-gateway', b'')
    write_image([layer, empty_buffer.getvalue()])
    check_image(False)
print('PASS: artifact comparison rejects mismatched or missing image and helper binaries')
