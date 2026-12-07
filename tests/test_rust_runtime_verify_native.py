"""Standalone differential qualification of the native runtime verifier.

Run with MEMORY_RUNTIME_VERIFY_BIN pointing to the built executable.
The fixtures are synthetic; their ELF-looking bytes are never executed.
"""
import dataclasses
import hashlib
import io
import json
import os
from pathlib import Path
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "src"))
sys.path.insert(0, str(ROOT / "scripts"))
from ai_memory import rust_runtime_install as install
from ai_memory import rust_runtime_trust as oracle
from stage_rust_runtime import package

COMMIT = "a" * 40
NAMES = oracle._RUNTIME_FORMATS[2]


def sha(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


class NativeRuntimeVerify(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        candidate = os.environ.get("MEMORY_RUNTIME_VERIFY_BIN")
        if not candidate:
            raise unittest.SkipTest("set MEMORY_RUNTIME_VERIFY_BIN to run native differential tests")
        cls.binary = Path(candidate).resolve()
        if not cls.binary.is_file():
            raise AssertionError("configured verifier binary is absent")

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix=".runtime-verify-test-", dir=ROOT)
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.root.chmod(0o700)
        self.helper = self.root / "trusted-runtime-verifier"
        shutil.copyfile(self.binary, self.helper)
        self.helper.chmod(0o700)
        self.helper_pin = sha(self.helper)
        self.release = self.root / "release"
        self.release.mkdir(mode=0o700)
        for name in NAMES:
            p = self.release / name
            p.write_bytes(b"\x7fELF" + name.encode())
            p.chmod(0o700)

    def bundle(self, version=2):
        path = self.root / f"bundle-{version}.tar"
        package(self.release, path, COMMIT, "rustc 1.85.0 synthetic", format_version=version)
        return path

    def compare(self, path, *, digest=None, commit=COMMIT, reject=False, exact=True):
        if digest is None:
            digest = sha(path)
        before = set(self.root.iterdir())
        try:
            expected = oracle.verify_runtime_bundle(path, expected_sha256=digest, expected_commit=commit)
        except oracle.RuntimeTrustError as exc:
            expected = str(exc)
        actual = subprocess.run(
            [str(self.binary), str(path), digest, commit],
            capture_output=True, text=True, timeout=30,
        )
        try:
            with patch.object(
                oracle, "_verify_contents", side_effect=AssertionError("Python parsed archive")
            ), patch.object(
                oracle, "_authenticate_copy", side_effect=AssertionError("Python read archive")
            ):
                routed = oracle.verify_runtime_bundle(
                    path,
                    expected_sha256=digest,
                    expected_commit=commit,
                    native_verifier=self.helper,
                    native_verifier_sha256=self.helper_pin,
                )
        except oracle.RuntimeTrustError as exc:
            routed = str(exc)
        if isinstance(expected, str):
            self.assertIsInstance(routed, str)
            if exact:
                self.assertEqual(routed, expected)
        else:
            self.assertEqual(routed, expected)
        try:
            with patch.object(
                oracle, "_verify_contents", side_effect=AssertionError("Python parsed archive")
            ), patch.object(
                oracle, "_authenticate_copy", side_effect=AssertionError("Python read archive")
            ):
                planned = oracle._plan_runtime_bundle(
                    path,
                    expected_sha256=digest,
                    expected_commit=commit,
                    native_verifier=self.helper,
                    native_verifier_sha256=self.helper_pin,
                )
        except oracle.RuntimeTrustError as exc:
            planned = str(exc)
        if isinstance(expected, str):
            self.assertIsInstance(planned, str)
            if exact:
                self.assertEqual(planned, expected)
        else:
            self.assertEqual(planned.verified, expected)
            with tarfile.open(path, "r:") as source:
                members = source.getmembers()
            self.assertEqual(planned.manifest_bytes, members[0].size)
            self.assertEqual(planned.archive_bytes, path.stat().st_size)
            self.assertEqual(planned.offsets, tuple(member.offset_data for member in members[1:]))
        self.assertEqual(before, set(self.root.iterdir()), "verifier created filesystem entries")
        if reject:
            self.assertIsInstance(expected, str)
        if isinstance(expected, str):
            self.assertEqual(actual.returncode, 1, actual)
            self.assertEqual(actual.stdout, "")
            self.assertNotIn(str(path), actual.stderr)
            if exact:
                self.assertEqual(actual.stderr.strip(), expected)
        else:
            self.assertEqual(actual.returncode, 0, actual.stderr)
            self.assertEqual(actual.stderr, "")
            self.assertEqual(json.loads(actual.stdout), json.loads(json.dumps(dataclasses.asdict(expected))))

    def rewrite(self, source, name, transform):
        dest = self.root / name
        with tarfile.open(source, "r:") as src, tarfile.open(dest, "w:") as out:
            for idx, member in enumerate(src):
                data = src.extractfile(member).read()
                item = transform(idx, member, data)
                if item is None:
                    continue
                member, data = item
                member.size = len(data)
                out.addfile(member, io.BytesIO(data))
        dest.chmod(0o600)
        return dest

    def test_packager_v1_v2(self):
        for version in (1, 2):
            with self.subTest(version=version):
                archive = self.bundle(version)
                before = archive.read_bytes()
                self.compare(archive)
                self.assertEqual(archive.read_bytes(), before)

    def test_multichunk_binary(self):
        (self.release / NAMES[0]).write_bytes(b"\x7fELF" + b"x" * (2 * 1024 * 1024 + 17))
        self.compare(self.bundle())

    def test_independent_pins(self):
        a = self.bundle()
        for digest, commit in [("b"*64, COMMIT), ("", COMMIT), ("A"*64, COMMIT),
                               (sha(a), "b"*40), (sha(a), "a")]:
            with self.subTest(digest=digest, commit=commit):
                self.compare(a, digest=digest, commit=commit, reject=True)

    def test_manifest_invalid(self):
        a = self.bundle()
        def change(kind, raw):
            m = json.loads(raw)
            if kind == "extra": m["extra"] = 1
            elif kind == "duplicate": return b'{"format_version":2,' + raw.lstrip()[1:]
            elif kind == "entry-duplicate":
                return raw.replace(b'"bytes":', b'"bytes": 4, "bytes":', 1)
            elif kind == "entry-array":
                m["binaries"][0] = [m["binaries"][0][key] for key in ("name", "bytes", "sha256")]
            elif kind == "root-array":
                m = [m[key] for key in ("format_version","commit","rust_version","os","architecture","binaries")]
            elif kind == "missing": del m["binaries"][-1]
            elif kind == "boolean": m["binaries"][0]["bytes"] = True
            elif kind == "float": m["binaries"][0]["bytes"] = float(m["binaries"][0]["bytes"])
            elif kind == "wrong-size": m["binaries"][0]["bytes"] += 1
            elif kind == "oversize": return b" " * 17000
            elif kind == "invalid-utf8": return b"\xff\xff"
            elif kind == "version": m["format_version"] = 3
            elif kind == "platform": m["architecture"] = "aarch64"
            elif kind == "rust-version": m["rust_version"] = "rustc \n"
            elif kind == "name": m["binaries"][0]["name"] = "../escape"
            return json.dumps(m).encode()
        for kind in ("extra","duplicate","entry-duplicate","entry-array","root-array","missing",
                     "boolean","float","wrong-size","oversize","invalid-utf8","version","platform",
                     "rust-version","name"):
            with self.subTest(kind=kind):
                p = self.rewrite(a, kind + ".tar", lambda i,m,d: (m,change(kind,d) if i==0 else d))
                self.compare(p, reject=True)

    def test_member_invalid(self):
        a = self.bundle()
        for kind in ("traversal","absolute","symlink","hardlink","pax","setuid","wrong-mode",
                     "duplicate","missing","hash","not-elf","mtime","uid"):
            def transform(i,m,d):
                if i != 1: return m,d
                if kind == "traversal": m.name = "bin/../escape"
                elif kind == "absolute": m.name = "/escape"
                elif kind == "symlink": m.type,m.linkname = tarfile.SYMTYPE,"/not-read"
                elif kind == "hardlink": m.type,m.linkname = tarfile.LNKTYPE,"manifest.json"
                elif kind == "pax": m.pax_headers = {"comment":"unsupported"}
                elif kind == "setuid": m.mode |= 0o4000
                elif kind == "wrong-mode": m.mode = 0o644
                elif kind == "duplicate": m.name = "manifest.json"
                elif kind == "missing": return None
                elif kind == "hash": d = d[:-1] + bytes([d[-1] ^ 1])
                elif kind == "not-elf": d = b"NOPE" + d[4:]
                elif kind == "mtime": m.mtime = 1
                elif kind == "uid": m.uid = 1
                return m,d
            with self.subTest(kind=kind):
                self.compare(self.rewrite(a,kind+".tar",transform), reject=True)

    def test_archive_padding_and_trailing(self):
        a = self.bundle()
        data = a.read_bytes()
        with tarfile.open(a) as t:
            m = t.next()
            pad = m.offset_data + m.size
        self.assertNotEqual(pad % 512, 0)
        for name, bad in (("padding",data[:pad]+b"x"+data[pad+1:]),
                          ("end",data[:-1]+b"x"),
                          ("trailing",data+b"\0"*10240),
                          ("truncated",data[:-1]),
                          ("second-tar",data+data)):
            with self.subTest(name=name):
                p = self.root / name
                p.write_bytes(bad)
                p.chmod(0o600)
                self.compare(p, reject=True)

    def test_unsafe_source_descriptors(self):
        a = self.bundle()
        digest = sha(a)
        link = self.root / "symlink"
        link.symlink_to(a)
        self.compare(link, digest=digest, reject=True)
        hard = self.root / "hardlink"
        os.link(a, hard)
        self.compare(a, digest=digest, reject=True)
        hard.unlink()
        a.chmod(0o622)
        self.compare(a, digest=digest, reject=True)
        fifo = self.root / "fifo"
        os.mkfifo(fifo, 0o600)
        self.compare(fifo, digest=digest, reject=True)
        self.compare(self.root, digest=digest, reject=True)
        self.compare(self.root/"absent", digest=digest, reject=True)
        oversize = self.root / "oversize"
        with oversize.open("wb") as f:
            f.truncate(oracle._MAX_ARCHIVE + 10240)
        oversize.chmod(0o600)
        self.compare(oversize, digest=digest, reject=True)


    def test_install_native_copy_parity(self):
        private = self.root / "private"
        private.mkdir(mode=0o700)
        for version in (1, 2):
            with self.subTest(version=version):
                archive = self.bundle(version)
                digest = sha(archive)
                python_dest = private / f"python-{version}"
                native_dest = private / f"native-{version}"
                expected = install.install_runtime_bundle(
                    archive, python_dest, expected_sha256=digest, expected_commit=COMMIT
                )
                with patch.object(
                    oracle, "_verify_contents", side_effect=AssertionError("Python parsed archive")
                ):
                    actual = install.install_runtime_bundle(
                        archive,
                        native_dest,
                        expected_sha256=digest,
                        expected_commit=COMMIT,
                        native_verifier=self.helper,
                        native_verifier_sha256=self.helper_pin,
                    )
                self.assertEqual(actual, expected)
                for relative in [Path("manifest.json"), *(Path("bin") / b.name for b in actual.binaries)]:
                    left, right = python_dest / relative, native_dest / relative
                    self.assertEqual(left.read_bytes(), right.read_bytes())
                    self.assertEqual(stat.S_IMODE(left.stat().st_mode), stat.S_IMODE(right.stat().st_mode))
                for dest in (python_dest, native_dest):
                    self.assertEqual(stat.S_IMODE(dest.stat().st_mode), 0o700)
                    self.assertEqual(stat.S_IMODE((dest / "bin").stat().st_mode), 0o700)
                    self.assertEqual(sorted(p.name for p in dest.iterdir()), ["bin", "manifest.json"])
                    self.assertEqual(
                        sorted(p.name for p in (dest / "bin").iterdir()),
                        sorted(b.name for b in actual.binaries),
                    )

    def test_install_native_reauthenticates_before_publication(self):
        archive = self.bundle()
        private = self.root / "private"
        private.mkdir(mode=0o700)
        digest = sha(archive)
        original = install.verify_runtime_bundle

        def verify_then_tamper(path, **pins):
            verified = original(path, **pins)
            with path.open("r+b") as f:
                f.seek(-1, os.SEEK_END)
                f.write(b"x")
            return verified

        with patch.object(install, "verify_runtime_bundle", side_effect=verify_then_tamper):
            with self.assertRaisesRegex(oracle.RuntimeTrustError, "^runtime_digest_mismatch$"):
                install.install_runtime_bundle(
                    archive,
                    private / "not-published",
                    expected_sha256=digest,
                    expected_commit=COMMIT,
                    native_verifier=self.helper,
                    native_verifier_sha256=self.helper_pin,
                )
        self.assertEqual(list(private.iterdir()), [])

    def test_install_native_stage_plan_copy_parity(self):
        private = self.root / "private"
        private.mkdir(mode=0o700)
        (self.release / NAMES[0]).write_bytes(b"\x7fELF" + b"x" * (2 * 1024 * 1024 + 17))
        for version in (1, 2):
            with self.subTest(version=version):
                archive = self.bundle(version)
                digest = sha(archive)
                portable = private / f"portable-{version}"
                native = private / f"planned-{version}"
                required = 2 if version == 2 else None
                expected = install.install_runtime_bundle(
                    archive, portable, expected_sha256=digest, expected_commit=COMMIT,
                    required_format=required,
                )
                with patch.object(
                    oracle, "_verify_contents", side_effect=AssertionError("Python parsed archive")
                ), patch.object(
                    install, "_populate", side_effect=AssertionError("Python staged tar")
                ), patch.object(
                    install, "_member", side_effect=AssertionError("Python parsed tar header")
                ):
                    actual = install.install_runtime_bundle(
                        archive, native, expected_sha256=digest, expected_commit=COMMIT,
                        native_verifier=self.helper, native_verifier_sha256=self.helper_pin,
                        native_stage_plan=True, required_format=required,
                    )
                self.assertEqual(actual, expected)
                for relative in [Path("manifest.json"), *(Path("bin") / b.name for b in actual.binaries)]:
                    left, right = portable / relative, native / relative
                    self.assertEqual(left.read_bytes(), right.read_bytes())
                    self.assertEqual(stat.S_IMODE(left.stat().st_mode), stat.S_IMODE(right.stat().st_mode))
                for dest in (portable, native):
                    self.assertEqual(stat.S_IMODE(dest.stat().st_mode), 0o700)
                    self.assertEqual(stat.S_IMODE((dest / "bin").stat().st_mode), 0o700)
                    self.assertEqual(sorted(p.name for p in dest.iterdir()), ["bin", "manifest.json"])
                    self.assertEqual(
                        sorted(p.name for p in (dest / "bin").iterdir()),
                        sorted(b.name for b in actual.binaries),
                    )
        self.assertEqual(len(list(private.glob("trusted-*.pin"))), 1)

    def test_install_stage_plan_reauthenticates_before_publication(self):
        archive = self.bundle()
        private = self.root / "private"
        private.mkdir(mode=0o700)
        digest = sha(archive)
        original = install._plan_runtime_bundle

        def plan_then_tamper(path, **pins):
            plan = original(path, **pins)
            with path.open("r+b") as f:
                f.seek(-1, os.SEEK_END)
                f.write(b"x")
            return plan

        with patch.object(install, "_plan_runtime_bundle", side_effect=plan_then_tamper):
            with self.assertRaisesRegex(oracle.RuntimeTrustError, "^runtime_digest_mismatch$"):
                install.install_runtime_bundle(
                    archive, private / "not-published",
                    expected_sha256=digest, expected_commit=COMMIT,
                    native_verifier=self.helper, native_verifier_sha256=self.helper_pin,
                    native_stage_plan=True,
                )
        self.assertEqual(list(private.iterdir()), [])

if __name__ == "__main__":
    unittest.main(verbosity=2)
