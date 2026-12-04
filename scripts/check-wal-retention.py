#!/usr/bin/env python3
"""Demonstrate SQLite WAL growth when an external read transaction prevents a checkpoint."""
import json
import os
from pathlib import Path
import sqlite3
import tempfile

with tempfile.TemporaryDirectory(prefix='strix-wal-probe-') as directory:
    path = Path(directory) / 'state.sqlite'
    writer = sqlite3.connect(path)
    writer.executescript("""
        PRAGMA journal_mode=WAL;
        PRAGMA synchronous=FULL;
        PRAGMA journal_size_limit=4194304;
        PRAGMA wal_autocheckpoint=64;
        CREATE TABLE data (id INTEGER PRIMARY KEY, content BLOB);
        INSERT INTO data VALUES (1, zeroblob(1048576));
    """)
    reader = sqlite3.connect(path)
    reader.execute('BEGIN')
    reader.execute('SELECT length(content) FROM data').fetchone()
    peak = 0
    for _ in range(8):
        writer.execute('UPDATE data SET content=randomblob(1048576)')
        writer.commit()
        peak = max(peak, os.stat(str(path) + '-wal').st_size)
    assert peak > 4194304
    reader.rollback()
    writer.execute('PRAGMA wal_checkpoint(TRUNCATE)')
    assert os.stat(str(path) + '-wal').st_size == 0
    reader.close()
    writer.close()
    print(json.dumps({'sqlite_version':sqlite3.sqlite_version, 'transactions':8, 'blob_bytes':1048576,
                      'held_external_reader':True, 'journal_size_limit_bytes':4194304,
                      'observed_wal_peak_bytes':peak, 'truncated_after_reader_closed':True}, indent=2))
