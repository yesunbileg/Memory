"""Test the opt-in trust boundary without needing a compiled Rust verifier."""
import hashlib
import io
import json
import os
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from ai_memory import rust_runtime_install as install
from ai_memory import rust_runtime_trust as trust

if sys.platform == "linux":
    import fcntl


@unittest.skipUnless(sys.platform == "linux" and os.uname().machine == "x86_64", "Linux x86_64")
class NativeTrustRoute(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.root.chmod(0o700)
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


    def stage_fixture(self, version=1):
        payloads = {
            name: b"\x7fELF" + name.encode() * (40 if i == 0 else 1)
            for i, name in enumerate(trust._RUNTIME_FORMATS[version])
        }
        manifest = {
            "commit": self.commit,
            "format_version": version,
            "rust_version": "rustc 1.85.0 fixture",
            "os": "linux",
            "architecture": "x86_64",
            "binaries": [
                {"name": name, "bytes": len(data), "sha256": hashlib.sha256(data).hexdigest()}
                for name, data in payloads.items()
            ],
        }
        manifest_data = json.dumps(manifest, sort_keys=True, indent=2).encode() + b"\n"
        self.bundle = self.root / f"stage-{version}.tar"
        with tarfile.open(self.bundle, "w:") as out:
            for name, data, mode in [("manifest.json", manifest_data, 0o644)] + [
                ("bin/" + name, data, 0o755) for name, data in payloads.items()
            ]:
                info = tarfile.TarInfo(name)
                info.mode, info.size = mode, len(data)
                out.addfile(info, io.BytesIO(data))
        self.bundle.chmod(0o600)
        self.digest = hashlib.sha256(self.bundle.read_bytes()).hexdigest()
        with tarfile.open(self.bundle, "r:") as source:
            members = source.getmembers()
        plan = {
            "receipt": {"archive_sha256": self.digest, **manifest},
            "manifest_bytes": members[0].size,
            "archive_bytes": self.bundle.stat().st_size,
            "offsets": [member.offset_data for member in members[1:]],
        }
        return plan, payloads

    def stage_responses(self, plan):
        return [
            subprocess.CompletedProcess([], 0, trust._STAGE_PLAN_PROTOCOL, b""),
            subprocess.CompletedProcess([], 0, json.dumps(plan).encode() + b"\n", b""),
        ]

    def stage_install(self, destination, **overrides):
        pins = dict(
            expected_sha256=self.digest,
            expected_commit=self.commit,
            native_verifier=self.helper,
            native_verifier_sha256=self.helper_pin,
            native_stage_plan=True,
        )
        pins.update(overrides)
        return install.install_runtime_bundle(self.bundle, destination, **pins)

    def test_stage_plan_drives_real_private_copy_without_tar_reparse(self):
        private = self.root / "private"
        private.mkdir(mode=0o700)
        for version in (1, 2):
            with self.subTest(version=version):
                plan, payloads = self.stage_fixture(version)
                portable, staged = private / f"portable-{version}", private / f"staged-{version}"
                required = 2 if version == 2 else None
                expected = install.install_runtime_bundle(
                    self.bundle, portable, expected_sha256=self.digest,
                    expected_commit=self.commit, required_format=required,
                )
                with patch.object(subprocess, "run", side_effect=self.stage_responses(plan)) as run, patch.object(
                    install, "_populate", side_effect=AssertionError("Python tar staging")
                ), patch.object(install, "_member", side_effect=AssertionError("Python tar header")), patch.object(
                    trust, "_verify_contents", side_effect=AssertionError("Python archive parse")
                ):
                    actual = self.stage_install(staged, required_format=required)
                self.assertEqual(actual, expected)
                self.assertEqual(run.call_count, 2)
                self.assertEqual(run.call_args_list[0].args[0][1:], ["--runtime-stage-plan-protocol"])
                self.assertEqual(run.call_args_list[1].args[0][1:], [
                    "--runtime-stage-plan", str(self.bundle), self.digest, self.commit
                ])
                self.assertEqual(run.call_args_list[0].kwargs["pass_fds"], run.call_args_list[1].kwargs["pass_fds"])
                for name, payload in payloads.items():
                    target = staged / "bin" / name
                    self.assertEqual(target.read_bytes(), payload)
                    self.assertEqual(target.stat().st_mode & 0o777, 0o500)
                    self.assertEqual(target.read_bytes(), (portable / "bin" / name).read_bytes())
                self.assertEqual((staged / "manifest.json").read_bytes(), (portable / "manifest.json").read_bytes())
                self.assertEqual((staged / "manifest.json").stat().st_mode & 0o777, 0o400)
                self.assertEqual(staged.stat().st_mode & 0o777, 0o700)
                self.assertEqual((staged / "bin").stat().st_mode & 0o777, 0o700)
        pins = list(private.glob("trusted-*.pin"))
        self.assertEqual(len(pins), 1)
        self.assertEqual(pins[0].stat().st_mode & 0o777, 0o400)

    def test_stage_plan_receipt_refuses_invalid_shape_offsets_and_pins(self):
        plan, _ = self.stage_fixture()
        private = self.root / "private"
        private.mkdir(mode=0o700)
        valid = json.dumps(plan).encode() + b"\n"
        mutations = [
            {**plan, "extra": 1},
            {**plan, "manifest_bytes": True},
            {**plan, "manifest_bytes": 16385},
            {**plan, "archive_bytes": plan["archive_bytes"] + 10240},
            {**plan, "offsets": plan["offsets"][:-1]},
            {**plan, "offsets": [True, *plan["offsets"][1:]]},
            {**plan, "offsets": [plan["offsets"][0] + 1, *plan["offsets"][1:]]},
            {**plan, "offsets": list(reversed(plan["offsets"]))},
            {**plan, "receipt": {**plan["receipt"], "archive_sha256": "0" * 64}},
            {**plan, "receipt": {**plan["receipt"], "commit": "0" * 40}},
        ]
        bad_bytes = [json.dumps(x).encode() + b"\n" for x in mutations]
        bad_bytes += [b'{"offsets": [],' + valid[1:], valid + b"{}\n", b"\xff\n"]
        for data in bad_bytes:
            with self.subTest(data=data[:80]), patch.object(subprocess, "run", side_effect=[
                self.stage_responses(plan)[0], subprocess.CompletedProcess([], 0, data, b"")
            ]):
                with self.assertRaisesRegex(trust.RuntimeTrustError, "^invalid_runtime_native_stage_plan$"):
                    self.stage_install(private / "not-published")
            self.assertEqual(list(private.iterdir()), [])

    def test_stage_plan_requires_independent_pin_and_capability_no_fallback(self):
        self.stage_fixture()
        private = self.root / "private"
        private.mkdir(mode=0o700)
        with patch.object(subprocess, "run") as run:
            with self.assertRaisesRegex(trust.RuntimeTrustError, "^invalid_native_verifier_pin$"):
                self.stage_install(private / "no-pin", native_verifier_sha256=None)
            with self.assertRaisesRegex(trust.RuntimeTrustError, "^runtime_native_verifier_digest_mismatch$"):
                self.stage_install(private / "wrong-pin", native_verifier_sha256="0" * 64)
            run.assert_not_called()
        with patch.object(subprocess, "run", return_value=self.probe()), patch.object(
            install, "verify_runtime_bundle", side_effect=AssertionError("fallback")
        ):
            with self.assertRaisesRegex(trust.RuntimeTrustError, "^runtime_native_verifier_protocol_mismatch$"):
                self.stage_install(private / "old-protocol")
        self.assertEqual(list(private.iterdir()), [])

    def test_stage_plan_reauthenticates_and_refuses_swapped_archive(self):
        plan, _ = self.stage_fixture()
        private = self.root / "private"
        private.mkdir(mode=0o700)
        original = install._plan_runtime_bundle

        def plan_then_swap(*args, **kwargs):
            result = original(*args, **kwargs)
            with self.bundle.open("r+b") as target:
                target.seek(-1, os.SEEK_END)
                target.write(b"x")
            return result

        with patch.object(subprocess, "run", side_effect=self.stage_responses(plan)), patch.object(
            install, "_plan_runtime_bundle", side_effect=plan_then_swap
        ):
            with self.assertRaisesRegex(trust.RuntimeTrustError, "^runtime_digest_mismatch$"):
                self.stage_install(private / "not-published")
        self.assertEqual(list(private.iterdir()), [])

    def test_stage_plan_length_and_payload_digest_refusals_cleanup(self):
        plan, _ = self.stage_fixture()
        private = self.root / "private"
        private.mkdir(mode=0o700)
        shifted = {
            **plan,
            "manifest_bytes": plan["manifest_bytes"] + 10240,
            "archive_bytes": plan["archive_bytes"] + 10240,
            "offsets": [offset + 10240 for offset in plan["offsets"]],
        }
        with patch.object(subprocess, "run", side_effect=self.stage_responses(shifted)):
            with self.assertRaisesRegex(trust.RuntimeTrustError, "^invalid_runtime_native_stage_plan$"):
                self.stage_install(private / "bad-length")
        plan["receipt"]["binaries"][1]["sha256"] = "0" * 64
        with patch.object(subprocess, "run", side_effect=self.stage_responses(plan)):
            with self.assertRaisesRegex(trust.RuntimeTrustError, "^runtime_binary_digest_mismatch$"):
                self.stage_install(private / "bad-digest")
        self.assertEqual(list(private.iterdir()), [])

    def test_stage_plan_no_clobber_and_write_failure_cleanup(self):
        plan, _ = self.stage_fixture()
        private = self.root / "private"
        private.mkdir(mode=0o700)
        existing = private / "existing"
        existing.write_bytes(b"untouched")
        with patch.object(subprocess, "run", side_effect=self.stage_responses(plan)):
            with self.assertRaisesRegex(install.RuntimeInstallError, "^runtime_destination_exists$"):
                self.stage_install(existing)
        original = install._write_file

        def fail_second(source, size, directory, name, mode, **kwargs):
            if name == trust._RUNTIME_FORMATS[1][1]:
                raise OSError("synthetic write failure")
            return original(source, size, directory, name, mode, **kwargs)

        with patch.object(subprocess, "run", side_effect=self.stage_responses(plan)), patch.object(
            install, "_write_file", side_effect=fail_second
        ):
            with self.assertRaisesRegex(install.RuntimeInstallError, "^runtime_install_failed$"):
                self.stage_install(private / "write-failure")
        self.assertEqual(list(private.iterdir()), [existing])
        self.assertEqual(existing.read_bytes(), b"untouched")

if __name__ == "__main__":
    unittest.main()
