#!/usr/bin/env python3
"""Exercise ROCm manifest validation, artifact publication and launch rendering on software fixtures."""
from collections import namedtuple
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import sys
import tempfile
from unittest.mock import patch

checkout = Path(sys.argv[1])
service = checkout / 'system_files/usr/share/ai-box/service.py'
spec = importlib.util.spec_from_file_location('patched_service', service)
bridge = importlib.util.module_from_spec(spec)
spec.loader.exec_module(bridge)
adapter = bridge.runtime.runtime_adapter()


def reject(callback, expected):
    try:
        callback()
    except ValueError as error:
        assert expected in str(error), (expected, str(error))
    else:
        raise AssertionError(f'Expected rejection for {expected}')


def model(home, name, backend, files, weights):
    result = {'adapter': backend, 'image': adapter.IMAGES[backend] + '@sha256:' + '3' * 64,
              'model_dir': str(home / '.local/share/ai-box/models' / name),
              'model_file': weights, 'port': 8080, 'context': 4096, 'memory_gib': 16, 'reserve_gib': 8,
              'parallel': 1, 'render_device': '/dev/dri/renderD128', 'model_alias': name,
              'model_files': {name: hashlib.sha256(data).hexdigest() for name, data in files.items()},
              'model_sizes': {name: len(data) for name, data in files.items()},
              'model_roles': {name: 'weights' if name == weights else 'config' for name in files}}
    if backend == adapter.VLLM:
        result['gpu_memory_percent'] = 65
    return result


def write_files(root, files):
    for name, data in files.items():
        path = root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data)


