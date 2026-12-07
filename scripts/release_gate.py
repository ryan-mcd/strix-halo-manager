#!/usr/bin/env python3
"""Compare complete scanner reports with the repository's release policy."""
import datetime as dt
import json
import math
from pathlib import Path
import sys


def read(path):
    return json.loads(path.read_text())


def timestamp(value):
    return dt.datetime.fromisoformat(value.replace('Z', '+00:00'))


def validate_scan_identity(manifest, image):
    if image.get('Metadata', {}).get('ImageID') != manifest['image_config_digest']:
        raise ValueError('image scan does not match the verified OCI configuration digest')


# These rootless Podman POC examples deliberately share host networking so the
# separately launched proxy, console, gateway and inference container can use
# the existing loopback endpoints. Keep the findings in the Trivy report; this
# exception does not apply to other files or other checks.
PODMAN_POC_HOST_NETWORK = frozenset({
    'deploy/podman/app.kube.yaml',
    'deploy/podman/proxy-http.kube.yaml',
    'deploy/podman/proxy-tls.kube.yaml',
})


def scan_blocks(report):
    for result in report['Results'] or []:
        for label, field, identity in (('vulnerability', 'Vulnerabilities', 'VulnerabilityID'),
                                       ('configuration', 'Misconfigurations', 'ID'),
                                       ('secret', 'Secrets', 'RuleID')):
            for item in result.get(field) or []:
                if label == 'configuration' and item.get('Status') != 'FAIL':
                    continue
                if (label == 'configuration' and item.get('ID') == 'KSV-0009'
                        and result['Target'] in PODMAN_POC_HOST_NETWORK):
                    continue
                if label == 'secret' or item.get('Severity') in ('CRITICAL', 'HIGH'):
                    yield f'{label} {item.get(identity, "unknown")} in {result["Target"]}'


def sast_blocks(report):
    if not report.get('runs'):
        raise ValueError('no SARIF runs')
    for run in report['runs']:
        tool = run['tool']
        if 'codeql' not in tool['driver']['name'].lower():
            raise ValueError('expected CodeQL SARIF')
        invocations = run.get('invocations')
        if not invocations or any(invocation.get('executionSuccessful') is not True for invocation in invocations):
            raise ValueError('CodeQL SARIF does not confirm successful execution')
        rules = {rule['id']: rule for source in (tool['driver'], *tool.get('extensions', []))
                 for rule in source.get('rules', [])}
        for result in run.get('results') or []:
            rule = rules.get(result.get('ruleId'), {})
            score = rule.get('properties', {}).get('security-severity')
            level = result.get('level', rule.get('defaultConfiguration', {}).get('level'))
            if score is not None:
                try:
                    severity = float(score)
                except (TypeError, ValueError) as error:
                    raise ValueError('invalid CodeQL security severity') from error
                if not math.isfinite(severity) or not 0 <= severity <= 10:
                    raise ValueError('invalid CodeQL security severity')
            if (score is not None and severity >= 7) or (score is None and level == 'error'):
                yield 'SAST ' + result.get('ruleId', 'unknown rule')


def main():
    root = Path(sys.argv[1])
    metadata = read(root / 'trivy-version.json')
    database = metadata['VulnerabilityDB']
    now = dt.datetime.now(dt.timezone.utc)
    started = timestamp((root / 'started-at.txt').read_text().strip())
    updated = timestamp(database['UpdatedAt'])
    if not now - dt.timedelta(hours=48) <= updated <= now + dt.timedelta(minutes=10):
        raise ValueError('the vulnerability database timestamp is stale or invalid')
    if not now - dt.timedelta(hours=48) <= started <= now + dt.timedelta(minutes=10):
        raise ValueError('the scan timestamp is stale or invalid')
    if updated > started + dt.timedelta(minutes=10):
        raise ValueError('the vulnerability database is newer than the scan')
    image = read(root / 'image.json')
    validate_scan_identity(read(root / 'manifest.json'), image)
    deps = read(root / 'dependencies.json')
    if not any(result.get('Type') == 'cargo' for result in deps['Results'] or []):
        raise ValueError('locked Rust dependencies were not analyzed')
    if not any(result.get('Class') == 'os-pkgs' for result in image['Results'] or []):
        raise ValueError('image operating system was not analyzed')
    config = read(root / 'config.json')
    if not any(result.get('Type') == 'dockerfile' for result in config['Results'] or []):
        raise ValueError('Containerfile was not scanned')
    reports = [image, deps, config, read(root / 'secrets.json')]
    for report in reports:
        if report['Trivy']['Version'] != metadata['Version']:
            raise ValueError('scan report version does not match the recorded scanner')
        if not started <= timestamp(report['CreatedAt']) <= now + dt.timedelta(minutes=10):
            raise ValueError('scan report timestamp falls outside the recorded run')
    blocks = [block for report in reports for block in scan_blocks(report)]
    if len(sys.argv) > 2:
        for language in ('rust', 'javascript'):
            path = Path(sys.argv[2]) / language
            files = [file for file in path.glob('*.sarif') if not file.name.startswith('.')]
            if not files or not (path / 'coverage.log').is_file():
                raise ValueError(f'missing SAST or coverage evidence for {language}')
            for file in files:
                blocks.extend(sast_blocks(read(file)))
    for block in blocks:
        print(block)
    if blocks:
        raise SystemExit(1)
    print('PASS: release policy accepted the supplied scan reports')


if __name__ == '__main__':
    main()
