#!/usr/bin/env python3
"""Reject missing or high-severity musl findings in a scanned builder image."""
import json
import datetime as dt
from pathlib import Path
import sys

from release_gate import scan_blocks, timestamp, validate_scan_identity

manifest, scan, metadata = (json.loads(Path(path).read_text()) for path in sys.argv[1:4])
started = timestamp(Path(sys.argv[4]).read_text().strip())
updated = timestamp(metadata['VulnerabilityDB']['UpdatedAt'])
now = dt.datetime.now(dt.timezone.utc)
if not now - dt.timedelta(hours=48) <= started <= now + dt.timedelta(minutes=10):
    raise ValueError('builder scan timestamp is stale or invalid')
if not now - dt.timedelta(hours=48) <= updated <= started + dt.timedelta(minutes=10):
    raise ValueError('builder vulnerability database is stale or invalid')
if scan['Trivy']['Version'] != metadata['Version'] or not started <= timestamp(scan['CreatedAt']) <= now + dt.timedelta(minutes=10):
    raise ValueError('builder scan identity or timestamp does not match its scanner')
validate_scan_identity(manifest, scan)
results = [item for item in scan['Results'] or [] if item.get('Class') == 'os-pkgs']
required = {'musl', 'musl-dev', 'musl-utils'}
packages = {package.get('Name') for result in results for package in result.get('Packages') or []}
if not required <= packages:
    raise ValueError('builder scan does not inventory all musl packages')
for result in results:
    findings = [item for item in result.get('Vulnerabilities') or [] if item.get('PkgName') in required]
    blocks = list(scan_blocks({'Results':[{'Target':result['Target'], 'Vulnerabilities':findings}]}))
    if blocks:
        raise ValueError('\n'.join(blocks))
print('PASS: scanned builder inventories musl packages with no Critical or High findings')
