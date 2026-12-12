#!/usr/bin/env python3
"""Merge reviewed runtime plans into Strix deployment files for administrator review."""

import argparse
from copy import deepcopy
import hashlib
import json
from pathlib import Path
import tempfile


ROOT = Path(__file__).resolve().parent.parent


def read(path):
    value = json.loads(path.read_text())
    if not isinstance(value, dict):
        raise ValueError(f'Expected a JSON object in {path}')
    return value


def equal(left, right):
    return left == right


def normalized_model(model):
    # The controller's model serializer fills these fields when it exports a plan.
    return {'estimated_kv_bytes_per_token': None, 'compatibility': [], **model}


def same_model(left, right):
    return normalized_model(left) == normalized_model(right)


def same_plan(left, right):
    return (left['profile'] == right['profile'] and left['runtime'] == right['runtime']
            and same_model(left['model'], right['model']))


def merge(entries, candidate, key, equivalent=equal):
    identity = candidate[key]
    matches = [entry for entry in entries if entry[key] == identity]
    if matches:
        if len(matches) != 1 or not equivalent(matches[0], candidate):
            raise ValueError(f'Different configuration already uses {identity}')
    else:
        entries.append(candidate)


def revise(runtime):
    encoded = json.dumps(runtime, sort_keys=True, separators=(',', ':')).encode()
    runtime['reference']['revision'] = hashlib.sha256(encoded).hexdigest()


def variant_id(profile_id, suffix, available):
    if len(profile_id) > available:
        digest = hashlib.sha256(profile_id.encode()).hexdigest()[:8]
        profile_id = f'{profile_id[:available - 9]}-{digest}'
    return profile_id + suffix


def framework_desktop_profiles(plans):
    presets = json.loads((ROOT / 'deploy/framework-desktop-tuning.json').read_text())
    options = read(ROOT / 'driver/internal/runtimeoptions/options.json')['options']
    configurations = []
    for plan in plans:
        model, runtime, profile = (plan[name] for name in ('model', 'runtime', 'profile'))
        if runtime['target'] != 'gfx1151':
            continue
        preset = next((entry for entry in presets if runtime['adapter'] in entry['adapters']
                       and entry.get('model', model['reference']['id']) == model['reference']['id']), None)
        if preset is None:
            continue
        supported = {entry['key']: entry for entry in options
                     if runtime['adapter'] in entry['adapters']
                     and ('capability' not in entry or entry['capability'] in runtime.get('capabilities', []))}
        has_draft = any(file['role'] == 'draft' for file in model['files'])
        runtime = deepcopy(runtime)
        settings = profile['settings'].copy()
        defaults = preset['settings'].copy()
        if {'batch_size', 'micro_batch_size'} & settings.keys():
            defaults.pop('batch_size', None)
            defaults.pop('micro_batch_size', None)
        if 'flash_attention' in defaults and settings.get('cache_type_v', 0) > 0:
            defaults['flash_attention'] = 1
        if settings.get('chunked_prefill') == 2:
            defaults.pop('batched_tokens', None)
        for key, value in defaults.items():
            if key in settings:
                continue
            definition = supported.get(key)
            if definition is None:
                raise ValueError(f'Update the provider image for {profile["id"]} to use {key}')
            if (definition.get('requires') == 'draft' or key == 'mtp_draft_tokens') and not has_draft:
                continue
            bounds = runtime['parameters'].get(key) or definition['parameter']
            if not bounds['min'] <= value <= bounds['max']:
                raise ValueError(f'Framework Desktop value for {key} exceeds the bounds of {profile["id"]}')
            settings[key] = value
            runtime['parameters'][key] = {**bounds, 'default': value,
                                          'label': bounds.get('label', definition['label'])}
        if settings == profile['settings']:
            continue
        for key, value in settings.items():
            runtime['parameters'][key]['default'] = value
        revise(runtime)
        suffix = '-framework-desktop'
        tuned = {**profile, 'id': variant_id(profile['id'], suffix, 64 - len(suffix)),
                 'runtime': runtime['reference'], 'settings': settings}
        configurations.append({'model': model, 'runtime': runtime, 'profile': tuned})
    if not configurations:
        raise ValueError('No supplied approval can use the Framework Desktop starting values')
    return configurations


