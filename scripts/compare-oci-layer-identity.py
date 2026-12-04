#!/usr/bin/env python3
"""Verify an OCI archive and uncompressed storage manifest have identical layers."""
import hashlib
import json
from pathlib import Path
import sys
import tarfile
import zlib


def require(condition, message):
    if not condition:
        raise ValueError(message)


def digest(data):
    return 'sha256:' + hashlib.sha256(data).hexdigest()


def blob(archive, reference):
    require(reference.startswith('sha256:') and len(reference) == 71, 'invalid blob digest')
    return archive.extractfile('blobs/sha256/' + reference[7:])


def main():
    archive_path, storage_path = map(Path, sys.argv[1:])
    storage_bytes = storage_path.read_bytes()
    storage = json.loads(storage_bytes)
    with tarfile.open(archive_path) as archive:
        index = json.load(archive.extractfile('index.json'))
        require(len(index['manifests']) == 1, 'expected one archive manifest')
        source_digest = index['manifests'][0]['digest']
        source_bytes = blob(archive, source_digest).read()
        require(digest(source_bytes) == source_digest, 'archive manifest digest mismatch')
        source = json.loads(source_bytes)
        require({k: v for k, v in source.items() if k != 'layers'} ==
                {k: v for k, v in storage.items() if k != 'layers'}, 'manifest metadata or configuration differs')
        config_digest = source['config']['digest']
        config_bytes = blob(archive, config_digest).read()
        require(digest(config_bytes) == config_digest, 'archive configuration digest mismatch')
        diff_ids = json.loads(config_bytes)['rootfs']['diff_ids']
        require(len(source['layers']) == len(storage['layers']) == len(diff_ids), 'layer count differs')
        for number, (compressed, plain, diff_id) in enumerate(zip(source['layers'], storage['layers'], diff_ids)):
            require(compressed['mediaType'] == 'application/vnd.oci.image.layer.v1.tar+gzip'
                    and plain['mediaType'] == 'application/vnd.oci.image.layer.v1.tar', 'unexpected layer encoding')
            require(plain['digest'] == diff_id, f'storage layer {number} differs from configuration')
            compressed_hash, plain_hash = hashlib.sha256(), hashlib.sha256()
            inflater = zlib.decompressobj(16 + zlib.MAX_WBITS)
            compressed_size = plain_size = 0
            with blob(archive, compressed['digest']) as stream:
                while chunk := stream.read(1024 * 1024):
                    compressed_hash.update(chunk)
                    compressed_size += len(chunk)
                    while chunk:
                        before = len(chunk)
                        decoded = inflater.decompress(chunk, 1024 * 1024)
                        plain_hash.update(decoded)
                        plain_size += len(decoded)
                        require(plain_size <= plain['size'], f'layer {number} exceeds declared size')
                        chunk = inflater.unconsumed_tail
                        require(decoded or len(chunk) < before, f'decompression made no progress in layer {number}')
                require(inflater.eof and not inflater.unused_data, f'invalid gzip stream in layer {number}')
            require('sha256:' + compressed_hash.hexdigest() == compressed['digest']
                    and compressed_size == compressed['size'], f'compressed layer {number} mismatch')
            require('sha256:' + plain_hash.hexdigest() == diff_id and plain_size == plain['size'],
                    f'uncompressed layer {number} mismatch')
    print(json.dumps({'archive_manifest': source_digest, 'storage_manifest': digest(storage_bytes),
                      'shared_config': config_digest, 'verified_layers': len(diff_ids),
                      'result': 'all compressed and uncompressed layer digests and sizes match'}, indent=2))


if __name__ == '__main__':
    main()
