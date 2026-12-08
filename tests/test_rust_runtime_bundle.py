"""The runtime bundle is built from exact binaries, not from PATH."""

import hashlib
import json
import os
import subprocess
import sys
import tarfile
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[1]
STAGE = ROOT / "scripts" / "stage_rust_runtime.py"
BINARIES = (
    "memory-rust-catalog",
    "memory-rust-detached-import",
    "memory-rust-mcp",
    "memory-rust-progress",
    "memory-rust-sync-advisory",
    "memory-rust-terminal",
)


def bundle(source, target, *options):
    return subprocess.run(
        [
            sys.executable,
            str(STAGE),
            "--bin-dir",
            str(source),
            "--output",
            str(target),
            "--commit",
            "a" * 40,
            "--rust-version",
            "rustc 1.100.1 (fixture)",
            *options,
        ],
        capture_output=True,
        check=False,
    )


def binaries(tmp_path):
    source = tmp_path / "release"
    source.mkdir()
    for name in BINARIES:
        path = source / name
        path.write_bytes(b"\x7fELF" + name.encode())
        path.chmod(0o755)
    (source / "unrelated").write_text("not bundled")
    return source


def test_runtime_bundle_is_deterministic_and_manifests_exact_executables(tmp_path):
    source = binaries(tmp_path)
    a, b = tmp_path / "a.tar", tmp_path / "b.tar"
    assert bundle(source, a).returncode == bundle(source, b).returncode == 0
    assert a.read_bytes() == b.read_bytes()
    with tarfile.open(a, "r") as archive:
        assert archive.getnames() == ["manifest.json", *[f"bin/{name}" for name in BINARIES]]
        manifest = json.load(archive.extractfile("manifest.json"))
        assert manifest["commit"] == "a" * 40
        assert manifest["rust_version"] == "rustc 1.100.1 (fixture)"
        for record in manifest["binaries"]:
            name = record["name"]
            item = archive.getmember(f"bin/{name}")
            assert item.mode == 0o755 and item.uid == item.gid == item.mtime == 0
            data = archive.extractfile(item).read()
            assert data == (source / name).read_bytes()
            assert record == {
                "name": name,
                "bytes": len(data),
                "sha256": hashlib.sha256(data).hexdigest(),
            }


@pytest.mark.parametrize("bad", ["missing", "symlink", "not_executable", "not_elf"])
def test_invalid_runtime_never_publishes_a_partial_bundle(tmp_path, bad):
    source = binaries(tmp_path)
    path = source / BINARIES[-1]
    out = tmp_path / "out.tar"
    if bad in ("missing", "symlink"):
        path.unlink()
        if bad == "symlink":
            path.symlink_to(source / BINARIES[0])
    elif bad == "not_executable":
        path.chmod(0o644)
    else:
        path.write_bytes(b"not an ELF executable")
    assert bundle(source, out).returncode != 0
    assert list(tmp_path.iterdir()) == [source]


def test_runtime_bundle_never_overwrites_a_destination(tmp_path):
    source = binaries(tmp_path)
    out = tmp_path / "keep.tar"
    out.write_bytes(b"existing file")
    assert bundle(source, out).returncode != 0
    assert out.read_bytes() == b"existing file"
    assert sorted(os.listdir(tmp_path)) == ["keep.tar", "release"]
