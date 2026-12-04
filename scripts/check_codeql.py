#!/usr/bin/env python3
"""Check CodeQL's source archive against each shipped language input."""
from pathlib import Path
import re
import sys
import zipfile

language, database, reports = sys.argv[1:]
if language not in {'rust', 'javascript'}:
    raise ValueError('unsupported CodeQL language')
coverage = Path(reports) / 'coverage.log'
baseline = re.search(r'Counted a baseline of ([0-9]+) lines of code for ' + language + r'\.',
                     coverage.read_text(encoding='utf-8'))
if baseline is None or int(baseline.group(1)) == 0:
    raise ValueError(f'CodeQL reported no {language} lines analyzed')
source = Path('src') if language == 'rust' else Path('web')
suffix = '*.rs' if language == 'rust' else '*.js'
expected = [path.as_posix() for path in source.rglob(suffix)]
assert expected, f'no shipped {language} files'
archives = list(Path(database).rglob('src.zip'))
assert len(archives) == 1, archives
with zipfile.ZipFile(archives[0]) as archive:
    contents = archive.namelist()
    roots = None
    for path in expected:
        matches = [member for member in contents if member == path or member.endswith('/' + path)]
        matching_roots = {member[:-len(path)] for member in matches if archive.read(member) == Path(path).read_bytes()}
        if not matching_roots:
            raise ValueError(f'CodeQL archive content differs from {path}')
        roots = matching_roots if roots is None else roots & matching_roots
    if not roots:
        raise ValueError('CodeQL source files do not share a source root')
with coverage.open('a') as output:
    output.write('\nCodeQL source archive matches:\n' + '\n'.join(expected) + '\n')
