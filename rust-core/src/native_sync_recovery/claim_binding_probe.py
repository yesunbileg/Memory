#!/usr/bin/env python3
"""Synthetic identity boundary tests; no SDK, credentials, or Rust worker."""
import hashlib
import importlib.util
import json
from pathlib import Path
import sqlite3
import sys
import tempfile
import types
import unittest

ROOT = Path(__file__).resolve().parents[3]
RAW = b"synthetic fresh markdown"
SHA = hashlib.sha256(RAW).hexdigest()
TITLE = f"SEG-001-r1-{SHA[:16]}.md"
IDENTITY = dict(issuer="https://accounts.google.com", subject="fixture-subject-A",
                notebook="notebook-A", account_email="a@example.invalid")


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


def load(name):
    spec = importlib.util.spec_from_file_location("ai_memory." + name,
        ROOT / "src/ai_memory" / (name + ".py"))
    m = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = m
    spec.loader.exec_module(m)
    return m


module("ai_memory", __path__=[])
module("ai_memory.privacy", MASKING_POLICY=3,
       snapshot_sha256=lambda b: hashlib.sha256(b).hexdigest())
module("ai_memory.rust_catalog", _unique_keys=unique, _invalid_constant=invalid)
lock = load("archive_lock")
binding = load("rust_sync_attempt_binding")


class Session:
    def __init__(self, adapter):
        self.adapter = adapter
        self.ident = dict(IDENTITY)
        self.active = True

    def identity(self):
        return dict(self.ident) if self.active else None

    def owns_upload_adapter(self, adapter):
        return self.active and adapter is self.adapter

    def inventory(self):
        return dict(complete=True, session=dict(self.ident), sources=[{"id":"foreign-A"}])


