#!/usr/bin/env python3
"""Download the exact public vLLM example into a disposable serving-account store."""
import importlib.util
import json
import os
from pathlib import Path
import sys
from unittest.mock import patch

checkout, approvals = map(Path, sys.argv[1:])
assert os.geteuid() != 0, 'run as a disposable unprivileged serving account'
os.umask(0o077)
home = Path.home()
home.mkdir(mode=0o700, parents=True, exist_ok=True)
source = checkout / 'system_files/usr/share/ai-box/service.py'
spec = importlib.util.spec_from_file_location('fixture_service', source)
bridge = importlib.util.module_from_spec(spec)
spec.loader.exec_module(bridge)
host = json.loads(approvals.read_text())
sample = next(item for item in host['approved'] if item['runtime']['adapter'] == 'vllm_rocm_v1')
model, profile, runtime = (sample[name] for name in ('model','profile','runtime'))
files = model['files']
target = home / '.local/share/ai-box/models/vllm-example'
assert not target.exists()
selection = model['source']
cfg = {'adapter':runtime['adapter'], 'image':runtime['image'], 'model_dir':str(target),
       'model_file':selection['first'], 'model_files':{f['path']:f['digest'] for f in files},
       'model_roles':{f['path']:f['role'] for f in files}, 'model_sizes':{f['path']:f['bytes'] for f in files},
       'port':8080, 'model_alias':profile['alias'], 'render_device':host['render_device'],
       'reserve_gib':host['reserve_gib'], **profile['settings']}
args = {'model':{'repo':selection['repo'],'revision':selection['commit'],'first':selection['first']},
        'config': cfg, 'bytes':sum(f['bytes'] for f in files)}
assert bridge.console_import(args)['verified']
assert {path.name for path in target.iterdir()} == {f['path'] for f in files}
bridge.console_verify(cfg)
with patch.object(bridge, 'hub_metadata', side_effect=AssertionError):
    assert bridge.console_import(args)['verified']
print(f"PASS: downloaded and verified {len(files)} pinned files ({args['bytes']} bytes) and reused the published snapshot offline")
