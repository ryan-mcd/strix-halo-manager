#!/usr/bin/env python3
"""Exercise reboot evidence collection without restarting the test machine."""
import json
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

import qualify_reboot
from qualify_hardware import has_completion

COMMIT = 'a' * 40
DIGEST = 'sha256:' + 'b' * 64
BOOT_ONE = '11111111-1111-1111-1111-111111111111'
BOOT_TWO = '22222222-2222-2222-2222-222222222222'


class RebootEvidenceTest(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)

    def run_phase(self, phase, boot, alias='local-model'):
        record = {'boot_id':boot, 'baseline':{'commit':COMMIT, 'image_digest':DIGEST, 'alias':alias,
                                              'active_profile':{'alias':alias, 'id':'profile'}}}
        with patch.object(sys, 'argv', ['qualify_reboot.py', phase, COMMIT, str(self.root)]), \
             patch.dict(os.environ, {'STRIX_QUALIFIED_DIGEST':DIGEST}), \
             patch.object(qualify_reboot, 'boot_id', return_value=boot), \
             patch.object(qualify_reboot, 'baseline', return_value=record):
            qualify_reboot.main()

    def test_requires_new_boot_and_same_alias(self):
        self.run_phase('before', BOOT_ONE)
        with self.assertRaisesRegex(ValueError, 'has not rebooted'):
            self.run_phase('after', BOOT_ONE)
        with self.assertRaisesRegex(ValueError, 'alias differs'):
            self.run_phase('after', BOOT_TWO, 'other-model')
        self.run_phase('after', BOOT_TWO)
        after = json.loads((self.root / 'reboot-after.json').read_text())
        self.assertEqual(after['boot_id'], BOOT_TWO)
        with self.assertRaisesRegex(ValueError, 'already exists'):
            self.run_phase('after', BOOT_TWO)

    def test_candidate_must_match(self):
        self.run_phase('before', BOOT_ONE)
        path = self.root / 'reboot-before.json'
        record = json.loads(path.read_text())
        record['baseline']['image_digest'] = 'sha256:' + 'c' * 64
        path.write_text(json.dumps(record))
        with self.assertRaisesRegex(ValueError, 'different candidate'):
            self.run_phase('after', BOOT_TWO)

    def test_gateway_response_needs_completion_text(self):
        self.assertTrue(has_completion({'choices':[{'message':{'content':'OK'}}]}))
        for response in ({}, {'choices':[]}, {'choices':[{}]}, {'choices':[None]},
                         {'choices':[{'message':{'content':'  '}}]},
                         {'choices':[{'message':{'content':None}}]}):
            with self.subTest(response=response):
                self.assertFalse(has_completion(response))


if __name__ == '__main__':
    unittest.main()