class Probe(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        path = Path(self.directory.name) / "archive.sqlite"
        self.db = sqlite3.connect(path, isolation_level=None)
        self.addCleanup(self.db.close)
        self.db.row_factory = sqlite3.Row
        self.db.executescript((ROOT / "rust-core/tests/fixtures/import_writer_v3.sql").read_text())
        self.db.execute("PRAGMA journal_mode=WAL")
        self.db.execute("INSERT INTO segments(id,state,revision,created_at,content_hash) VALUES('SEG-001','sealed',1,'fixture','local')")
        self.db.execute("INSERT INTO outbound_revisions VALUES('SEG-001',1,3,?,?)", (SHA, RAW))
        self.db.execute("INSERT INTO sync_jobs(id,segment_id,revision,title) VALUES(1,'SEG-001',1,?)", (TITLE,))
        for key, value in [("archive_instance_id", "archive-A"), ("notebook_id", "notebook-A"),
                           ("notebook_identity", dict(id="notebook-A", account=IDENTITY["account_email"], can_write=True))]:
            self.db.execute("INSERT INTO settings VALUES(?,?)", (key, json.dumps(value)))
        self.store = types.SimpleNamespace(path=path, connection=self.db)
        self.job = dict(self.db.execute("SELECT * FROM sync_jobs").fetchone())
        self.adapter = object()
        self.session = Session(self.adapter)

    def capture(self, *, adapter=None, session=None, inventory=None):
        return binding.capture_attempt_binding(self.store,
            self.session if session is None else session,
            self.adapter if adapter is None else adapter,
            self.job, RAW, SHA, IDENTITY["notebook"],
            self.session.inventory() if inventory is None else inventory)

    def packet(self, b, prior=None):
        return b.packet(self.store, self.job, RAW, SHA, IDENTITY["notebook"],
                        ["foreign-A"] if prior is None else prior)

    def simulate_commit(self, b):
        # Fixture setup only: simulate the atomic Rust claim result. This is
        # not a test of the Rust executable or proof that it commits atomically.
        packet = self.packet(b)
        self.db.execute("BEGIN IMMEDIATE")
        self.db.execute("UPDATE sync_jobs SET stage='uploading',prior_source_ids=? WHERE id=1", (json.dumps(["foreign-A"]),))
        self.db.execute("INSERT INTO checkpoints VALUES('markdown-attempt-binding:1',?)", (packet["marker"],))
        self.db.commit()
        return packet

    def test_no_owner_no_capability(self):
        self.assertIsNone(self.capture())
        with lock.archive_lock(self.store.path):
            self.assertIsNone(binding.capture_attempt_binding(self.store, None, self.adapter,
                self.job, RAW, SHA, IDENTITY["notebook"], self.session.inventory()))

    def test_email_and_route_are_not_subject(self):
        with lock.archive_lock(self.store.path):
            self.session.ident.pop("subject")
            self.assertIsNone(self.capture())
            self.session.ident["subject"] = IDENTITY["account_email"]
            self.assertIsNone(self.capture())
            self.session.ident["subject"] = IDENTITY["subject"]
            self.assertIsNone(self.capture(adapter=object()))
        self.assertEqual(self.db.execute("SELECT count(*) FROM checkpoints").fetchone()[0], 0)

    def test_inventory_incomplete_duplicate_or_wrong_owner(self):
        with lock.archive_lock(self.store.path):
            inventory = self.session.inventory()
            inventory["complete"] = False
            self.assertIsNone(self.capture(inventory=inventory))
            inventory["complete"] = True
            inventory["sources"].append(inventory["sources"][0])
            self.assertIsNone(self.capture(inventory=inventory))
            inventory = self.session.inventory()
            inventory["session"]["subject"] = "other"
            self.assertIsNone(self.capture(inventory=inventory))

    def test_marker_exact_compatible_with_resume_and_no_parent_write(self):
        with lock.archive_lock(self.store.path):
            b = self.capture()
            self.assertIsNotNone(b)
            self.assertIsNone(self.packet(b, prior=["other"]))
            packet = self.packet(b)
            self.assertEqual(json.loads(packet["marker"]), dict(version=1, archive_instance="archive-A",
                job_id=1, segment="SEG-001", revision=1, title=TITLE, masking_policy=3,
                snapshot_sha256=SHA, issuer=IDENTITY["issuer"], account_subject=IDENTITY["subject"],
                notebook_id=IDENTITY["notebook"]))
            self.assertEqual(self.db.execute("SELECT count(*) FROM checkpoints").fetchone()[0], 0)
            self.assertFalse(b.valid(committed=True))

    def test_same_email_subject_rebind_and_scope_expiry(self):
        with lock.archive_lock(self.store.path):
            b = self.capture()
            self.simulate_commit(b)
            self.assertTrue(b.valid(committed=True))
            self.session.ident["subject"] = "fixture-subject-B"
            self.assertFalse(b.valid(committed=True))
            self.session.ident["subject"] = IDENTITY["subject"]
            self.session.active = False
            self.assertFalse(b.valid(committed=True))
            self.session.active = True
            self.assertTrue(b.valid(committed=True))
        self.assertFalse(b.valid(committed=True))

    def test_setting_snapshot_and_revision_change(self):
        with lock.archive_lock(self.store.path):
            b = self.capture()
            self.simulate_commit(b)
            self.db.execute("UPDATE settings SET value=? WHERE key='notebook_id'", (json.dumps("notebook-B"),))
            self.assertFalse(b.valid(committed=True))
            self.db.execute("UPDATE settings SET value=? WHERE key='notebook_id'", (json.dumps("notebook-A"),))
            self.db.execute("UPDATE outbound_revisions SET snapshot=?", (b"changed",))
            self.assertFalse(b.valid(committed=True))
            self.db.execute("UPDATE outbound_revisions SET snapshot=?", (RAW,))
            self.db.execute("UPDATE segments SET revision=2")
            self.assertFalse(b.valid(committed=True))

    def test_marker_retained_blocks_new_claim_and_tampering(self):
        with lock.archive_lock(self.store.path):
            b = self.capture()
            self.simulate_commit(b)
            self.db.execute("UPDATE checkpoints SET value='{}'")
            self.assertFalse(b.valid(committed=True))
            self.db.execute("UPDATE sync_jobs SET stage='pending',prior_source_ids=NULL")
            self.assertIsNone(self.capture())

    def test_missing_archive_instance_and_unwritable_notebook_hold(self):
        with lock.archive_lock(self.store.path):
            self.db.execute("DELETE FROM settings WHERE key='archive_instance_id'")
            self.assertIsNone(self.capture())
            self.db.execute("INSERT INTO settings VALUES('archive_instance_id',?)", (json.dumps("archive-A"),))
            self.db.execute("UPDATE settings SET value=? WHERE key='notebook_identity'", (json.dumps(dict(id="notebook-A", account=IDENTITY["account_email"], can_write=False)),))
            self.assertIsNone(self.capture())


if __name__ == "__main__":
    unittest.main()