with tempfile.TemporaryDirectory(prefix='strix-rocm-fixture-') as directory:
    home = Path(directory).resolve()
    contents = {'weights.gguf': b'weight bytes', 'draft.gguf': b'draft bytes',
                'vision/projector.gguf': b'projector bytes'}
    gguf = {'image': bridge.REPOSITORY + '@sha256:' + '2' * 64,
            'model_dir': str(home / '.local/share/ai-box/models/sidecar-fixture'),
            'model_file': 'weights.gguf', 'draft_file': 'draft.gguf', 'vision_file': 'vision/projector.gguf',
            'model_files': {name: hashlib.sha256(data).hexdigest() for name, data in contents.items()},
            'model_sizes': {name: len(data) for name, data in contents.items()},
            'port': 8080, 'context': 4096, 'memory_gib': 16, 'reserve_gib': 8,
            'render_device': '/dev/dri/renderD128', 'model_alias': 'sidecar-fixture'}
    with patch.object(Path, 'home', return_value=home):
        path = Path(gguf['model_dir'])
        write_files(path, contents)
        assert bridge.console_import({'config': gguf, 'model': None, 'bytes': sum(map(len, contents.values()))})['verified']
        unit = bridge.runtime.render(gguf, home)
        assert '--spec-type draft-simple --model-draft /models/draft.gguf' in unit
        assert '--mmproj /models/vision/projector.gguf' in unit
        reject(lambda: bridge.runtime.validated({**gguf, 'draft_file': '../draft.gguf'}), 'distinct')
        reject(lambda: bridge.runtime.validated({**gguf, 'draft_file': 'weights.gguf'}), 'distinct')
        reject(lambda: bridge.console_import({'config': gguf, 'model': None, 'bytes': 1}), 'byte count')
        (path / 'draft.gguf').write_bytes(contents['draft.gguf'] + b'X')
        reject(lambda: bridge.console_verify(gguf), 'byte count')
    blobs = {'config.json':b'{"model_type":"llama"}', 'tokenizer_config.json':b'{}',
             'tokenizer.json':b'{}', 'model.safetensors':b'fixture'}
    vllm = model(home, 'vllm-fixture', adapter.VLLM, blobs, 'model.safetensors')
    local_vllm = {**vllm, 'image': adapter.LOCAL_VLLM + '@sha256:' + '1' * 64}
    with patch.object(Path, 'home', return_value=home):
        assert adapter.validate(local_vllm) == local_vllm
        reject(lambda: adapter.validate({**local_vllm, 'image': adapter.LOCAL_VLLM + ':stable'}),
               'immutable digest')
    digest = local_vllm['image'].split('@')[1]
    reply = namedtuple('ImageResult', 'stdout')(digest + '\n')
    with patch.object(bridge.runtime, 'run', return_value=reply) as run:
        bridge.runtime.acquire_runtime_image(local_vllm, timeout=60)
        run.assert_called_once_with(['podman', 'image', 'inspect', '--format', '{{.Digest}}',
                                     local_vllm['image']], capture_output=True, timeout=60)
        run.return_value = reply._replace(stdout='sha256:' + '2' * 64)
        reject(lambda: bridge.runtime.acquire_runtime_image(local_vllm), 'does not match')
    with patch.object(bridge.runtime, 'run') as run:
        bridge.runtime.acquire_runtime_image(vllm)
        run.assert_called_once_with(['podman', 'pull', vllm['image']])
    target = Path(vllm['model_dir'])
    select = {'repo':'Fixture/Fixture', 'revision':'a'*40, 'first':'model.safetensors'}

    def downloader(cmd, **kwargs):
        request = json.loads(kwargs['input'])
        assert set(request['files']) == blobs.keys() and request['revision'] == select['revision']
        write_files(Path(request['directory']), blobs)
        return namedtuple('Result', 'returncode')(0)

    metadata = {'sha':select['revision'], 'siblings':[
        {'rfilename':name,'size':len(data)} for name, data in blobs.items()]}
    with patch.object(Path,'home',return_value=home):
        assert bridge.runtime.validated(vllm) == vllm
        with patch.object(bridge, 'hub_metadata', return_value=metadata), patch.object(bridge.subprocess, 'run', side_effect=downloader) as called:
            assert bridge.console_import({'config':vllm,'model':select,'bytes':sum(map(len,blobs.values()))})['verified']
            assert bridge.console_import({'config':vllm,'model':select,'bytes':sum(map(len,blobs.values()))})['verified']
            assert called.call_count == 1
        assert all((target / name).read_bytes() == data for name,data in blobs.items())

        alternate = model(home, 'vllm-interrupted', adapter.VLLM, blobs, 'model.safetensors')
        alternate_path = Path(alternate['model_dir'])
        import_args = {'config':alternate,'model':select,'bytes':sum(map(len,blobs.values()))}
        disk = namedtuple('Disk', 'free')(0)
        with patch.object(bridge, 'hub_metadata', return_value=metadata), patch.object(bridge.shutil, 'disk_usage', return_value=disk):
            reject(lambda: bridge.console_import(import_args), 'Insufficient storage')
        assert not alternate_path.exists()

        def interrupted(_cmd, **kwargs):
            staging = Path(json.loads(kwargs['input'])['directory'])
            (staging / 'model.safetensors').write_bytes(b'partial')
            return namedtuple('Result', 'returncode')(1)

        def retry(cmd, **kwargs):
            staging = Path(json.loads(kwargs['input'])['directory'])
            assert (staging / 'model.safetensors').read_bytes() == b'partial'
            return downloader(cmd, **kwargs)

        with patch.object(bridge, 'hub_metadata', return_value=metadata), patch.object(bridge.subprocess, 'run', side_effect=interrupted):
            reject(lambda: bridge.console_import(import_args), 'Snapshot download failed')
        assert not alternate_path.exists() and (target / 'model.safetensors').read_bytes() == blobs['model.safetensors']
        with patch.object(bridge, 'hub_metadata', return_value=metadata), patch.object(bridge.subprocess, 'run', side_effect=retry):
            assert bridge.console_import(import_args)['verified']
        assert (alternate_path / 'model.safetensors').read_bytes() == blobs['model.safetensors']

        (target / 'unknown.py').write_text('fixture data')
        reject(lambda: bridge.runtime.verify_model_files(vllm), 'Unexpected file')
        (target / 'unknown.py').unlink()
        outside = home / 'elsewhere'
        outside.write_bytes(blobs['tokenizer.json'])
        (target / 'tokenizer.json').unlink()
        (target / 'tokenizer.json').symlink_to(outside)
        reject(lambda: bridge.console_verify(vllm), 'without symlinks')

        malicious = {**blobs, 'config.json':b'{"auto_map":{"AutoModel":"outside"}}'}
        path = model(home, 'unsafe-vllm', adapter.VLLM, malicious, 'model.safetensors')
        write_files(Path(path['model_dir']), malicious)
        reject(lambda: bridge.runtime.verify_model_files(path), 'unsupported or remote code')

        raw = {name:b'fixture' for name in adapter.STRATA_REQUIRED}
        raw.update({'draft/index.txt':b'fixture','draft/experts.bin':b'fixture'})
        strata = model(home, 'strata-fixture', adapter.STRATA, raw, 'pack/experts.bin')
        strata['model_roles'].update({'draft/index.txt':'draft','draft/experts.bin':'draft'})
        write_files(Path(strata['model_dir']), raw)
        assert bridge.console_import({'config':strata,'model':None,'bytes':sum(map(len,raw.values()))})['verified']
        run = adapter.strata_spec(strata)
        assert run['model_name'] == strata['model_alias'] and run['tokenizer'] == '/models/pack/tokenizer'
        assert run['args'][run['args'].index('--mtp')+1] == '/models/draft'
        assert run['drafting'] == 'mtp' and run['max_queue'] == 16
        for config in (vllm, strata):
            quadlet = bridge.runtime.render(config,home)
            assert all(line in quadlet for line in ('SecurityLabelType=strix_rocm.process','User=%U:%G','AddDevice=/dev/kfd','GroupAdd=keep-groups',
                      'ReadOnly=true','NoNewPrivileges=true','DropCapability=all',
                      'PublishPort=127.0.0.1:8080:8080', ':/models:ro,Z', 'HF_HUB_OFFLINE=1'))
            assert config['model_alias'] in quadlet or config is strata
            assert 'bash' not in quadlet
            visibility = 'HIP_VISIBLE_DEVICES=0' if config is vllm else 'ROCR_VISIBLE_DEVICES=0'
            assert visibility in quadlet
        reject(lambda: bridge.runtime.validated({**strata,'image':'localhost/unknown@sha256:'+'3'*64}), 'approved adapter repository')
        reject(lambda: bridge.runtime.validated({**vllm,'parallel':64}), 'out of bounds')

print('PASS: verified GGUF sidecars, both ROCm manifests, immutable local image lookup, vLLM snapshot publication and retry after insufficient storage or interruption, artifact reuse, remote-code controls, Strata offline bundle and Quadlets')
