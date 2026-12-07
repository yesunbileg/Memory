#!/usr/bin/env python3
"""Exercise exact candidate SQL, not Rust/SDK/installed route acceptance."""
import hashlib
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import unittest

HERE = Path(__file__).resolve().parent
SCHEMA = HERE.parents[1] / 'tests/fixtures/import_writer_v3.sql'
GUARD = (HERE / 'resume_ambiguous_guard.sql').read_text()
UPDATE = (HERE / 'resume_ambiguous_update.sql').read_text()
RAW = b'synthetic resume snapshot'
SHA = hashlib.sha256(RAW).hexdigest()
TITLE = f'SEG-001-r1-{SHA[:16]}.md'
IDENTITY = json.dumps(dict(id='notebook-A', account='a@example.invalid', can_write=True))
MARKER = json.dumps(dict(version=1, archive_instance='archive-A', job_id=1,
                         segment='SEG-001', revision=1, title=TITLE, masking_policy=3,
                         snapshot_sha256=SHA, issuer='https://accounts.google.com',
                         account_subject='synthetic-subject-A', notebook_id='notebook-A'))
ARGS = dict(job=1, segment='SEG-001', revision=1, title=TITLE, source='source-A',
            stage='uploading', phase=None, error=None, attempts=0, retry=0.0,
            prior='["old-foreign"]', sha=SHA, bytes=RAW, marker=MARKER,
            instance=json.dumps('archive-A'), notebook=json.dumps('notebook-A'),
            identity=IDENTITY, adopted=0)


def connect(path):
    db = sqlite3.connect(path, isolation_level=None)
    db.execute('PRAGMA trusted_schema=OFF')
    db.execute('PRAGMA foreign_keys=ON')
    db.execute('PRAGMA synchronous=FULL')
    return db


def init(path):
    db = connect(path)
    db.executescript(SCHEMA.read_text())
    assert db.execute('PRAGMA journal_mode=WAL').fetchone()[0] == 'wal'
    db.execute('BEGIN IMMEDIATE')
    db.executemany('INSERT INTO settings VALUES(?,?)', [
        ('archive_instance_id', ARGS['instance']), ('notebook_id', ARGS['notebook']),
        ('notebook_identity', IDENTITY)])
    db.execute("INSERT INTO segments(id,state,revision,created_at,content_hash) VALUES('SEG-001','sealed',1,'fixture','local')")
    db.execute("INSERT INTO outbound_revisions VALUES('SEG-001',1,3,?,?)", (SHA, RAW))
    db.execute("INSERT INTO sync_jobs(id,segment_id,revision,title,stage,new_source_id,prior_source_ids) VALUES(1,'SEG-001',1,?,'uploading','source-A',?)", (TITLE, ARGS['prior']))
    db.execute("INSERT INTO registered_sources VALUES('source-A')")
    db.execute("INSERT INTO checkpoints VALUES('markdown-attempt-binding:1',?)", (MARKER,))
    db.execute('COMMIT')
    db.close()


def state(db):
    return (db.execute('SELECT stage,failure_phase,new_source_id,prior_source_ids,error,attempts,next_attempt FROM sync_jobs').fetchone(),
            *(db.execute('SELECT count(*) FROM ' + table).fetchone()[0] for table in
              ('registered_sources', 'source_map', 'source_receipts', 'checkpoints')))


def eligible(db, args):
    return db.execute(GUARD, args).fetchone() == (1,)


def prepare(db, args):
    if not eligible(db, args):
        return 0
    return db.execute(UPDATE, args).rowcount


def child(path, commit):
    db = connect(path)
    db.execute('BEGIN IMMEDIATE')
    assert prepare(db, ARGS) == 1
    if commit:
        db.execute('COMMIT')
    # Real abrupt process death, no Python rollback/connection cleanup.
    os._exit(72 if commit else 71)


class SqlProbe(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(prefix='a17-resume-sql-')
        self.path = Path(self.tmp.name) / 'archive.sqlite'
        init(self.path)

    def tearDown(self):
        self.tmp.cleanup()

    def test_precommit_process_death_reopens_and_rolls_back(self):
        with connect(self.path) as db:
            before = state(db)
        db.close()
        result = subprocess.run([sys.executable, __file__, '--child', str(self.path), 'rollback'], check=False)
        self.assertEqual(result.returncode, 71)
        db = connect(self.path)
        self.assertEqual(state(db), before)
        db.execute('BEGIN IMMEDIATE')
        self.assertEqual(prepare(db, ARGS), 1)
        db.execute('COMMIT')
        self.assertEqual(state(db)[0][:3], ('processing', 'finalize_uncertain', 'source-A'))
        self.assertEqual(state(db)[1:], (1, 0, 0, 1))
        db.close()

    def test_committed_lost_ack_reopen_is_zero_writes(self):
        result = subprocess.run([sys.executable, __file__, '--child', str(self.path), 'commit'], check=False)
        self.assertEqual(result.returncode, 72)
        db = connect(self.path)
        before = state(db)
        self.assertEqual(before[0][:3], ('processing', 'finalize_uncertain', 'source-A'))
        db.execute('BEGIN IMMEDIATE')
        self.assertEqual(prepare(db, ARGS), 0)  # stale pre-commit observation
        current = dict(ARGS, stage='processing', phase='finalize_uncertain')
        self.assertTrue(eligible(db, current))
        self.assertEqual(prepare(db, current), 0)
        db.execute('COMMIT')
        self.assertEqual(state(db), before)
        self.assertEqual(before[1:], (1, 0, 0, 1))
        db.close()

    def test_missing_marker_and_rebind_and_late_revision_hold(self):
        db = connect(self.path)
        changes = [
            ("DELETE FROM checkpoints WHERE key='markdown-attempt-binding:1'", ()),
            ("UPDATE settings SET value=? WHERE key='notebook_identity'", (json.dumps(dict(id='notebook-A', account='b@example.invalid', can_write=True)),)),
            ("UPDATE settings SET value=? WHERE key='notebook_id'", (json.dumps('notebook-B'),)),
            ("UPDATE segments SET revision=2", ()),
            ("UPDATE sync_jobs SET attempts=1", ()),
            ("UPDATE sync_jobs SET new_source_id='another'", ()),
            ("UPDATE outbound_revisions SET snapshot=X'00'", ()),
            ("DELETE FROM registered_sources", ()),
        ]
        for sql, params in changes:
            with self.subTest(sql=sql):
                db.execute('BEGIN IMMEDIATE')
                db.execute(sql, params)
                before = state(db)
                self.assertEqual(prepare(db, ARGS), 0)
                self.assertEqual(state(db), before)
                db.execute('ROLLBACK')
        db.close()

    def test_adopted_ready_repairs_only_existing_phase(self):
        db = connect(self.path)
        db.execute('BEGIN IMMEDIATE')
        db.execute('DELETE FROM registered_sources')
        db.execute("INSERT INTO checkpoints VALUES('source-adoption:source-A','discovered')")
        db.execute("UPDATE sync_jobs SET stage='ready',error='timeout'")
        args = dict(ARGS, adopted=1, stage='ready', error='timeout')
        self.assertEqual(prepare(db, args), 1)
        db.execute('COMMIT')
        self.assertEqual(state(db), (('processing', 'finalize_uncertain', 'source-A', ARGS['prior'], 'timeout', 0, 0.0), 0, 0, 0, 2))
        db.close()


if __name__ == '__main__':
    if len(sys.argv) == 4 and sys.argv[1] == '--child':
        child(sys.argv[2], sys.argv[3] == 'commit')
    unittest.main(verbosity=2)
