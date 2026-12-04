#!/usr/bin/env python3
"""Exercise the host benchmark adapter against the disposable vLLM server."""
import importlib.util
import json
from pathlib import Path
import re
import sys
from unittest.mock import patch

host, port, output = Path(sys.argv[1]), int(sys.argv[2]), Path(sys.argv[3])
spec = importlib.util.spec_from_file_location('strix_test_service', host / 'system_files/usr/share/ai-box/service.py')
bridge = importlib.util.module_from_spec(spec)
spec.loader.exec_module(bridge)
device = Path('/sys/class/drm/renderD128/device').resolve(strict=True)
pci = device.name
assert re.fullmatch(r'[0-9a-f]{4}:[0-9a-f]{2}:[0-9a-f]{2}\.[0-7]', pci)
config = {'adapter': 'vllm_rocm_v1', 'port': port, 'model_alias': 'strix-diagnostic'}
with patch.object(bridge.runtime, 'validated', side_effect=lambda candidate: candidate), \
     patch.object(bridge, 'console_observe', return_value={'config': config}), \
     patch.object(bridge, 'console_backend_key', return_value='strix-diagnostic-only'):
    metrics = bridge.console_metrics(config)
    benchmark = bridge.console_benchmark({'config': config, 'pci': pci})
assert benchmark['output_tokens'] and benchmark['ttft_ms'] and benchmark['elapsed_ms']
output.write_text(json.dumps({'scope': 'isolated vLLM with fixture observation; SELinux labeling disabled',
                              'pci': pci, 'metrics_before': metrics, 'benchmark': benchmark}, indent=2) + '\n')
print('PASS: production vLLM benchmark adapter against the isolated GPU runtime')
