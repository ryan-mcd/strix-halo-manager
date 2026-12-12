#!/usr/bin/env python3
"""Check that OCI extraction observes layers and rejects unverified content."""
import hashlib
import io
import json
from pathlib import Path
import subprocess
import tarfile
import tempfile

from oci_manifest import manifest_name


def descriptor(data, kind):
    return {'mediaType': kind, 'digest': 'sha256:' + hashlib.sha256(data).hexdigest(), 'size': len(data)}


def add_file(archive, name, data):
    info = tarfile.TarInfo(name)
    info.size = len(data)
    archive.addfile(info, io.BytesIO(data))


def layer(name, data):
    result = io.BytesIO()
    with tarfile.open(fileobj=result, mode='w') as archive:
        add_file(archive, name, data)
    return result.getvalue()


def image(path, layers, corrupt=False):
    config = json.dumps({'os': 'linux', 'architecture': 'amd64', 'config': {'User': '65532:65532'}}).encode()
    manifest = json.dumps({'schemaVersion': 2,
                           'config': descriptor(config, 'application/vnd.oci.image.config.v1+json'),
                           'layers': [descriptor(item, 'application/vnd.oci.image.layer.v1.tar')
                                      for item in layers]}).encode()
    index = json.dumps({'schemaVersion': 2, 'manifests': [
        descriptor(manifest, 'application/vnd.oci.image.manifest.v1+json')]}).encode()
    with tarfile.open(path, 'w') as archive:
        add_file(archive, 'index.json', index)
        for item in (config, manifest, *layers):
            name = 'blobs/sha256/' + hashlib.sha256(item).hexdigest()
            add_file(archive, name, b'corrupt' if corrupt and item == layers[-1] else item)


with tempfile.TemporaryDirectory() as directory:
    root = Path(directory)
    archive, result = root / 'image.tar', root / 'console'
    first, second = layer('strix-manager', b'old'), layer('strix-manager', b'new')

    def extract():
        return subprocess.run(['python3', str(Path(__file__).with_name('extract-console.py')),
                               str(archive), str(result)], capture_output=True, text=True)

    image(archive, [first, second])
    assert extract().returncode == 0
    assert result.read_bytes() == b'new' and result.stat().st_mode & 0o111
    layout = root / 'layout'
    with tarfile.open(archive) as source:
        source.extractall(layout, filter='data')
        assert manifest_name(layout) == manifest_name(source)
    index = layout / 'index.json'
    entries = json.loads(index.read_text())
    entries['manifests'].append({**entries['manifests'][0],
                                 'annotations': {'org.opencontainers.image.ref.name': 'test'}})
    index.write_text(json.dumps(entries))
    assert manifest_name(layout, reference='test')['digest'] == entries['manifests'][0]['digest']
    (layout / 'blobs/sha256' / hashlib.sha256(second).hexdigest()).write_bytes(b'corrupt')
    try:
        manifest_name(layout, reference='test')
    except ValueError as error:
        assert 'OCI object failed verification' in str(error)
    else:
        raise AssertionError('accepted a corrupt OCI layout layer')
    image(archive, [first, layer('.wh.strix-manager', b'')])
    assert extract().returncode != 0 and not result.exists()
    image(archive, [first, layer('.wh..wh..opq', b'')])
    assert extract().returncode != 0 and not result.exists()
    mixed = io.BytesIO()
    with tarfile.open(fileobj=mixed, mode='w') as contents:
        add_file(contents, 'strix-manager', b'replacement')
        add_file(contents, '.wh..wh..opq', b'')
    image(archive, [first, mixed.getvalue()])
    assert extract().returncode == 0 and result.read_bytes() == b'replacement'
    image(archive, [first], corrupt=True)
    assert extract().returncode != 0
print('PASS: extraction uses the final layer and rejects removed or corrupt executables')
