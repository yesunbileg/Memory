import hashlib
import io
import json
import os
import platform
import sys
import tarfile

import pytest
from test_rust_runtime_bundle import BINARIES, binaries, bundle

from ai_memory import rust_runtime_trust as trust

pytestmark = pytest.mark.skipif(
    sys.platform != "linux" or platform.machine() != "x86_64",
    reason="CI v1 bundle is Linux x86-64 only",
)


def sha(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def verify(path, *, expected=None, commit="a" * 40):
    return trust.verify_runtime_bundle(
        path,
        expected_sha256=expected if expected is not None else sha(path),
        expected_commit=commit,
    )


@pytest.fixture
def archive(tmp_path):
    target = tmp_path / "rust.tar"
    assert bundle(binaries(tmp_path), target).returncode == 0
    return target


def test_ci_packager_archive_verifies_with_separate_digest_and_exact_build(archive):
    digest = sha(archive)  # Synthetic trusted pin supplied by this fixture, not by the verifier.
    before = archive.read_bytes()
    out = verify(archive, expected=digest)
    assert out.commit == "a" * 40 and out.archive_sha256 == digest
    assert out.os == "linux" and out.architecture == "x86_64"
    assert tuple(record.name for record in out.binaries) == BINARIES
    assert all(
        record.bytes == len(b"\x7fELF" + record.name.encode())
        and record.sha256 == hashlib.sha256(b"\x7fELF" + record.name.encode()).hexdigest()
        for record in out.binaries
    )
    assert archive.read_bytes() == before
    assert sorted(p.name for p in archive.parent.iterdir()) == ["release", "rust.tar"]


@pytest.mark.parametrize(
    "expected,commit", [("b" * 64, "a" * 40), ("", "a" * 40), (None, "b" * 40), (None, "a")]
)
def test_refuses_wrong_independent_pins(archive, expected, commit):
    with pytest.raises(trust.RuntimeTrustError) as exc:
        verify(archive, expected=expected, commit=commit)
    assert str(archive) not in str(exc.value)


def variants(archive, target, variant):
    with tarfile.open(archive, "r:") as src, tarfile.open(target, "w:") as out:
        for idx, member in enumerate(src):
            data = src.extractfile(member).read()
            if member.name == "manifest.json":
                manifest = json.loads(data)
                if variant == "wrong-format":
                    manifest["format_version"] = 1
                elif variant == "platform":
                    manifest["architecture"] = "aarch64"
                elif variant == "members":
                    manifest["binaries"] = manifest["binaries"][:-1]
                elif variant == "manifest-size":
                    manifest["binaries"][0]["bytes"] = True
                elif variant == "manifest-extra":
                    manifest["extra"] = True
                elif variant == "binary-size":
                    manifest["binaries"][0]["bytes"] += 1
                if variant == "duplicate-json":
                    data = b'{"format_version":1,' + data.lstrip()[1:]
                elif variant in (
                    "wrong-format",
                    "platform",
                    "members",
                    "manifest-size",
                    "manifest-extra",
                    "binary-size",
                ):
                    data = json.dumps(manifest).encode()
                elif variant == "oversize-manifest":
                    data = b" " * 50_000
            if idx == 1:
                if variant == "traversal":
                    member.name = "bin/../" + BINARIES[0]
                elif variant == "symlink":
                    member.type, member.linkname = tarfile.SYMTYPE, "/not-read"
                elif variant == "hardlink":
                    member.type, member.linkname = tarfile.LNKTYPE, "manifest.json"
                elif variant == "badhash":
                    data = data[:-1] + bytes([data[-1] ^ 1])
                elif variant == "setuid":
                    member.mode |= 0o4000
                elif variant == "pax":
                    member.pax_headers = {"comment": "metadata is not part of the v1 package"}
            if idx == 2 and variant == "duplicate":
                member.name = "bin/" + BINARIES[0]
            if idx == 2 and variant == "missing":
                continue
            member.size = len(data)
            out.addfile(member, io.BytesIO(data))
        if variant == "extra":
            out.addfile(tarfile.TarInfo("extra"))


@pytest.mark.parametrize(
    "kind",
    [
        "traversal",
        "symlink",
        "hardlink",
        "duplicate",
        "missing",
        "extra",
        "pax",
        "setuid",
        "badhash",
        "binary-size",
        "platform",
        "members",
        "manifest-extra",
        "duplicate-json",
        "manifest-size",
        "oversize-manifest",
    ],
)
def test_rejects_bad_structure_even_when_a_digest_was_supplied(archive, tmp_path, kind):
    bad = tmp_path / "fixture.tar"
    variants(archive, bad, kind)
    with pytest.raises(trust.RuntimeTrustError):
        verify(bad)


@pytest.mark.parametrize(
    "mode", ["truncated", "trailing", "linked-file", "symlink-file", "oversize-file", "fifo"]
)
def test_rejects_unsafe_files_and_bad_boundaries(archive, tmp_path, mode):
    bad = tmp_path / "unsafe-synthetic.tar"
    if mode == "truncated":
        bad.write_bytes(archive.read_bytes()[:-512])
    elif mode == "trailing":
        bad.write_bytes(archive.read_bytes() + b"\x00" * 10240)
    elif mode == "linked-file":
        os.link(archive, bad)
    elif mode == "symlink-file":
        bad.symlink_to(archive)
    elif mode == "fifo":
        os.mkfifo(bad)
    else:
        with bad.open("wb") as output:
            output.truncate(193 * 1024 * 1024)
    with pytest.raises(trust.RuntimeTrustError) as exc:
        verify(bad, expected=sha(bad) if mode == "trailing" else sha(archive))
    if mode == "trailing":
        assert str(exc.value) == "invalid_runtime_padding"


def test_large_synthetic_bundle_crosses_private_snapshot_spill(tmp_path):
    source = binaries(tmp_path)
    out = tmp_path / "large.tar"
    payload = b"\x7fELF" + b"synthetic" * 270_000
    (source / BINARIES[0]).write_bytes(payload)
    assert bundle(source, out).returncode == 0
    verified = verify(out)
    assert verified.binaries[0].bytes == len(payload)
    assert verified.binaries[0].sha256 == hashlib.sha256(payload).hexdigest()


def test_refuses_other_host_architecture_before_reading(archive, monkeypatch):
    expected = sha(archive)
    monkeypatch.setattr(trust.platform, "machine", lambda: "aarch64")
    with pytest.raises(trust.RuntimeTrustError, match="^unsupported_host$"):
        verify(archive, expected=expected)


def test_v2_authenticated_package_carries_native_frontend_without_changing_v1(tmp_path):
    source = binaries(tmp_path)
    native = source / "memory-rust-cli"
    native.write_bytes(b"\x7fELFsynthetic-native-frontend")
    native.chmod(0o755)
    old = tmp_path / "v1.tar"
    new = tmp_path / "v2.tar"
    assert bundle(source, old).returncode == 0
    result = bundle(source, new, "--format-version", "2")
    assert result.returncode == 0, result.stderr
    assert tuple(item.name for item in verify(old).binaries) == BINARIES
    records = verify(new).binaries
    assert tuple(item.name for item in records) == (*BINARIES, native.name)
    assert records[-1].sha256 == sha(native)


def test_v2_never_publishes_without_required_frontend(tmp_path):
    source = binaries(tmp_path)
    target = tmp_path / "incomplete.tar"
    assert bundle(source, target, "--format-version", "2").returncode == 1
    assert sorted(path.name for path in tmp_path.iterdir()) == ["release"]


@pytest.mark.parametrize("kind", ["wrong-format", "missing", "extra", "badhash"])
def test_v2_rejects_manifest_downgrade_and_bad_members(tmp_path, kind):
    source = binaries(tmp_path)
    native = source / "memory-rust-cli"
    native.write_bytes(b"\x7fELFsynthetic-native-frontend")
    native.chmod(0o755)
    valid = tmp_path / "v2.tar"
    assert bundle(source, valid, "--format-version", "2").returncode == 0
    bad = tmp_path / "invalid.tar"
    variants(valid, bad, kind)
    with pytest.raises(trust.RuntimeTrustError):
        verify(bad)
