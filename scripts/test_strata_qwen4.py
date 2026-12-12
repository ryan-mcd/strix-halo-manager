#!/usr/bin/env python3
"""Check publish and failure behavior without downloading model weights."""

import hashlib
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

from strata_qwen4 import ALIAS, MODEL, approval, prepare


class PrepareTests(unittest.TestCase):
    def setUp(self):
        self.work = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.prepared = self.work / 'data'
        self.bundle = self.work / 'bundle'
        self.image = 'localhost/strata@sha256:' + 'a' * 64
        self.plan = approval(self.image)
        self.inputs = {
            'dense.gguf': self.prepared / 'models' / MODEL / 'trunk40-UD-Q8_K_XL.gguf',
            'pack/tokenizer/tokenizer.json': self.prepared / 'packs' / ALIAS / 'tokenizer/tokenizer.json',
            'draft/experts.bin': self.prepared / 'models' / MODEL / 'mtp-rt/experts.bin',
        }
        self.plan['model']['files'] = []
        for name, path in self.inputs.items():
            payload = name.encode()
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(payload)
            self.plan['model']['files'].append({
                'path': name, 'bytes': len(payload), 'digest': hashlib.sha256(payload).hexdigest(),
            })

    def test_publish_consistent_bundle(self):
        prepare(self.plan, self.prepared, self.bundle)
        ref = self.plan['model']['reference']
        offline = self.bundle / 'offline' / ref['id'] / ref['revision']
        for name in self.inputs:
            self.assertEqual((offline / name).read_bytes(), name.encode())
        self.assertEqual(json.loads((self.bundle / 'approval.json').read_text()), {'plans': [self.plan]})
        catalog = json.loads((self.bundle / 'catalog.json').read_text())
        self.assertEqual(catalog, {'models': [self.plan['model']], 'runtimes': [self.plan['runtime']]})
        self.assertEqual(json.loads((self.bundle / 'profile.json').read_text()), self.plan['profile'])
        with self.assertRaises(FileExistsError):
            prepare(self.plan, self.prepared, self.bundle)

    def test_same_length_corruption_leaves_no_output(self):
        self.inputs['draft/experts.bin'].write_bytes(b'x' * len('draft/experts.bin'))
        with self.assertRaisesRegex(ValueError, 'SHA-256 for draft/experts.bin'):
            prepare(self.plan, self.prepared, self.bundle)
        self.assertFalse(self.bundle.exists())
        self.assertEqual(list(self.work.iterdir()), [self.prepared])

    def test_reject_moving_image_tag(self):
        with self.assertRaisesRegex(ValueError, 'pinned'):
            approval('localhost/strata:test')

    def test_configure_both_platforms_without_mutating_the_inputs(self):
        backend = {'plans': [], 'gpu': {'kind': 'direct'}, 'workload': {}, 'import': {}}
        catalog = {'models': [], 'runtimes': []}
        inputs = {'backend': backend, 'catalog': catalog, 'approval': {'plans': [self.plan]}}
        arguments = []
        for name, document in inputs.items():
            path = self.work / (name + '.json')
            path.write_text(json.dumps(document))
            arguments.extend(['--' + name, str(path)])
        command = [sys.executable, str(Path(__file__).with_name('configure-runtime.py'))]
        for platform in ('podman', 'kubernetes'):
            output = self.work / platform
            subprocess.run([*command, platform, *arguments, '--output', output], check=True,
                           capture_output=True, text=True)
            result = json.loads((output / 'backend.json').read_text())
            self.assertEqual(result['plans'], [self.plan])
            self.assertEqual({key: value for key, value in result.items() if key != 'plans'},
                             {key: value for key, value in backend.items() if key != 'plans'})
            if platform == 'kubernetes':
                self.assertEqual(result['plans'], json.loads((output / 'guard.json').read_text())['plans'])
                self.assertEqual(result['plans'], json.loads((output / 'approval.json').read_text())['plans'])
        for name, document in inputs.items():
            self.assertEqual(json.loads((self.work / (name + '.json')).read_text()), document)

    def test_configure_accepts_equivalent_model_from_browser_export(self):
        configured = {**self.plan, 'model': dict(self.plan['model'])}
        configured['model'].pop('estimated_kv_bytes_per_token', None)
        configured['model'].pop('compatibility', None)
        exported = {**configured, 'model': {**configured['model'],
                    'estimated_kv_bytes_per_token': None, 'compatibility': []}}
        documents = {'backend': {'plans': [configured]},
                     'catalog': {'models': [configured['model']], 'runtimes': [configured['runtime']]},
                     'approval': {'plans': [exported]}}
        command = [sys.executable, str(Path(__file__).with_name('configure-runtime.py')), 'podman']
        for name, document in documents.items():
            path = self.work / (name + '.json')
            path.write_text(json.dumps(document))
            command.extend(['--' + name, str(path)])
        output = self.work / 'merged'
        subprocess.run([*command, '--output', output], check=True, capture_output=True, text=True)
        result = json.loads((output / 'catalog.json').read_text())
        self.assertEqual(result['models'], [configured['model']])
        self.assertEqual(result['tuning_profiles'], [configured['profile']])


if __name__ == '__main__':
    unittest.main()
