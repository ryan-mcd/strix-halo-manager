#!/usr/bin/env python3
"""Exercise the promotion gate with deliberately synthetic reports."""
import json
from pathlib import Path
import tempfile
import unittest

from verify_qualification import ADAPTERS, BASELINE, CHECKS, EXERCISE, MEASUREMENTS, verify

COMMIT = 'a' * 40
DIGEST = 'sha256:' + 'b' * 64


class QualificationTest(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.directory = Path(scratch.name)
        identity = {'commit': COMMIT, 'image_digest': DIGEST, 'gfx_target': 'gfx1151', 'selinux': 'Enforcing'}
        self.report = {'schema': 1, **identity, 'baseline': 'baseline.json',
                       'profiles': {}, 'checks': {}, 'resources': {}}
        self.write('baseline.json', {**identity, 'verified': sorted(BASELINE)})
        self.write('check-evidence.json', {'fixture': 'synthetic'})
        for check in CHECKS:
            self.report['checks'][check] = {'passed': True, 'evidence': ['check-evidence.json']}
        for name, boot, timestamp in [
            ('reboot-before.json', '11111111-1111-1111-1111-111111111111', '2026-01-01T01:00:00+00:00'),
            ('reboot-after.json', '22222222-2222-2222-2222-222222222222', '2026-01-01T01:05:00+00:00'),
        ]:
            self.write(name, {'boot_id':boot, 'baseline':{**identity, 'verified':sorted(BASELINE),
                                                           'alias':'sample', 'time_utc':timestamp,
                                                           'active_profile':{'alias':'sample', 'id':'profile',
                                                                             'model':{'id':'model','revision':'d'*64},
                                                                             'runtime':{'id':'runtime','revision':'e'*64}}}})
        self.report['checks']['host_reboot']['evidence'] = ['reboot-before.json', 'reboot-after.json']
        for adapter in ADAPTERS:
            name = f'{adapter}.json'
            image = f'registry.invalid/fixtures/{adapter}@{DIGEST}'
            self.write(name, {**identity, 'verified': sorted(BASELINE | EXERCISE), 'profile': {
                'profile': 'sample', 'adapter': adapter, 'runtime_image': image,
                'jobs': {'import': 1, 'stage': 2, 'activate': 3, 'benchmark': 4},
                'benchmark': {'profile': 'sample', 'runtime_image': image, 'simulated': False,
                              'workload': 'llama-chat-v1' if adapter == 'ai_box_gguf_v1' else 'openai-chat-v1',
                              'model_revision': 'sample@' + 'd' * 64, 'tokenizer': 'example',
                              'warm': True, 'context': 2048, 'concurrency': 1, 'elapsed_ms': 5,
                              'ttft_ms': 1, 'output_tokens': 2, 'artifact_digests': ['c' * 64],
                              'timestamp': 1767225600, 'prompt_tokens': 8,
                              'prefill_tokens_per_second': None, 'decode_tokens_per_second': None,
                              'runtime_memory_bytes': None, 'avg_soc_watts': None, 'energy': None},
            }})
            self.report['profiles'][adapter] = name
        for scenario in MEASUREMENTS:
            name = f'{scenario}.json'
            self.write(name, {'scenario': scenario, 'elapsed_s': 600, 'samples': 601,
                              'max_sample_gap_s': 1,
                              'process_count': 2, 'rss_peak_mib': 25, 'one_cpu_mean_percent': 0.7,
                              'one_cpu_peak_sample_percent': 2})
            self.report['resources'][scenario] = {'file': name}

    def write(self, name, content):
        (self.directory / name).write_text(json.dumps(content))

    def check(self, rejection=None):
        self.write('report.json', self.report)
        if rejection:
            with self.assertRaisesRegex(ValueError, rejection):
                verify(self.directory, COMMIT, DIGEST)
        else:
            verify(self.directory, COMMIT, DIGEST)

    def test_exact_hardware_record_required(self):
        self.check()
        self.report['image_digest'] = 'sha256:' + 'c' * 64
        self.check('exact commit and image digest')

    def test_reject_demo_benchmark_and_missing_adapter(self):
        name = self.report['profiles']['strata_hip_v1']
        data = json.loads((self.directory / name).read_text())
        data['profile']['benchmark']['simulated'] = True
        self.write(name, data)
        self.check('real benchmark')
        del self.report['profiles']['strata_hip_v1']
        self.check('all three')

    def test_reject_unresolved_case_and_escaping_evidence(self):
        self.report['checks']['host_reboot']['passed'] = False
        self.check('passing evidence for host_reboot')
        self.report['checks']['host_reboot'] = {'passed': True, 'evidence': ['../outside.json']}
        self.check('file in the report directory')

    def test_reject_incomparable_benchmark(self):
        name = self.report['profiles']['vllm_rocm_v1']
        original = (self.directory / name).read_text()
        for field, value, error in [('warm', False, 'fixed warm workload'), ('workload', 'fixture-power-v1', 'workload'),
                                    ('concurrency', True, 'workload'), ('tokenizer', '', 'model or context'),
                                    ('model_revision', 'floating', 'model or context'), ('output_tokens', 101, 'real benchmark'),
                                    ('elapsed_ms', 0.5, 'latency')]:
            with self.subTest(field=field):
                data = json.loads(original)
                data['profile']['benchmark'][field] = value
                self.write(name, data)
                self.check(error)

    def test_idle_budget_duration_and_follow_up(self):
        name = self.report['resources']['idle_viewer']['file']
        data = json.loads((self.directory / name).read_text())
        data['elapsed_s'] = 599
        self.write(name, data)
        self.check('ten minutes')
        data.update(elapsed_s=600, one_cpu_mean_percent=1.2)
        self.write(name, data)
        self.check('budget overrun')
        self.report['resources']['idle_viewer'].update(cause='example cause', follow_up='issue 1')
        self.check()

    def test_benchmark_observations_and_energy_are_not_silently_omitted(self):
        name = self.report['profiles']['ai_box_gguf_v1']
        original = json.loads((self.directory / name).read_text())
        benchmark = original['profile']['benchmark']
        benchmark.update(elapsed_ms=10000, output_tokens=100, avg_soc_watts=50,
                         energy={'joules': 500, 'watt_hours': 500 / 3600,
                                 'joules_per_output_token': 5, 'coverage': 1})
        self.write(name, original)
        self.check()
        for field, value, error in [
            ('prompt_tokens', 9999, 'prompt length'),
            ('decode_tokens_per_second', -1, 'decode_tokens_per_second'),
            ('runtime_memory_bytes', True, 'memory'),
            ('avg_soc_watts', 51, 'average SoC power'),
            ('energy', {'joules': 500, 'watt_hours': 1, 'coverage': 1,
                        'joules_per_output_token': 5}, 'energy or coverage'),
            ('energy', {'joules': 500, 'watt_hours': 500 / 3600, 'coverage': 0.5,
                        'joules_per_output_token': 5}, 'energy per token'),
        ]:
            with self.subTest(field=field, value=value):
                data = json.loads(json.dumps(original))
                data['profile']['benchmark'][field] = value
                self.write(name, data)
                self.check(error)
        del original['profile']['benchmark']['energy']
        self.write(name, original)
        self.check('explicitly include unavailable values')

    def test_resource_measurement_needs_live_processes(self):
        name = self.report['resources']['import']['file']
        data = json.loads((self.directory / name).read_text())
        data['rss_peak_mib'] = 0
        self.write(name, data)
        self.check('empty process RSS')

    def test_idle_measurement_rejects_missing_or_sparse_sampling(self):
        name = self.report['resources']['idle_closed']['file']
        original = json.loads((self.directory / name).read_text())
        for update in ({'max_sample_gap_s': None}, {'max_sample_gap_s': 5.1},
                       {'samples': 2, 'max_sample_gap_s': 1}):
            with self.subTest(update=update):
                self.write(name, {**original, **update})
                self.check('samples no more than five seconds apart')

    def test_state_storage_limit_requires_evidence(self):
        self.report['checks']['console_state_storage_limit'] = {'passed': False, 'evidence': []}
        self.check('passing evidence for console_state_storage_limit')

    def test_reboot_requires_changed_boot_and_matching_candidate(self):
        path = self.directory / 'reboot-after.json'
        original = json.loads(path.read_text())
        data = json.loads(path.read_text())
        data['boot_id'] = '11111111-1111-1111-1111-111111111111'
        self.write(path.name, data)
        self.check('different boot IDs')
        data = original
        data['baseline']['image_digest'] = 'sha256:' + 'c' * 64
        self.write(path.name, data)
        self.check('exact commit and image digest')
        data['baseline']['image_digest'] = DIGEST
        data['baseline']['active_profile']['model']['revision'] = 'f' * 64
        self.write(path.name, data)
        self.check('same serving profile')


if __name__ == '__main__':
    unittest.main()
