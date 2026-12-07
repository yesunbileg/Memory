"""Framed ordinary host parity for a retained empty SQLite rollback journal."""
import hashlib
import json
import os
import sqlite3
import struct
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ARCHIVE = "a" * 32
ORIGIN = "chrome-extension://" + "b" * 32 + "/"
ROOT = Path(__file__).resolve().parents[1]
HELPER = os.environ.get("AI_MEMORY_RUST_NATIVE_DISCOVERY_TEST_BIN")


def frame(packet):
    body = json.dumps(packet, separators=(",", ":")).encode()
    return struct.pack("=I", len(body)) + body


@unittest.skipUnless(HELPER and sys.platform == "linux", "compiled Linux helper required")
class TestEmptyJournalNative(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.db = self.root / "archive.sqlite"
        self.journal = Path(str(self.db) + "-journal")
        self.env = {**os.environ, "PYTHONPATH": str(ROOT / "src")}
        self.helper = Path(HELPER).resolve()
        self.digest = hashlib.sha256(self.helper.read_bytes()).hexdigest()
        with sqlite3.connect(self.db) as db:
            self.assertEqual(db.execute("PRAGMA journal_mode=TRUNCATE").fetchone(), ("truncate",))
            db.execute("CREATE TABLE settings(key TEXT PRIMARY KEY, value TEXT)")
            db.execute(
                "INSERT INTO settings VALUES (?,?)", ("archive_instance_id", json.dumps(ARCHIVE))
            )
        db.close()
        self.db.chmod(0o600)
        self.journal.chmod(0o600)
        self.assertEqual(self.journal.stat().st_size, 0)
        self.assertEqual(self.db.read_bytes()[18:20], b"\x01\x01")

    def invoke(self, mode, packet, *, legacy=False, fallback=False, origin=ORIGIN):
        interpreter = sys.executable if fallback else str(self.root / "no-python")
        args = [str(self.helper), "--ordinary-native-stdio", mode, self.digest, interpreter]
        if legacy:
            args = [sys.executable, "-m", "ai_memory.native"]
            if mode == "discover":
                args += ["--discover"]
        args += [str(self.db), ARCHIVE, ORIGIN, origin]
        result = subprocess.run(
            args, input=packet, capture_output=True, env=self.env, timeout=12
        )
        self.assertEqual((result.returncode, result.stderr), (0, b""))
        self.assertGreaterEqual(len(result.stdout), 4)
        self.assertEqual(struct.unpack("=I", result.stdout[:4])[0], len(result.stdout) - 4)
        return result.stdout

    def snapshot(self):
        return [
            (p.name, p.read_bytes(), p.stat().st_ino, p.stat().st_mtime_ns, p.stat().st_ctime_ns)
            for p in sorted(self.root.iterdir())
        ]

    def test_discover_check_and_refusals_without_python(self):
        before = self.snapshot()
        check = {"op": "check", "archive_instance_id": ARCHIVE}
        expected = {
            "status": "ok", "service": "ai-memory", "schema": 2,
            "archive_instance_id": ARCHIVE,
        }
        cases = [
            ("discover", frame({"op": "discover"}), ORIGIN, expected),
            ("paired", frame(check), ORIGIN, expected),
            ("paired", frame({**check, "archive_instance_id": "c" * 32}), ORIGIN,
             {"error": "archive_changed"}),
            ("paired", frame(check), "chrome-extension://" + "c" * 32 + "/",
             {"error": "unauthorized"}),
            ("discover", frame({"op": "discover", "extra": 1}), ORIGIN, {"error": "invalid_payload"}),
            ("paired", frame({**check, "op": "discover"}), ORIGIN, {"error": "invalid_payload"}),
            ("paired", struct.pack("=I", 10) + b"{}", ORIGIN, {"error": "invalid_payload"}),
        ]
        for mode, packet, origin, expected in cases:
            with self.subTest(mode=mode, packet=packet):
                actual = self.invoke(mode, packet, origin=origin)
                self.assertEqual(actual, self.invoke(mode, packet, legacy=True, origin=origin))
                self.assertEqual(json.loads(actual[4:]), expected)
        self.assertEqual(self.snapshot(), before)

    def test_active_journal_keeps_cooperative_fallback(self):
        check = frame({"op": "check", "archive_instance_id": ARCHIVE})
        writer = sqlite3.connect(self.db)
        try:
            writer.execute("BEGIN IMMEDIATE")
            writer.execute("UPDATE settings SET value=?", (json.dumps("c" * 32),))
            self.assertGreater(self.journal.stat().st_size, 0)
            before = self.snapshot()
            self.assertEqual(
                json.loads(self.invoke("paired", check)[4:]), {"error": "archive_unavailable"}
            )
            self.assertEqual(
                self.invoke("paired", check, fallback=True), self.invoke("paired", check, legacy=True)
            )
            self.assertEqual(self.snapshot(), before)
        finally:
            writer.rollback()
            writer.close()


if __name__ == "__main__":
    unittest.main()