def strata_mtp_variants(plans):
    configurations = []
    for plan in plans:
        model, runtime, profile = (plan[name] for name in ('model', 'runtime', 'profile'))
        if runtime['adapter'] not in ('strata_hip_v1', 'strata_qwen4_hip_v1', 'strata_flash_next_hip_v1'):
            continue
        if not any(file['role'] == 'draft' for file in model['files']):
            continue
        runtime = deepcopy(runtime)
        expected = {'label': 'mtp', 'min': 0, 'max': 1, 'default': 1}
        existing = runtime['parameters'].get('mtp')
        if existing is None:
            runtime['parameters']['mtp'] = expected
            revise(runtime)
        elif existing['min'] != 0 or existing['max'] != 1:
            raise ValueError(f'Profile {profile["id"]} does not allow both MTP settings')
        for label, value in [('off', 0), ('on', 1)]:
            tuned = {**profile, 'id': variant_id(profile['id'], f'-mtp-{label}', 56),
                     'runtime': runtime['reference'],
                     'settings': {**profile['settings'], 'mtp': value}}
            configurations.append({'model': model, 'runtime': runtime, 'profile': tuned})
    if not configurations:
        raise ValueError('MTP configurations require a Strata model with a draft pack')
    return configurations


def configure(platform, backend, catalog, approval, confined_rocm):
    plans = approval['plans']
    if not isinstance(plans, list) or not plans:
        raise ValueError('The approval file must contain at least one plan')
    models = []
    runtimes = []
    for plan in backend['plans'] + plans:
        if set(plan) != {'model', 'runtime', 'profile'}:
            raise ValueError('Each plan must include model, runtime, and profile')
        model, runtime, profile = (plan[name] for name in ('model', 'runtime', 'profile'))
        if profile['model'] != model['reference'] or profile['runtime'] != runtime['reference']:
            raise ValueError(f'Model or runtime does not match profile {profile["id"]}')
        merge(models, model, 'reference', same_model)
        merge(runtimes, runtime, 'reference')

    profiles = {plan['profile']['id']: plan for plan in backend['plans']}
    if len(profiles) != len(backend['plans']):
        raise ValueError('The backend has duplicate profile IDs')
    for plan in plans:
        key = plan['profile']['id']
        if key in profiles and not same_plan(profiles[key], plan):
            raise ValueError(f'Different approval already uses profile {key}')
        profiles[key] = plan
        merge(catalog['models'], plan['model'], 'reference', same_model)
        merge(catalog['runtimes'], plan['runtime'], 'reference')
        merge(catalog.setdefault('tuning_profiles', []), plan['profile'], 'id')
    if len(profiles) > 64:
        raise ValueError('The driver supports at most 64 approved plans')
    backend['plans'] = list(profiles.values())
    output = {'backend.json': backend, 'catalog.json': catalog}
    if platform == 'kubernetes':
        output['approval.json'] = {'plans': backend['plans']}
        output['guard.json'] = {
            **{key: backend[key] for key in ('workload', 'import', 'plans')},
            'manager_service_account': 'strix-kubernetes-driver',
        }
    if confined_rocm:
        gpu = backend['gpu']
        if gpu.get('selinux_type') not in (None, '', 'strix_rocm.process'):
            raise ValueError('The existing GPU process label already differs from strix_rocm.process')
        gpu['selinux_type'] = 'strix_rocm.process'
    return output


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('platform', choices=('podman', 'kubernetes'))
    for name in ('backend', 'catalog', 'approval', 'output'):
        parser.add_argument(f'--{name}', required=True, type=Path)
    parser.add_argument('--confined-rocm', action='store_true',
                        help='select strix_rocm.process on a Podman host that has the policy installed')
    parser.add_argument('--strata-mtp-variants', action='store_true',
                        help='prepare exact MTP On and Off profiles for the supplied Strata draft packs')
    parser.add_argument('--framework-desktop', action='store_true',
                        help='prepare starting profiles for supported gfx1151 runtime and model pairs')
    args = parser.parse_args()
    if args.confined_rocm and args.platform != 'podman':
        parser.error('--confined-rocm applies only to Podman')
    try:
        if args.output.exists() or args.output.is_symlink():
            raise FileExistsError(f'Choose a new output directory: {args.output}')
        approval = read(args.approval)
        if args.framework_desktop:
            approval['plans'] += framework_desktop_profiles(approval['plans'])
        if args.strata_mtp_variants:
            approval['plans'] += strata_mtp_variants(approval['plans'])
        documents = configure(args.platform, read(args.backend), read(args.catalog), approval,
                              args.confined_rocm)
        with tempfile.TemporaryDirectory(dir=args.output.parent, prefix='.runtime-config-') as temp:
            result = Path(temp) / 'config'
            result.mkdir(mode=0o700)
            for name, value in documents.items():
                (result / name).write_text(json.dumps(value, indent=2) + '\n')
            if args.output.exists() or args.output.is_symlink():
                raise FileExistsError(f'Output directory appeared during configuration: {args.output}')
            result.rename(args.output)
    except (OSError, ValueError, TypeError, KeyError) as error:
        parser.exit(1, f'Runtime configuration failed: {error}\n')
    print(f'Review the deployment files in {args.output}.')


if __name__ == '__main__':
    main()
