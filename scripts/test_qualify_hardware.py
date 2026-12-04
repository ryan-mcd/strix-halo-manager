#!/usr/bin/env python3
"""Reject deployments that weaken the qualification container boundary."""
import copy
from pathlib import Path
import socket
import tempfile
import unittest

from qualify_hardware import checked_container_identity


class ContainerBoundaryTest(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        root = Path(scratch.name)
        self.runtime, self.home = root / 'runtime', root / 'home'
        self.broker = self.runtime / 'strix-host'
        self.broker.mkdir(parents=True)
        self.catalog = self.home / '.config/strix-manager/catalog.json'
        self.catalog.parent.mkdir(parents=True)
        self.catalog.write_text('{}')
        self.socket = socket.socket(socket.AF_UNIX)
        self.addCleanup(self.socket.close)
        self.socket.bind(str(self.broker / 'control.sock'))
        self.container = {
            'ImageDigest': 'sha256:' + 'a' * 64,
            'Config': {'User': '65532:65532'},
            'HostConfig': {'ReadonlyRootfs': True, 'Privileged': False, 'Devices': [],
                           'SecurityOpt': ['no-new-privileges'],
                           'PortBindings': {'8090/tcp': [{'HostIp': '127.0.0.1', 'HostPort': '8090'}]}},
            'EffectiveCaps': [], 'ProcessLabel': 'container_t',
            'Mounts': [
                {'Destination': '/state', 'Source': str(root / 'state'), 'RW': True},
                {'Destination': '/host', 'Source': str(self.broker), 'RW': False},
                {'Destination': '/catalog.json', 'Source': str(self.catalog), 'RW': False},
                {'Destination': '/run/secrets/strix-viewer', 'Source': str(root / 'secret'), 'RW': False},
            ],
        }

    def check(self, container=None):
        return checked_container_identity(container or self.container, self.runtime, self.home)

    def test_expected_mounts_and_security_options(self):
        self.assertEqual(self.check(), self.container['ImageDigest'])
        self.container['HostConfig']['SecurityOpt'] = ['no-new-privileges=true']
        self.assertEqual(self.check(), self.container['ImageDigest'])

    def test_reject_false_or_missing_no_new_privileges(self):
        for options in (['no-new-privileges=false'], ['no-new-privileges', 'no-new-privileges=false'], []):
            with self.subTest(options=options):
                self.container['HostConfig']['SecurityOpt'] = options
                with self.assertRaises(AssertionError):
                    self.check()

    def test_reject_broad_host_mount_and_extra_broker_files(self):
        changed = copy.deepcopy(self.container)
        changed['Mounts'][1]['Source'] = str(self.home)
        with self.assertRaises(AssertionError):
            self.check(changed)
        (self.broker / 'extra').write_text('fixture')
        with self.assertRaises(AssertionError):
            self.check()

    def test_reject_duplicate_mount_destination(self):
        self.container['Mounts'].append(copy.deepcopy(self.container['Mounts'][1]))
        with self.assertRaises(AssertionError):
            self.check()


if __name__ == '__main__':
    unittest.main()
