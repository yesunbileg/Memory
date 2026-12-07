"""Test the opt-in trust boundary without needing a compiled Rust verifier."""
import hashlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from ai_memory import rust_runtime_trust as trust

if sys.platform == "linux":
    import fcntl


@unittest.skipUnless(sys.platform == "linux" and os.uname().machine == "x86_64", "Linux x86_64")
class NativeTrustRoute(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.helper = self.root / "trusted-helper"
        shutil.copyfile(sys.executable, self.helper)
        self.helper.chmod(0o700)
        self.helper_pin = hashlib.sha256(self.helper.read_bytes()).hexdigest()
        self.bundle = self.root / "never-opened-by-python.tar"
        self.digest = "b" * 64
        self.commit = "a" * 40
        self.receipt = {
            "archive_sha256": self.digest,
            "commit": self.commit,
            "format_version": 1,
            "rust_version": "rustc 1.85.0 fixture",
            "os": "linux",
            "architecture": "x86_64",
            "binaries": [
                {"name": name, "bytes": 4, "sha256": "c" * 64}
                for name in trust._RUNTIME_FORMATS[1]
            ],
        }

    def call(self, **overrides):
        pins = dict(
            expected_sha256=self.digest,
            expected_commit=self.commit,
            native_verifier=self.helper,
            native_verifier_sha256=self.helper_pin,
        )
        pins.update(overrides)
        return trust.verify_runtime_bundle(self.bundle, **pins)

    def success(self):
        return subprocess.CompletedProcess([], 0, json.dumps(self.receipt).encode() + b"\n", b"")

    def probe(self):
        return subprocess.CompletedProcess([], 0, trust._NATIVE_PROTOCOL, b"")

    def test_success_uses_same_sealed_pin_without_python_archive_parse(self):
        seen = []

        def invoke(args, **kwargs):
            fd, = kwargs["pass_fds"]
            self.assertEqual(kwargs["executable"], f"/proc/self/fd/{fd}")
            self.assertEqual(kwargs["env"], {"PATH": os.defpath, "LC_ALL": "C.UTF-8"})
            self.assertEqual(os.fstat(fd).st_mode & 0o777, 0o500)
            self.assertEqual(fcntl.fcntl(fd, getattr(fcntl, "F_GET_SEALS", 1034)) & 15, 15)
            self.assertEqual(hashlib.sha256(os.pread(fd, os.fstat(fd).st_size, 0)).hexdigest(),
                             self.helper_pin)
            seen.append(fd)
            if len(seen) == 1:
                self.assertEqual(args[1:], ["--runtime-verify-protocol"])
                self.helper.unlink()  # The next call must not reopen this path.
                return self.probe()
            self.assertEqual(args[1:], [str(self.bundle), self.digest, self.commit])
            return self.success()

        with patch.object(subprocess, "run", side_effect=invoke), patch.object(
            trust, "_verify_contents", side_effect=AssertionError("Python parsed archive")
        ), patch.object(trust, "_authenticate_copy", side_effect=AssertionError("Python read archive")):
            verified = self.call()
        self.assertEqual(seen[0], seen[1])
        self.assertEqual(verified.archive_sha256, self.digest)
        self.assertEqual(verified.commit, self.commit)
        self.assertEqual(tuple(b.name for b in verified.binaries), trust._RUNTIME_FORMATS[1])
        with self.assertRaises(OSError):
            os.fstat(seen[0])

    def test_bad_helper_pin_and_unsafe_paths_never_execute(self):
        link = self.root / "link"
        link.symlink_to(self.helper)
        cases = [
            ({"native_verifier_sha256": "0" * 64}, "runtime_native_verifier_digest_mismatch"),
            ({"native_verifier_sha256": None}, "invalid_native_verifier_pin"),
            ({"native_verifier": None}, "invalid_native_verifier_pin"),
            ({"native_verifier": link}, "runtime_native_verifier_unavailable"),
            ({"native_verifier": Path("relative")}, "runtime_native_verifier_unavailable"),
        ]
        with patch.object(subprocess, "run") as run:
            for kwargs, code in cases:
                with self.subTest(kwargs=kwargs), self.assertRaisesRegex(trust.RuntimeTrustError, f"^{code}$"):
                    self.call(**kwargs)
            self.helper.chmod(0o722)
            with self.assertRaisesRegex(trust.RuntimeTrustError, "^runtime_native_verifier_unavailable$"):
                self.call()
            run.assert_not_called()

    def test_wrong_protocol_and_native_refusal_never_fallback(self):
        outcomes = [
            ([subprocess.CompletedProcess([], 0, b"old\n", b"")],
             "runtime_native_verifier_protocol_mismatch"),
            ([self.probe(), subprocess.CompletedProcess([], 1, b"", b"runtime_digest_mismatch\n")],
             "runtime_digest_mismatch"),
            ([self.probe(), subprocess.CompletedProcess([], 1, b"", b"private/path\n")],
             "runtime_native_verifier_failed"),
            ([self.probe(), subprocess.CompletedProcess([], 0, b"{}\n", b"unexpected")],
             "runtime_native_verifier_failed"),
            ([self.probe(), subprocess.TimeoutExpired([], 120)], "runtime_native_verifier_unavailable"),
        ]
        with patch.object(trust, "_verify_contents", side_effect=AssertionError("fallback")):
            for responses, code in outcomes:
                with self.subTest(code=code), patch.object(subprocess, "run", side_effect=responses) as run:
                    with self.assertRaisesRegex(trust.RuntimeTrustError, f"^{code}$"):
                        self.call()
                    self.assertEqual(run.call_count, len(responses))

    def test_invalid_receipts_refuse(self):
        valid = self.success().stdout
        cases = [
            valid.replace(self.digest.encode(), b"0" * 64),
            valid.replace(self.commit.encode(), b"0" * 40),
            valid.replace(b'"format_version": 1', b'"format_version": true'),
            valid.replace(b'"bytes": 4', b'"bytes": true'),
            valid.replace(b'"bytes": 4', b'"bytes": 33554433'),
            valid.replace(b'"name": "memory-rust-catalog"', b'"name": "../escape"'),
            valid.replace(b'"architecture": "x86_64"', b'"architecture": "aarch64"'),
            valid.replace(b'"format_version": 1', b'"format_version": 1, "format_version": 1'),
            valid.replace(b'"bytes": 4', b'"bytes": 4, "bytes": 4'),
            valid.replace(b'{', b'{"extra": 1,', 1),
            valid + b"{}\n",
            b"x" * (trust._MAX_MANIFEST + 1) + b"\n",
            b"\xff\n",
        ]
        for data in cases:
            result = subprocess.CompletedProcess([], 0, data, b"")
            with self.subTest(data=data[:100]), patch.object(subprocess, "run", side_effect=[self.probe(), result]):
                with self.assertRaisesRegex(trust.RuntimeTrustError, "^invalid_runtime_native_receipt$"):
                    self.call()

    def test_invalid_archive_pins_precede_native_execution(self):
        with patch.object(subprocess, "run") as run:
            with self.assertRaisesRegex(trust.RuntimeTrustError, "^invalid_trust_pin$"):
                self.call(expected_sha256="bad")
            run.assert_not_called()


if __name__ == "__main__":
    unittest.main()
