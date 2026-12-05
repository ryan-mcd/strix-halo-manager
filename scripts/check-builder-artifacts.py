#!/usr/bin/env python3
"""Compare builder executables with the scanned console OCI and shipped helper."""
import hashlib
import json
from pathlib import Path
import tarfile
import sys

from oci_manifest import manifest_name


def sha256(stream):
    return hashlib.file_digest(stream, 'sha256').hexdigest()


def console_hash(path):
    with tarfile.open(path, 'r:*') as archive:
        manifest_name(archive)
        index = json.load(archive.extractfile('index.json'))
        [descriptor] = [item for item in index['manifests']
                        if item['mediaType'] == 'application/vnd.oci.image.manifest.v1+json']
        manifest = json.load(archive.extractfile('blobs/sha256/' + descriptor['digest'][7:]))
        result = None
        for layer in manifest['layers']:
            replacement = None
            removed = False
            with tarfile.open(fileobj=archive.extractfile('blobs/sha256/' + layer['digest'][7:]), mode='r|*') as contents:
                for member in contents:
                    name = member.name.removeprefix('./')
                    if name in ('.wh.strix-manager', '.wh..wh..opq'):
                        removed = True
                    elif name == 'strix-manager':
                        if not member.isfile():
                            raise ValueError('console executable is not a regular OCI layer file')
                        replacement = sha256(contents.extractfile(member))
            if replacement is not None:
                result = replacement
            elif removed:
                result = None
        if result is None:
            raise ValueError('console executable is absent from the OCI archive')
        return result


def file_hash(path):
    with Path(path).open('rb') as source:
        return sha256(source)


console, builder_console, helper, builder_helper = sys.argv[1:]
if console_hash(console) != file_hash(builder_console):
    raise ValueError('scanned builder console differs from the candidate OCI')
if file_hash(helper) != file_hash(builder_helper):
    raise ValueError('scanned builder helper differs from the shipped helper')
print('PASS: scanned builder executables match the candidate console and helper')
