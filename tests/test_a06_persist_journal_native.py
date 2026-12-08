"""Executable parity for ordinary identity reads with retained PERSIST journals."""

import hashlib
import json
import os
import sqlite3
import struct
import subprocess
import sys
import tempfile
import unittest
from contextlib import closing
from pathlib import Path

ARCHIVE = "a" * 32
ORIGIN = "chrome-extension://" + "b" * 32 + "/"
ROOT = Path(__file__).resolve().parents[1]
HELPER = os.environ.get("AI_MEMORY_RUST_NATIVE_DISCOVERY_TEST_BIN")


def frame(packet):
    body = json.dumps(packet, separators=(",", ":")).encode()
    return struct.pack("=I", len(body)) + body


@unittest.skipUnless(
    HELPER and sys.platform == "linux" and os.geteuid() != 0,
    "compiled Linux helper and non-root user required",
)
class TestPersistJournalNative(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name).resolve()
        self.db = self.root / "archive.sqlite"
        self.journal = Path(str(self.db) + "-journal")
        self.env = {**os.environ, "PYTHONPATH": str(ROOT / "src")}
        self.helper = Path(HELPER).resolve()
        self.digest = hashlib.sha256(self.helper.read_bytes()).hexdigest()
        with closing(sqlite3.connect(self.db)) as db, db:
            self.assertEqual(db.execute("PRAGMA journal_mode=PERSIST").fetchone(), ("persist",))
            db.execute("CREATE TABLE settings(key TEXT PRIMARY KEY, value TEXT)")
            db.execute(
                "INSERT INTO settings VALUES (?,?)", ("archive_instance_id", json.dumps(ARCHIVE))
            )
        self.db.chmod(0o600)
        self.journal.chmod(0o600)
        self.assert_cold()
        self.check = frame({"op": "check", "archive_instance_id": ARCHIVE})

    def assert_cold(self):
        self.assertGreaterEqual(self.journal.stat().st_size, 512)
        self.assertEqual(self.journal.read_bytes()[:28], bytes(28))
        self.assertEqual(self.db.read_bytes()[18:20], b"\x01\x01")

    def invoke(self, mode, packet, *, legacy=False, fallback=False, origin=ORIGIN):
        interpreter = sys.executable if fallback else str(self.root / "no-python")
        args = [str(self.helper), "--ordinary-native-stdio", mode, self.digest, interpreter]
        if legacy:
            args = [sys.executable, "-m", "ai_memory.native"]
            if mode == "discover":
                args.append("--discover")
        args += [str(self.db), ARCHIVE, ORIGIN, origin]
        result = subprocess.run(
            args, input=packet, capture_output=True, env=self.env, timeout=12
        )
        self.assertEqual((result.returncode, result.stderr), (0, b""))
        self.assertGreaterEqual(len(result.stdout), 4)
        self.assertEqual(struct.unpack("=I", result.stdout[:4])[0], len(result.stdout) - 4)
        return result.stdout

    def snapshot(self):
        result = []
        for p in sorted(self.root.iterdir()):
            info = p.lstat()
            content = os.readlink(p) if p.is_symlink() else p.read_bytes()
            result.append(
                (p.name, content, info.st_ino, info.st_mode, info.st_size,
                 info.st_nlink, info.st_mtime_ns, info.st_ctime_ns)
            )
        return result

    def repair(self):
        result = subprocess.run(
            [str(self.helper), "--ordinary-repair-check", str(self.db), ARCHIVE, self.digest],
            capture_output=True, env=self.env, timeout=12,
        )
        self.assertEqual((result.returncode, result.stderr), (0, b""))
        return result.stdout

    def test_cold_discover_check_and_refusals(self):
        before = self.snapshot()
        ok = {"status": "ok", "service": "ai-memory", "schema": 2, "archive_instance_id": ARCHIVE}
        cases = [
            ("discover", frame({"op": "discover"}), ORIGIN, ok),
            ("paired", self.check, ORIGIN, ok),
            (
                "paired", frame({"op": "check", "archive_instance_id": "c" * 32}),
                ORIGIN, {"error": "archive_changed"},
            ),
            (
                "paired", self.check, "chrome-extension://" + "c" * 32 + "/",
                {"error": "unauthorized"},
            ),
            (
                "discover", frame({"op": "discover", "extra": 1}), ORIGIN,
                {"error": "invalid_payload"},
            ),
            ("paired", struct.pack("=I", 10) + b"{}", ORIGIN, {"error": "invalid_payload"}),
        ]
        for mode, packet, origin, expected in cases:
            with self.subTest(mode=mode, packet=packet):
                actual = self.invoke(mode, packet, origin=origin)
                self.assertEqual(actual, self.invoke(mode, packet, origin=origin, legacy=True))
                self.assertEqual(json.loads(actual[4:]), expected)
        self.assertEqual(self.repair(), b"identity_ok\n")
        self.assertEqual(self.snapshot(), before)

    def test_active_journal_declines_to_cooperative_fallback(self):
        with closing(sqlite3.connect(self.db)) as writer:
            writer.execute("PRAGMA journal_mode=PERSIST")
            writer.execute("BEGIN IMMEDIATE")
            writer.execute("UPDATE settings SET value=?", (json.dumps("c" * 32),))
            self.assertNotEqual(self.journal.read_bytes()[:28], bytes(28))
            before = self.snapshot()
            self.assertEqual(
                json.loads(self.invoke("paired", self.check)[4:]), {"error": "archive_unavailable"}
            )
            self.assertEqual(self.repair(), b"legacy_layout\n")
            self.assertEqual(
                self.invoke("paired", self.check, fallback=True),
                self.invoke("paired", self.check, legacy=True),
            )
            self.assertEqual(self.snapshot(), before)
            writer.rollback()
        self.assert_cold()
        self.assertEqual(self.repair(), b"identity_ok\n")

    def test_cold_journal_changed_archive_refuses(self):
        with closing(sqlite3.connect(self.db)) as db, db:
            db.execute("PRAGMA journal_mode=PERSIST")
            db.execute("UPDATE settings SET value=?", (json.dumps("c" * 32),))
        self.assert_cold()
        before = self.snapshot()
        actual = self.invoke("paired", self.check)
        self.assertEqual(actual, self.invoke("paired", self.check, legacy=True))
        self.assertEqual(json.loads(actual[4:]), {"error": "archive_changed"})
        self.assertEqual(self.repair(), b"identity_changed\n")
        self.assertEqual(self.snapshot(), before)

    def test_symlink_journal_refuses_before_sqlite(self):
        other = self.root / "other"
        self.journal.rename(other)
        self.journal.symlink_to(other)
        before = self.snapshot()
        self.assertEqual(
            json.loads(self.invoke("paired", self.check)[4:]), {"error": "archive_changed"}
        )
        self.assertEqual(self.repair(), b"identity_changed\n")
        self.assertEqual(self.snapshot(), before)


if __name__ == "__main__":
    unittest.main()
