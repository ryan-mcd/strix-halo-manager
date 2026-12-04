#!/usr/bin/env python3
"""Surface the tail of a non-secret CI diagnostic as GitHub annotations."""
from collections import deque
from pathlib import Path
import re
import sys

path = Path(sys.argv[1])
if path.is_file():
    with path.open(encoding='utf-8', errors='replace') as source:
        lines = deque(source, maxlen=15)
    for line in lines:
        value = re.sub(r'\x1b\[[0-9;]*[A-Za-z]', '', line.rstrip())[:1000]
        if value:
            print('::error::' + value.replace('%', '%25').replace('\r', '%0D').replace('\n', '%0A'))
