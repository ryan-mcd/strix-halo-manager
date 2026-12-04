#!/usr/bin/env python3
"""Verify an OCI archive by content digest and print its linux/amd64 manifest."""
import argparse
import hashlib
import json
import tarfile


def digest(data):
    return "sha256:" + hashlib.sha256(data).hexdigest()


def manifest_name(archive, console=True, builder=False):
    def read(name):
        with archive.extractfile(name) as stream:
            return stream.read()

    index = json.loads(read('index.json'))
    [descriptor] = [d for d in index['manifests']
                    if d['mediaType'] == 'application/vnd.oci.image.manifest.v1+json']
    def verify(ref, keep=False):
        algorithm, value = ref['digest'].split(':', 1)
        if algorithm != 'sha256':
            raise ValueError("unsupported digest")
        with archive.extractfile(f'blobs/{algorithm}/{value}') as stream:
            if keep:
                payload = stream.read()
                size, actual = len(payload), digest(payload)
            else:
                size = archive.getmember(f'blobs/{algorithm}/{value}').size
                hasher = hashlib.sha256()
                while chunk := stream.read(65536):
                    hasher.update(chunk)
                actual = "sha256:" + hasher.hexdigest()
                payload = None
        if size != ref['size'] or actual != ref['digest']:
            raise ValueError(f'OCI object failed verification: {ref["digest"]}')
        return payload

    manifest = json.loads(verify(descriptor, True))
    config = json.loads(verify(manifest['config'], True))
    if (config.get('os'), config.get('architecture')) != ('linux', 'amd64'):
        raise ValueError('manifest is not a Linux AMD64 image')
    if not builder and config.get('config', {}).get('User') != '65532:65532':
        raise ValueError('manifest is not the expected non-root Linux AMD64 image')
    for ref in manifest['layers']:
        verify(ref)
    total = sum(ref['size'] for ref in manifest['layers'])
    if console and total > 50 * 1024 * 1024:
        raise ValueError('compressed image exceeds 50 MiB')
    return {'digest': descriptor['digest'], 'compressed_layer_bytes': total,
            'image_config_digest': manifest['config']['digest']}


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('archive')
    kind = parser.add_mutually_exclusive_group()
    kind.add_argument('--runtime', action='store_true', help='verify a heavyweight runtime without the console size limit')
    kind.add_argument('--builder', action='store_true', help='verify a build-stage image without console user or size requirements')
    args = parser.parse_args()
    with tarfile.open(args.archive, 'r:*') as source:
        print(json.dumps(manifest_name(source, console=not (args.runtime or args.builder), builder=args.builder), indent=2))
