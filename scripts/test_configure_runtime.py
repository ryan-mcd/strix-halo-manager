import importlib.util
from copy import deepcopy
from pathlib import Path
import json
import subprocess
import sys
import unittest


spec = importlib.util.spec_from_file_location('configure_runtime', Path(__file__).with_name('configure-runtime.py'))
config = importlib.util.module_from_spec(spec)
spec.loader.exec_module(config)


def plan_from_examples(prefix=''):
    return {name: config.read(config.ROOT / 'deploy' / f'{prefix}{name}.example.json')
            for name in ('model', 'runtime', 'profile')}


class FrameworkDesktopTests(unittest.TestCase):
    def test_ci_vllm_image_renders_approved_default_for_both_platforms(self):
        image = 'ghcr.io/example/strix-manager-vllm@sha256:' + 'a' * 64
        script = Path(__file__).with_name('render-vllm-approval.py')
        approval = json.loads(subprocess.check_output([sys.executable, script, '--version', '0.35.0', image], text=True))
        plan, = approval['plans']
        self.assertEqual(plan['runtime']['image'], image)
        self.assertEqual(plan['runtime']['version'], '0.35.0 · ROCm 10.1 · Python 3.14')
        self.assertIn('vllm_python314', plan['runtime']['capabilities'])
        self.assertEqual(plan['profile']['runtime'], plan['runtime']['reference'])
        previous = plan_from_examples('vllm.')
        self.assertNotEqual(plan['runtime']['reference'], previous['runtime']['reference'])
        self.assertNotEqual(plan['profile']['id'], previous['profile']['id'])
        for platform in ('podman', 'kubernetes'):
            documents = config.configure(platform, {'plans': [previous], 'workload': {}, 'import': {}},
                                         {'models': [], 'runtimes': []}, approval, False)
            self.assertEqual(documents['backend.json']['plans'], [previous, plan])

    def test_generates_defaults_in_both_deployment_formats(self):
        original = plan_from_examples()
        before = deepcopy(original)
        preset, = config.framework_desktop_profiles([original])
        self.assertEqual(original, before)
        self.assertEqual(preset['runtime']['image'], original['runtime']['image'])
        self.assertNotEqual(preset['runtime']['reference'], original['runtime']['reference'])
        self.assertEqual(preset['profile']['settings'], {
            'context': 4096, 'memory_gib': 104, 'parallel': 1, 'batch_size': 512,
            'micro_batch_size': 512, 'flash_attention': 2, 'cache_type_k': 0, 'cache_type_v': 0,
        })
        self.assertEqual(preset['profile']['settings'], {
            key: parameter['default'] for key, parameter in preset['runtime']['parameters'].items()
        })
        for platform in ('podman', 'kubernetes'):
            documents = config.configure(platform, {'plans': [original], 'workload': {}, 'import': {}},
                                         {'models': [], 'runtimes': []}, {'plans': [preset]}, False)
            self.assertEqual(documents['backend.json']['plans'], [original, preset])
            self.assertEqual(documents['catalog.json']['tuning_profiles'], [preset['profile']])
            if platform == 'kubernetes':
                self.assertEqual(documents['approval.json']['plans'], [original, preset])
                self.assertEqual(documents['guard.json']['plans'], [original, preset])

    def test_respects_existing_settings_and_dependent_options(self):
        plan = plan_from_examples()
        plan['runtime']['parameters'].update({
            'batch_size': {'label': 'Batch', 'min': 0, 'max': 8192, 'default': 64},
            'cache_type_v': {'label': 'V cache', 'min': 0, 'max': 2, 'default': 1},
        })
        plan['profile']['settings'].update(batch_size=64, cache_type_v=1)
        preset, = config.framework_desktop_profiles([plan])
        settings = preset['profile']['settings']
        self.assertEqual(settings['batch_size'], 64)
        self.assertNotIn('micro_batch_size', settings)
        self.assertEqual(settings['cache_type_v'], 1)
        self.assertEqual(settings['flash_attention'], 1)

        plan = plan_from_examples('vllm.')
        plan['runtime']['parameters']['chunked_prefill'] = {'label': 'Chunked prefill', 'min': 0, 'max': 2, 'default': 2}
        plan['profile']['settings']['chunked_prefill'] = 2
        preset, = config.framework_desktop_profiles([plan])
        self.assertEqual(preset['profile']['settings']['chunked_prefill'], 2)
        self.assertNotIn('batched_tokens', preset['profile']['settings'])

    def test_requires_strata_capability_and_preserves_mtp_selection(self):
        model = config.read(config.ROOT / 'fixtures/strata-qwen4.model.json')
        runtime = config.read(config.ROOT / 'fixtures/strata-qwen4.runtime.json')
        profile = {
            'schema': 1, 'id': 'qwen4', 'alias': 'qwen4', 'model': model['reference'],
            'runtime': runtime['reference'],
            'settings': {key: param['default'] for key, param in runtime['parameters'].items()},
        }
        plan = {'model': model, 'runtime': runtime, 'profile': profile}
        with self.assertRaisesRegex(ValueError, 'Update the provider image'):
            config.framework_desktop_profiles([plan])
        runtime['capabilities'].append('runtime_tuning_v1')
        preset, = config.framework_desktop_profiles([plan])
        off, on = config.strata_mtp_variants([preset])
        self.assertEqual(off['runtime'], on['runtime'])
        self.assertEqual(on['profile']['settings'], preset['profile']['settings'])
        self.assertEqual(off['profile']['settings'], {**on['profile']['settings'], 'mtp': 0})


if __name__ == '__main__':
    unittest.main()
