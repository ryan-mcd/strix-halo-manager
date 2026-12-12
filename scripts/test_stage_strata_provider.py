"""Verify that the Strata staging commands produce the shared image layout."""

import hashlib
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parent.parent


class StrataBuildContextTests(unittest.TestCase):
    def test_shared_and_legacy_commands_stage_the_same_context(self):
        work = Path(self.enterContext(tempfile.TemporaryDirectory()))
        recipe = work / 'runtimes/strata'
        shutil.copytree(ROOT / 'runtimes/strata', recipe, ignore=shutil.ignore_patterns('__pycache__'))
        scripts = work / 'scripts'
        scripts.mkdir()
        for script in ('stage-strata-provider.sh', 'stage-strata-qwen4-provider.sh',
                       'stage-strata-inkling-provider.sh', 'probe-strata-image.py'):
            shutil.copyfile(ROOT / 'scripts' / script, scripts / script)

        assets = work / 'assets'
        assets.mkdir()
        manifest = recipe / 'inputs.tsv'
        rows = []
        for line in manifest.read_text().splitlines():
            name, _, _ = line.split('\t')
            payload = name.encode()
            (assets / name).write_bytes(payload)
            rows.append(f'{name}\t{hashlib.sha256(payload).hexdigest()}\tfile:///missing\n')
        manifest.write_text(''.join(rows))

        shared = work / 'shared'
        subprocess.run(['bash', scripts / 'stage-strata-provider.sh', shared, assets], check=True,
                       capture_output=True)
        for name in ('launch-qwen4.py', 'launch-inkling.py', 'launch-flash-next.py'):
            self.assertEqual((shared / 'launchers' / name).read_bytes(),
                             (recipe / 'launchers' / name).read_bytes())
        for engine in ('qwen4', 'inkling'):
            with self.subTest(engine=engine):
                legacy_assets = shutil.copytree(assets, work / f'{engine}-assets')
                (legacy_assets / f'{engine}-hip.tar.gz').rename(legacy_assets / 'hip.tar.gz')
                context = work / engine
                subprocess.run(['bash', scripts / f'stage-strata-{engine}-provider.sh', context, legacy_assets],
                               check=True, capture_output=True)
                self.assertEqual(self.files(context), self.files(shared))

    def files(self, directory):
        return {path.relative_to(directory): path.read_bytes()
                for path in directory.rglob('*') if path.is_file()}


if __name__ == '__main__':
    unittest.main()
