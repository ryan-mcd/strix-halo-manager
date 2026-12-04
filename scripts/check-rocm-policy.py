#!/usr/bin/env python3
"""Check the compiled SELinux policy for a Strix ROCm runtime using Fedora SETools."""
import argparse

import setools


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('policy', help='compiled policy file to inspect')
    args = parser.parse_args()
    policy = setools.SELinuxPolicy(args.policy)
    for domain, expected in [('strix_rocm.process', True), ('container_t', False)]:
        rules = setools.TERuleQuery(policy, ruletype=['allow'], source=domain, target='hsa_device_t',
                                    tclass=['chr_file'], perms=['map'])
        allowed = any(rule.enabled(container_use_devices=False) for rule in rules.results())
        if allowed != expected:
            raise SystemExit(f'{domain} KFD map permission was {allowed} with container_use_devices off')
    attributes = {str(attr) for attr in policy.lookup_type('strix_rocm.process').attributes()}
    required = {'container_domain', 'container_net_domain', 'mcs_constrained_type'}
    if missing := required - attributes:
        raise SystemExit(f'ROCm domain is missing {sorted(missing)}')
    print('PASS: ROCm KFD mapping, ordinary container isolation and MCS constraints')


if __name__ == '__main__':
    main()
