#!/usr/bin/env python3
"""Merge reviewed runtime plans into Strix deployment files for administrator review."""

import argparse
import json
from pathlib import Path
import tempfile


def read(path):
    value = json.loads(path.read_text())
    if not isinstance(value, dict):
        raise ValueError(f'Expected a JSON object in {path}')
    return value


def merge(entries, candidate, key):
    identity = candidate[key]
    matches = [entry for entry in entries if entry[key] == identity]
    if matches:
        if len(matches) != 1 or matches[0] != candidate:
            raise ValueError(f'Different configuration already uses {identity}')
    else:
        entries.append(candidate)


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
        merge(models, model, 'reference')
        merge(runtimes, runtime, 'reference')

    profiles = {plan['profile']['id']: plan for plan in backend['plans']}
    if len(profiles) != len(backend['plans']):
        raise ValueError('The backend has duplicate profile IDs')
    for plan in plans:
        key = plan['profile']['id']
        if key in profiles and profiles[key] != plan:
            raise ValueError(f'Different approval already uses profile {key}')
        profiles[key] = plan
        merge(catalog['models'], plan['model'], 'reference')
        merge(catalog['runtimes'], plan['runtime'], 'reference')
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
    args = parser.parse_args()
    if args.confined_rocm and args.platform != 'podman':
        parser.error('--confined-rocm applies only to Podman')
    try:
        if args.output.exists() or args.output.is_symlink():
            raise FileExistsError(f'Choose a new output directory: {args.output}')
        documents = configure(args.platform, read(args.backend), read(args.catalog), read(args.approval),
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
