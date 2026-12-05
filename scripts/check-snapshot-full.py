#!/usr/bin/env python3
"""Exercise real Hub client retry and host publication on bounded scratch storage."""
from collections import namedtuple
import hashlib
import importlib.util
import io
import json
import os
import platform
from pathlib import Path
import sys
from unittest.mock import patch

sys.path.insert(0, '/fixture-site')
sys.path.insert(0, '/fixture-native')
import httpx2
import huggingface_hub

HOST = Path('/host-source')
HOME = Path('/scratch/home')
EVIDENCE = Path('/evidence')
HOME.mkdir(parents=True)
EVIDENCE.mkdir(parents=True, exist_ok=True)
os.umask(0o077)
source = HOST / 'system_files/usr/share/ai-box/service.py'
spec = importlib.util.spec_from_file_location('fixture_host_service', source)
bridge = importlib.util.module_from_spec(spec)
spec.loader.exec_module(bridge)
spec = importlib.util.spec_from_file_location('fixture_hub_download', source.with_name('hub_download.py'))
downloader = importlib.util.module_from_spec(spec)
spec.loader.exec_module(downloader)

payload = bytes(range(256)) * (24 * 1024 * 1024 // 256)
blobs = {'config.json': b'{"model_type":"llama"}', 'tokenizer_config.json': b'{}',
         'tokenizer.json': b'{}', 'model.safetensors': payload}
revision = 'a' * 40
requests = []
fill_during_get = False
filler = HOME / 'competing-write'


def handler(request):
    global fill_during_get
    downloader.check_request(request)
    path = request.url.path
    if path == '/api/models/Fixture/Fixture/revision/' + revision:
        return httpx2.Response(200, json={'id': 'Fixture/Fixture', 'sha': revision,
                                         'siblings': [{'rfilename': name} for name in blobs]})
    if path == '/api/models/Fixture/Fixture/tree/' + revision:
        return httpx2.Response(200, json=[{'type': 'file', 'path': name, 'size': len(data),
                                          'oid': hashlib.sha1(data).hexdigest()} for name, data in blobs.items()])
    name = path.rsplit('/', 1)[-1]
    if not path.startswith('/Fixture/Fixture/resolve/' + revision + '/') or name not in blobs:
        raise RuntimeError(f'unexpected fixture URL: {request.method} {path}')
    content = blobs[name]
    digest = hashlib.sha256(content).hexdigest()
    headers = {'X-Repo-Commit': revision, 'ETag': '"' + digest + '"',
               'Content-Length': str(len(content)), 'Accept-Ranges': 'bytes'}
    if request.method == 'HEAD':
        return httpx2.Response(200, headers=headers)
    if request.method != 'GET':
        raise RuntimeError(f'unexpected fixture method: {request.method}')
    start = int(request.headers.get('range', 'bytes=0-').split('=')[1].split('-')[0])
    requests.append({'file': name, 'range_start': start})
    if fill_during_get and name == 'model.safetensors':
        fill_during_get = False
        free = os.statvfs(HOME).f_bavail * os.statvfs(HOME).f_frsize
        to_write = max(0, free - 12 * 1024 * 1024)
        with filler.open('wb') as output:
            block = b'x' * (1024 * 1024)
            while to_write:
                chunk = min(to_write, len(block))
                output.write(block[:chunk])
                to_write -= chunk
    headers['Content-Length'] = str(len(content) - start)
    if start:
        headers['Content-Range'] = f'bytes {start}-{len(content)-1}/{len(content)}'
    return httpx2.Response(206 if start else 200, headers=headers, content=content[start:])


def fixture_client():
    return httpx2.Client(transport=httpx2.MockTransport(handler), follow_redirects=True,
                         trust_env=False, event_hooks={'request': [downloader.check_request]})


result = namedtuple('Result', 'returncode')
failures = []


def run_hub(_command, **kwargs):
    assert kwargs['input']
    try:
        with patch.object(downloader, 'client', side_effect=fixture_client), \
             patch.object(sys, 'stdin', io.StringIO(kwargs['input'])):
            downloader.main()
    except OSError as error:
        failures.append({'errno': error.errno, 'message': str(error)})
        return result(1)
    return result(0)


def config(name):
    adapter = bridge.runtime.runtime_adapter()
    return {'adapter': adapter.VLLM, 'image': adapter.IMAGES[adapter.VLLM] + '@sha256:' + '1' * 64,
            'model_dir': str(HOME / '.local/share/ai-box/models' / name), 'model_file': 'model.safetensors',
            'model_files': {name: hashlib.sha256(data).hexdigest() for name, data in blobs.items()},
            'model_sizes': {name: len(data) for name, data in blobs.items()},
            'model_roles': {name: 'weights' if name == 'model.safetensors' else 'config' for name in blobs},
            'render_device': '/dev/dri/renderD128', 'port': 8080, 'context': 512,
            'memory_gib': 4, 'reserve_gib': 4, 'model_alias': name, 'parallel': 1, 'gpu_memory_percent': 5}


selection = {'repo': 'Fixture/Fixture', 'revision': revision, 'first': 'model.safetensors'}
metadata = {'sha': revision, 'siblings': [{'rfilename': name, 'size': len(data)} for name, data in blobs.items()]}
old, candidate = config('previous'), config('candidate')
byte_count = sum(map(len, blobs.values()))
with patch.object(Path, 'home', return_value=HOME), patch.object(bridge, 'hub_metadata', return_value=metadata), \
     patch.object(bridge.subprocess, 'run', side_effect=run_hub):
    assert bridge.console_import({'config': old, 'model': selection, 'bytes': byte_count})['verified']
    fill_during_get = True
    try:
        bridge.console_import({'config': candidate, 'model': selection, 'bytes': byte_count})
    except ValueError as error:
        assert 'Snapshot download failed' in str(error), str(error)
    else:
        raise AssertionError('full scratch filesystem did not reject the import')
    assert failures and failures[-1]['errno'] == 28, failures
    assert not Path(candidate['model_dir']).exists()
    bridge.console_verify(old)
    staging = HOME / '.local/share/ai-box/models/console-incoming' / hashlib.sha256(candidate['model_dir'].encode()).hexdigest()
    completed = {name for name in blobs if (staging / name).is_file()}
    assert completed, 'fixture did not retain any completed files'
    filler.unlink()
    before_retry = len(requests)
    assert bridge.console_import({'config': candidate, 'model': selection, 'bytes': byte_count})['verified']
    bridge.console_verify(candidate)
    retried = [entry for entry in requests[before_retry:] if entry['file'] == 'model.safetensors']
    assert retried and retried[0]['range_start'] == 0, retried
    assert not completed.intersection(entry['file'] for entry in requests[before_retry:])
    bridge.console_verify(old)
EVIDENCE.joinpath('snapshot-full.json').write_text(json.dumps({
    'scope': 'real pinned Hub client with synthetic HTTP transport and size-limited tmpfs',
    'hub_client_version': huggingface_hub.__version__, 'httpx2_version': httpx2.__version__,
    'fixture_python_version': platform.python_version(),
    'network': 'disabled', 'capacity_bytes': 620 * 1024 * 1024,
    'previous_artifact_verified_after_failure_and_retry': True,
    'failed_before_publication': True, 'failure': failures[-1],
    'retry_range_start_bytes': retried[0]['range_start'], 'completed_files_reused': sorted(completed),
    'candidate_verified_after_retry': True,
}, indent=2) + '\n')
print('PASS: ENOSPC kept the previous snapshot; retry restarted the incomplete file and verified publication')
