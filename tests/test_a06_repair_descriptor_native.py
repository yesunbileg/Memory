"""Ordinary repair descriptor admission via the bundled Rust host."""

import hashlib
import json
import os
import shutil
import struct
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from ai_memory import _native_helpers, native, rust_catalog
from ai_memory.diagnostics import PublicInputError

HELPER = os.environ.get("AI_MEMORY_RUST_NATIVE_DISCOVERY_TEST_BIN")
ARCHIVE = "a" * 32
EXTENSION = "b" * 32


def frame(body):
    return struct.pack("=I", len(body)) + body


@unittest.skipUnless(
    HELPER and sys.platform == "linux" and os.geteuid() != 0,
    "compiled Linux helper and non-root user required",
)
class TestRepairDescriptorNative(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name).resolve()
        self.binary = self.root / "memory-rust-native-discovery"
        shutil.copy2(HELPER, self.binary)
        self.digest = hashlib.sha256(self.binary.read_bytes()).hexdigest()
        self.helper = (str(self.binary), self.digest)
        self.content = native._json_artifact(native._normal_pair(ARCHIVE))

    def invoke(self, request, digest=None):
        result = subprocess.run(
            [
                str(self.binary),
                "--ordinary-repair-descriptor",
                self.digest if digest is None else digest,
            ],
            input=request,
            capture_output=True,
            timeout=10,
        )
        self.assertEqual((result.returncode, result.stderr), (0, b""))
        return result.stdout

    def test_framed_descriptor_exact_bytes_and_refusals(self):
        expected = f"{ARCHIVE} {hashlib.sha256(self.content).hexdigest()}\n".encode()
        self.assertEqual(self.invoke(frame(self.content)), expected)
        self.assertEqual(self.invoke(frame(self.content)), expected)
        changed = [
            self.content + b" ",
            self.content.replace(b'"schema": 2', b'"schema": 3'),
            self.content.replace(b'"transport": "native"', b'"transport": "http"'),
            self.content.replace(b"org.ai_memory.archive_", b"org.ai_memory.connect_"),
            self.content.replace(b'"schema": 2', b'"schema": 2, "schema": 2'),
            self.content.replace(ARCHIVE.encode(), b"A" * 32),
            b"{}",
            b"\xff",
        ]
        for content in changed:
            with self.subTest(content=content):
                self.assertEqual(self.invoke(frame(content)), b"descriptor_refused\n")
        for malformed in (b"", frame(self.content)[:-1], frame(self.content) + b"x",
                          struct.pack("=I", 65_537)):
            with self.subTest(malformed=malformed):
                self.assertEqual(self.invoke(malformed), b"descriptor_refused\n")
        self.assertEqual(self.invoke(frame(self.content), "f" * 64), b"descriptor_refused\n")

    def test_selected_native_refusal_never_retries_python_parser(self):
        descriptor = self.root / "extension-connection.json"
        descriptor.write_bytes(self.content)
        descriptor.chmod(0o600)
        run = rust_catalog._run_local_rust

        def forged(command, **kwargs):
            if command[1] == "--ordinary-repair-descriptor":
                return f"{ARCHIVE} {'f' * 64}\n".encode()
            return run(command, **kwargs)

        with patch.object(rust_catalog, "_run_local_rust", side_effect=forged):
            with patch.object(native.json, "loads", side_effect=AssertionError("legacy parse")):
                with self.assertRaisesRegex(PublicInputError, "stored archive identity"):
                    native._stored_repair_identity(descriptor, self.helper)
        self.assertEqual(descriptor.read_bytes(), self.content)

    def test_actual_registration_repair_routes_to_native_and_checks_origin(self):
        db, profile = self.root / "archive.sqlite", self.root / "browser"
        with patch.object(
            _native_helpers,
            "bundled_helper",
            side_effect=lambda name: self.binary if name == "memory-rust-native-discovery" else None,
        ):
            registered = native.register(db, EXTENSION, "chromium", profile)
            descriptor = Path(registered["connection_file"])
            stored = descriptor.read_bytes()
            manifest_root = profile / "NativeMessagingHosts"
            pair = json.loads(stored)
            manifest = manifest_root / (pair["native_host"] + ".json")
            files = [descriptor, descriptor.parent / "host", descriptor.parent / "discovery",
                     *manifest_root.glob("*.json")]

            def snapshot():
                return {path: path.read_bytes() for path in files}

            before = snapshot()
            original_loads = json.loads
            original_run = rust_catalog._run_local_rust
            calls = []

            def poison_legacy(value, *args, **kwargs):
                if value == stored:
                    raise AssertionError("stored descriptor must be parsed by Rust")
                return original_loads(value, *args, **kwargs)

            def observe(command, **kwargs):
                if command[1] == "--ordinary-repair-descriptor":
                    calls.append(kwargs["request"])
                return original_run(command, **kwargs)

            with patch.object(native.json, "loads", side_effect=poison_legacy):
                with patch.object(rust_catalog, "_run_local_rust", side_effect=observe):
                    repaired = native.register(db, EXTENSION, "chromium", profile, repair=True)
            self.assertEqual(calls, [frame(stored)])
            self.assertEqual(repaired, registered)
            self.assertEqual(snapshot(), before)

            # Receipt identity cannot override the exact original descriptor.
            wrong = "c" * 32

            def forged_identity(command, **kwargs):
                if command[1] == "--ordinary-repair-descriptor":
                    return f"{wrong} {hashlib.sha256(stored).hexdigest()}\n".encode()
                return original_run(command, **kwargs)

            with patch.object(rust_catalog, "_run_local_rust", side_effect=forged_identity):
                with self.assertRaises(PublicInputError):
                    native.register(db, EXTENSION, "chromium", profile, repair=True)
            self.assertEqual(snapshot(), before)

            data = json.loads(manifest.read_bytes())
            data["allowed_origins"] = ["chrome-extension://" + "c" * 32 + "/"]
            manifest.write_bytes(native._json_artifact(data))
            before = snapshot()
            with self.assertRaises(PublicInputError):
                native.register(db, EXTENSION, "chromium", profile, repair=True)
            self.assertEqual(snapshot(), before)

    def test_absent_helper_preserves_exact_legacy_validation(self):
        descriptor = self.root / "extension-connection.json"
        descriptor.write_bytes(self.content)
        descriptor.chmod(0o600)
        self.assertEqual(native._stored_repair_identity(descriptor), (ARCHIVE, self.content))
        descriptor.write_bytes(self.content + b" ")
        with self.assertRaises(PublicInputError):
            native._stored_repair_identity(descriptor)


if __name__ == "__main__":
    unittest.main()
