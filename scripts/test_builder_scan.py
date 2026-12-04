#!/usr/bin/env python3
"""Exercise the musl builder gate with synthetic scanner reports."""
import datetime as dt
import json
from pathlib import Path
import subprocess
import tempfile

now = dt.datetime.now(dt.timezone.utc)
stamp = now.isoformat()
with tempfile.TemporaryDirectory() as directory:
    root = Path(directory)
    def write(name, value):
        (root / name).write_text(json.dumps(value))
    image = 'sha256:' + 'a' * 64
    write('manifest.json', {'image_config_digest':image})
    write('version.json', {'Version':'test', 'VulnerabilityDB':{'UpdatedAt':stamp}})
    (root / 'started.txt').write_text(stamp)
    scan = {'Metadata':{'ImageID':image}, 'CreatedAt':stamp, 'Trivy':{'Version':'test'},
            'Results':[{'Class':'os-pkgs', 'Target':'fixture',
                        'Packages':[{'Name':name} for name in ('musl', 'musl-dev', 'musl-utils')]}]}
    def check(success):
        write('scan.json', scan)
        result = subprocess.run(['python3', str(Path(__file__).with_name('check-builder-scan.py')),
                                 str(root/'manifest.json'), str(root/'scan.json'),
                                 str(root/'version.json'), str(root/'started.txt')],
                                capture_output=True, text=True)
        assert (result.returncode == 0) == success, result.stderr
    check(True)
    scan['Results'][0]['Vulnerabilities'] = [{'PkgName':'musl', 'VulnerabilityID':'CVE-TEST', 'Severity':'HIGH'}]
    check(False)
    scan['Results'][0]['Vulnerabilities'] = []
    scan['Results'][0]['Packages'].pop()
    check(False)
    scan['Results'][0]['Packages'].append({'Name':'musl-utils'})
    write('version.json', {'Version':'test', 'VulnerabilityDB':{'UpdatedAt':(now-dt.timedelta(days=3)).isoformat()}})
    check(False)
print('PASS: musl builder gate rejects High findings, missing inventory and stale data')
