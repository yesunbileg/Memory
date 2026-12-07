#!/usr/bin/env python3
"""Synthetic parent handoff checks; not an actual Rust writer or SDK test."""
import asyncio
from contextlib import asynccontextmanager
import hashlib
import importlib.util
import json
from pathlib import Path
import re
import sqlite3
import sys
import types
import unittest

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[2]
RAW = b"synthetic resume snapshot"
SHA = hashlib.sha256(RAW).hexdigest()
TITLE = f"SEG-001-r1-{SHA[:16]}.md"
IDENTITY = dict(issuer="https://accounts.google.com", subject="subject-A",
                notebook="notebook-A", account_email="a@example.invalid")
MARKER = dict(version=1, archive_instance="archive-A", job_id=1, segment="SEG-001",
              revision=1, title=TITLE, masking_policy=3, snapshot_sha256=SHA,
              issuer=IDENTITY["issuer"], account_subject=IDENTITY["subject"],
              notebook_id=IDENTITY["notebook"])


def unique(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError("duplicate key")
        result[key] = value
    return result


def invalid(_):
    raise ValueError("invalid JSON constant")


def module(name, **values):
    m = types.ModuleType(name)
    m.__dict__.update(values)
    sys.modules[name] = m
    return m


def load():
    # Stub only pre-existing integration dependencies. The target helper's
    # capture, binding, callback ordering and proof construction are real.
    module("ai_memory", __path__=[])
    module("ai_memory.privacy", MASKING_POLICY=3,
           snapshot_sha256=lambda b: hashlib.sha256(b).hexdigest())
    module("ai_memory.rust_catalog", _unique_keys=unique, _invalid_constant=invalid)
    module("ai_memory.rust_sync_finish_cleanup", borrow_archive_writer=lambda _: object())
    module("ai_memory.rust_sync_link_ready", link_ready_source=lambda *a, **kw: True)
    module("ai_memory.rust_sync_register_upload", _SOURCE_ID=re.compile(r"[A-Za-z0-9][A-Za-z0-9_-]{0,127}\Z"))
    spec = importlib.util.spec_from_file_location("ai_memory.rust_sync_resume_ambiguous",
        ROOT / "src/ai_memory/rust_sync_resume_ambiguous.py")
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


class Session:
    def __init__(self, *, identity=None, duplicate=False, empty=False, rebind=False):
        self.ident = dict(IDENTITY if identity is None else identity)
        self.duplicate, self.empty, self.rebind = duplicate, empty, rebind
        self.reads = 0
        self.active = False

    def identity(self):
        assert self.active
        return dict(self.ident)

    async def read_inventory(self):
        assert self.active
        self.reads += 1
        source = dict(id="source-A", title=TITLE, ready=True)
        return dict(complete=True, session=dict(self.ident),
                    sources=[source, source] if self.duplicate else [source])

    async def read_source_text(self, source):
        assert self.active and source == "source-A"
        self.reads += 1
        result = dict(session=dict(self.ident), text="" if self.empty else RAW.decode())
        if self.rebind:
            self.ident["subject"] = "subject-B"
        return result

    @asynccontextmanager
    async def scope(self):
        self.active = True
        try:
            yield self
        finally:
            self.active = False


class Probe(unittest.TestCase):
    def setUp(self):
        self.m = load()
        self.db = sqlite3.connect(":memory:", isolation_level=None)
        self.db.row_factory = sqlite3.Row
        self.db.executescript("""
        CREATE TABLE sync_jobs(id,segment_id,revision,title,stage,new_source_id,
            old_source_ids,prior_source_ids,failure_phase,error,attempts,next_attempt);
        CREATE TABLE outbound_revisions(segment_id,revision,masking_policy,sha256,snapshot);
        CREATE TABLE segments(id,revision,state,content_hash);
        CREATE TABLE checkpoints(key,value);
        CREATE TABLE settings(key,value);
        INSERT INTO segments VALUES('SEG-001',1,'sealed','local');
        """)
        self.db.execute("INSERT INTO sync_jobs VALUES(1,'SEG-001',1,?,'uploading','source-A','[]','[]',NULL,NULL,0,0)", (TITLE,))
        self.db.execute("INSERT INTO outbound_revisions VALUES('SEG-001',1,3,?,?)", (SHA, RAW))
        self.db.execute("INSERT INTO checkpoints VALUES('markdown-attempt-binding:1',?)", (json.dumps(MARKER),))
        for key, value in [("archive_instance_id", "archive-A"), ("notebook_id", "notebook-A"),
                           ("notebook_identity", dict(id="notebook-A", account=IDENTITY["account_email"], can_write=True))]:
            self.db.execute("INSERT INTO settings VALUES(?,?)", (key, json.dumps(value)))
        self.store = types.SimpleNamespace(connection=self.db)
        self.job = dict(self.db.execute("SELECT * FROM sync_jobs").fetchone())
        self.calls = []

    def tearDown(self):
        self.db.close()

    def resume(self, session, writer_result=True):
        def writer(store, job, *, resume):
            self.assertTrue(session.active)
            self.assertEqual(job, self.job)
            self.assertEqual(resume["target_sha256"], SHA)
            self.assertEqual(resume["expected"], IDENTITY)
            self.calls.append(resume)
            return writer_result
        self.m.link_ready_source = writer
        return asyncio.run(self.m.resume_known_source(self.store, self.job, session.scope, adopted=False))

    def test_one_exact_handoff_under_pinned_scope(self):
        s = Session()
        self.assertTrue(self.resume(s))
        self.assertEqual((s.reads, len(self.calls)), (2, 1))
        self.assertFalse(s.active)

    def test_missing_marker_or_wrong_subject_never_reads_provider(self):
        s = Session(identity={**IDENTITY, "subject": "subject-B"})
        self.assertFalse(self.resume(s))
        self.db.execute("DELETE FROM checkpoints")
        old = Session()
        self.assertFalse(self.resume(old))
        self.assertEqual((s.reads, old.reads, len(self.calls)), (0, 0, 0))

    def test_duplicate_empty_or_rebind_never_calls_writer(self):
        for s in (Session(duplicate=True), Session(empty=True), Session(rebind=True)):
            self.assertFalse(self.resume(s))
        self.assertEqual(len(self.calls), 0)

    def test_unconfirmed_writer_is_hold_not_retry(self):
        s = Session()
        self.assertFalse(self.resume(s, writer_result=None))
        self.assertEqual((s.reads, len(self.calls)), (2, 1))


if __name__ == "__main__":
    unittest.main()
