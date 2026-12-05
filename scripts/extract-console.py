#!/usr/bin/env python3
"""Extract the console executable from a verified OCI archive for acceptance testing."""
import json
import os
from pathlib import Path
import shutil
import sys
import tarfile

from oci_manifest import manifest_name


def extract_console(source, destination):
    found = False
    with tarfile.open(source, 'r:*') as archive:
        manifest_name(archive)
        index = json.load(archive.extractfile('index.json'))
        [descriptor] = [item for item in index['manifests']
                        if item['mediaType'] == 'application/vnd.oci.image.manifest.v1+json']
        manifest = json.load(archive.extractfile('blobs/sha256/' + descriptor['digest'][7:]))
        for layer in manifest['layers']:
            replaced = False
            removed = False
            with tarfile.open(fileobj=archive.extractfile('blobs/sha256/' + layer['digest'][7:]), mode='r|*') as contents:
                for member in contents:
                    name = member.name.removeprefix('./')
                    if name in ('.wh.strix-manager', '.wh..wh..opq'):
                        removed = True
                    elif name == 'strix-manager':
                        if not member.isfile() or member.size > 50 * 1024 * 1024:
                            raise ValueError('invalid console executable in OCI archive')
                        with destination.open('wb') as output:
                            shutil.copyfileobj(contents.extractfile(member), output)
                        replaced = True
            if replaced:
                found = True
            elif removed:
                found = False
    if not found:
        destination.unlink(missing_ok=True)
        raise ValueError('console executable is absent from the OCI archive')
    os.chmod(destination, 0o755)


if __name__ == '__main__':
    extract_console(Path(sys.argv[1]), Path(sys.argv[2]))
