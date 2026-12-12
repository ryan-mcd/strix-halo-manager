"""Apply the reviewed single-host dependency changes to the pinned toolbox."""
import csv
from importlib import metadata, util
from pathlib import Path
import hashlib
import re
import shutil
import subprocess
import sys

INPUTS = Path('/inputs')
BASE_VERSIONS = {
    'vllm': '0.33.0+strix',
    'ray': '2.59.0',
    'mooncake-transfer-engine-rocm': '0.3.13.post1',
    'pip': '26.2.2',
    'setuptools': '79.0.1',
    'opencv-python-headless': '5.0.0.93',
}
WHEELS = {
    'dnspython-2.9.2-py3-none-any.whl': 'af15f7d385a6ae2fb35a796fde2138004c8c42c7389090e2addc83e3b3340fd8',
    'jaraco_context-6.1.0-py3-none-any.whl': 'a43b5ed85815223d0d3cfdb6d7ca0d2bc8946f28f30b6f3216bda070f68badda',
}
VENDOR = 'setuptools/_vendor/'
REPLACED = ('jaraco/context.py', 'jaraco.context-5.3.0.dist-info', 'wheel', 'wheel-0.45.1.dist-info')


def verify(file, sha):
    with file.open('rb') as source:
        actual = hashlib.file_digest(source, 'sha256').hexdigest()
    if actual != sha:
        raise ValueError(f'unexpected SHA-256 for {file.name}')


def pip(*args):
    subprocess.run([sys.executable, '-m', 'pip', '--disable-pip-version-check', *args], check=True)


def remove_replaced_vendor():
    package = metadata.distribution('setuptools')
    root = Path(package.locate_file(VENDOR))
    for old in REPLACED:
        path = root / old
        if path.is_dir():
            shutil.rmtree(path)
        else:
            path.unlink()
    record = Path(package.locate_file('setuptools-79.0.1.dist-info/RECORD'))
    targets = tuple(VENDOR + old for old in REPLACED)
    with record.open(newline='') as source:
        rows = [row for row in csv.reader(source)
                if not any(row[0] == target or row[0].startswith(target + '/') for target in targets)]
    with record.open('w', newline='') as destination:
        csv.writer(destination).writerows(rows)


def main(opencv_sha):
    if not re.fullmatch('[a-f0-9]{64}', opencv_sha):
        raise ValueError('supply the SHA-256 of the locally built OpenCV wheel')
    for name, expected in BASE_VERSIONS.items():
        if metadata.version(name) != expected:
            raise ValueError(f'unexpected baseline version for {name}')
    [opencv] = INPUTS.glob('opencv_python_headless-5.1.0.95-*.whl')
    verify(opencv, opencv_sha)
    wheels = [INPUTS / name for name in WHEELS]
    for wheel in wheels:
        verify(wheel, WHEELS[wheel.name])
    pip('uninstall', '--yes', 'ray', 'mooncake-transfer-engine-rocm')
    pip('install', '--no-index', '--no-deps', '--no-cache-dir', str(opencv), *map(str, wheels))
    remove_replaced_vendor()
    dependencies = subprocess.run([sys.executable, '-m', 'pip', '--disable-pip-version-check', 'check'],
                                  text=True, capture_output=True, check=False)
    accepted = {
        'vllm 0.33.0+strix requires mooncake-transfer-engine-rocm, which is not installed.',
        'flash-attn 2.8.4 has requirement triton==3.5.1, but you have triton 3.8.0+git4cff872c.rocm10.0.0.',
    }
    if set(dependencies.stdout.splitlines()) != accepted or dependencies.stderr:
        raise ValueError(f'changed dependency report: {dependencies.stdout}{dependencies.stderr}')
    print(dependencies.stdout, end='')
    # Package installation is finished. Drop pip and its bundled dependency code.
    pip('uninstall', '--yes', 'pip')
    if util.find_spec('pip') is not None:
        raise ValueError('pip remains importable after removing the build-time installer')


if __name__ == '__main__':
    main(sys.argv[1])
