#!/usr/bin/env python3
"""Verify required OCI executables and compare the console with its builder."""
import hashlib
import json
from pathlib import Path
import tarfile
import sys

from oci_manifest import manifest_name


def sha256(stream):
    return hashlib.file_digest(stream, 'sha256').hexdigest()


def image_hashes(path, names=('strix-manager', 'strix-gateway', 'strix-admission')):
    with tarfile.open(path, 'r:*') as archive:
        manifest_name(archive)
        index = json.load(archive.extractfile('index.json'))
        [descriptor] = [item for item in index['manifests']
                        if item['mediaType'] == 'application/vnd.oci.image.manifest.v1+json']
        manifest = json.load(archive.extractfile('blobs/sha256/' + descriptor['digest'][7:]))
        config = json.load(archive.extractfile('blobs/sha256/' + manifest['config']['digest'][7:]))['config']
        if config.get('Entrypoint') != [f'/{names[0]}'] or config.get('Cmd'):
            raise ValueError(f'image must accept arguments at its /{names[0]} entry point')
        results = {name: None for name in names}
        for layer in manifest['layers']:
            replacements = {}
            removed = set()
            with tarfile.open(fileobj=archive.extractfile('blobs/sha256/' + layer['digest'][7:]), mode='r|*') as contents:
                for member in contents:
                    name = member.name.removeprefix('./')
                    if name == '.wh..wh..opq':
                        removed.update(names)
                    elif name.startswith('.wh.') and name[4:] in names:
                        removed.add(name[4:])
                    elif name in names:
                        if not member.isfile() or member.size == 0:
                            raise ValueError(f'{name} is not a nonempty regular OCI layer file')
                        replacements[name] = sha256(contents.extractfile(member))
            for name in names:
                if name in replacements:
                    results[name] = replacements[name]
                elif name in removed:
                    results[name] = None
        if any(value is None for value in results.values()):
            raise ValueError('a required executable is absent from the OCI archive')
        return results


def file_hash(path):
    with Path(path).open('rb') as source:
        return sha256(source)


if len(sys.argv) == 3 and sys.argv[1] == '--image-only':
    image_hashes(sys.argv[2])
    print('PASS: image contains the manager, gateway and admission executables and accepts role arguments')
elif len(sys.argv) == 4 and sys.argv[1] == '--driver-image':
    _, _, driver, path = sys.argv
    files = {
        'podman-driver': ('strix-podman-driver', 'strix-manager'),
        'kubernetes-driver': ('strix-kubernetes-driver', 'strix-kube-templates'),
    }
    image_hashes(path, files[driver])
    print(f'PASS: {driver} image contains its driver and worker executables')
else:
    console, builder_console, builder_gateway, builder_admission, helper, builder_helper = sys.argv[1:]
    hashes = image_hashes(console)
    for name, path in [('strix-manager', builder_console), ('strix-gateway', builder_gateway), ('strix-admission', builder_admission)]:
        if hashes[name] != file_hash(path):
            raise ValueError(f'scanned builder {name} differs from the candidate OCI')
    if file_hash(helper) != file_hash(builder_helper):
        raise ValueError('scanned builder helper differs from the shipped helper')
    print('PASS: scanned builder executables match the candidate image and helper')
