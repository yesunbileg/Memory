import hashlib
import json
import os
import stat
import subprocess
import sys
from concurrent.futures import ThreadPoolExecutor

import pytest
from test_rust_runtime_bundle import BINARIES, binaries, bundle

from ai_memory import rust_runtime_install as install


@pytest.fixture
def installer_fixture(tmp_path):
    release = binaries(tmp_path)
    artifact = tmp_path / "runtime.tar"
    assert bundle(release, artifact).returncode == 0
    pin = hashlib.sha256(artifact.read_bytes()).hexdigest()
    root = tmp_path / "private"
    root.mkdir(mode=0o700)
    return release, artifact, pin, root


def run(fixture, name="linux-x86_64", *, pin=None, commit="a" * 40):
    _, artifact, known_pin, root = fixture
    return install.install_runtime_bundle(
        artifact,
        root / name,
        expected_sha256=pin if pin is not None else known_pin,
        expected_commit=commit,
    )


def test_one_time_install_has_exact_private_provenance_and_never_executes(installer_fixture):
    release, artifact, pin, root = installer_fixture
    before = artifact.read_bytes()
    verified = run(installer_fixture)
    installed = root / "linux-x86_64"
    assert sorted(p.name for p in installed.iterdir()) == ["bin", "manifest.json"]
    assert (
        stat.S_IMODE(installed.stat().st_mode)
        == stat.S_IMODE((installed / "bin").stat().st_mode)
        == 0o700
    )
    receipt = installed / "manifest.json"
    data = json.loads(receipt.read_bytes())
    assert data["commit"] == verified.commit
    assert data["archive_sha256"] == pin
    assert (
        data["format_version"] == 1 and data["os"] == "linux" and data["architecture"] == "x86_64"
    )
    assert data["binaries"] == [
        {
            "name": name,
            "sha256": hashlib.sha256((release / name).read_bytes()).hexdigest(),
            "bytes": len((release / name).read_bytes()),
        }
        for name in BINARIES
    ]
    assert stat.S_IMODE(receipt.stat().st_mode) == 0o400
    for name in BINARIES:
        path = installed / "bin" / name
        assert path.read_bytes() == (release / name).read_bytes()
        assert stat.S_IMODE(path.stat().st_mode) == 0o500
    assert artifact.read_bytes() == before
    assert list(root.iterdir()) == [installed]


@pytest.mark.parametrize(
    "kind", ["file", "directory", "symlink", "bad-pin", "bad-commit", "unsafe-parent"]
)
def test_never_clobbers_old_destination_or_publishes_rejected_input(
    installer_fixture, tmp_path, kind
):
    _, _, _, root = installer_fixture
    target = root / "linux-x86_64"
    kwargs = {}
    if kind == "file":
        target.write_bytes(b"keep")
    elif kind == "directory":
        target.mkdir()
        (target / "keep").write_bytes(b"keep")
    elif kind == "symlink":
        keep = tmp_path / "outside"
        keep.write_bytes(b"keep")
        target.symlink_to(keep)
    elif kind == "bad-pin":
        kwargs["pin"] = "0" * 64
    elif kind == "bad-commit":
        kwargs["commit"] = "b" * 40
    elif kind == "unsafe-parent":
        root.chmod(0o770)
    prior = sorted(p.name for p in root.iterdir())
    with pytest.raises((install.RuntimeInstallError, install.RuntimeTrustError)):
        run(installer_fixture, **kwargs)
    assert sorted(p.name for p in root.iterdir()) == prior
    if kind in ("file", "symlink", "directory"):
        file = target if kind != "directory" else target / "keep"
        assert file.read_bytes() == b"keep"


def test_refuses_symlink_parent_even_when_target_directory_is_private(installer_fixture, tmp_path):
    release, artifact, pin, root = installer_fixture
    proxy = tmp_path / "shortcut"
    proxy.symlink_to(root, target_is_directory=True)
    with pytest.raises(install.RuntimeInstallError):
        run((release, artifact, pin, proxy))
    assert not list(root.iterdir())


def test_actual_concurrent_installs_leave_one_intact_winner(installer_fixture):
    def attempt():
        try:
            run(installer_fixture)
            return "installed"
        except install.RuntimeInstallError as error:
            return str(error)

    with ThreadPoolExecutor(max_workers=2) as pool:
        assert sorted(pool.map(lambda _: attempt(), range(2))) == [
            "installed",
            "runtime_destination_exists",
        ]
    _, _, _, root = installer_fixture
    assert sorted(p.name for p in root.iterdir()) == ["linux-x86_64"]
    assert len(list((root / "linux-x86_64" / "bin").iterdir())) == len(BINARIES)


def test_write_failure_removes_private_stage_without_installing(installer_fixture, monkeypatch):
    _, _, _, root = installer_fixture
    original = install._write_member

    def fail_after_first(source, size, directory, name):
        if name == BINARIES[1]:
            raise OSError("fixture private disk failure")
        original(source, size, directory, name)

    monkeypatch.setattr(install, "_write_member", fail_after_first)
    with pytest.raises(install.RuntimeInstallError, match="^runtime_install_failed$"):
        run(installer_fixture)
    assert not list(root.iterdir())


def test_destination_created_at_publish_boundary_wins(installer_fixture, monkeypatch):
    _, _, _, root = installer_fixture
    original = install._publish

    def competitor(parent_fd, stage_name, destination_name):
        descriptor = os.open(
            destination_name, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600, dir_fd=parent_fd
        )
        try:
            os.write(descriptor, b"racing-owner")
        finally:
            os.close(descriptor)
        original(parent_fd, stage_name, destination_name)

    monkeypatch.setattr(install, "_publish", competitor)
    with pytest.raises(install.RuntimeInstallError, match="^runtime_destination_exists$"):
        run(installer_fixture)
    assert (root / "linux-x86_64").read_bytes() == b"racing-owner"
    assert len(list(root.iterdir())) == 1


def test_parent_sync_failure_reports_visible_but_durability_unconfirmed(
    installer_fixture, monkeypatch
):
    _, _, _, root = installer_fixture
    original = install.os.fsync
    root_inode = root.stat().st_ino

    def fsync(fd):
        if os.fstat(fd).st_ino == root_inode:
            raise OSError("fixture sync failure")
        original(fd)

    monkeypatch.setattr(install.os, "fsync", fsync)
    with pytest.raises(
        install.RuntimeInstallError, match="^runtime_install_durability_unconfirmed$"
    ):
        run(installer_fixture)
    installed = root / "linux-x86_64"
    assert installed.is_dir() and len(list((installed / "bin").iterdir())) == len(BINARIES)
    assert list(root.iterdir()) == [installed]


def test_swapped_bundle_after_verification_never_installs(installer_fixture, monkeypatch):
    _, artifact, _, root = installer_fixture
    original = install.verify_runtime_bundle

    def replace_between_reads(path, **pins):
        verified = original(path, **pins)
        data = artifact.read_bytes()
        artifact.write_bytes(data[:-1] + bytes([data[-1] ^ 1]))
        return verified

    monkeypatch.setattr(install, "verify_runtime_bundle", replace_between_reads)
    with pytest.raises(install.RuntimeTrustError, match="^runtime_digest_mismatch$"):
        run(installer_fixture)
    assert not list(root.iterdir())


def test_missing_noclobber_primitive_never_degrades_to_rename(installer_fixture, monkeypatch):
    _, _, _, root = installer_fixture
    monkeypatch.setattr(install.ctypes, "CDLL", lambda *_args, **_kwargs: object())
    with pytest.raises(install.RuntimeInstallError, match="^runtime_noclobber_unsupported$"):
        run(installer_fixture)
    assert not list(root.iterdir())


def test_replaced_parent_before_publish_aborts_and_cleans_original_stage(
    installer_fixture, monkeypatch
):
    _, _, _, root = installer_fixture
    moved = root.with_name("moved-private")
    original = install._populate

    def replace_after_staging(*args, **kwargs):
        original(*args, **kwargs)
        root.rename(moved)
        root.mkdir(mode=0o700)

    monkeypatch.setattr(install, "_populate", replace_after_staging)
    with pytest.raises(install.RuntimeInstallError, match="^runtime_parent_changed$"):
        run(installer_fixture)
    assert not list(root.iterdir())
    assert not list(moved.iterdir())


def test_cli_installs_pinned_runtime_without_creating_an_archive(installer_fixture, tmp_path):
    _, artifact, pin, root = installer_fixture
    target = root / "first"
    absent = tmp_path / "PRIVATE_ARCHIVE.sqlite"

    def cli(digest):
        result = subprocess.run(
            [
                sys.executable,
                "-m",
                "ai_memory",
                "--db",
                str(absent),
                "rust-runtime-install",
                "--bundle",
                str(artifact),
                "--destination",
                str(target),
                "--sha256",
                digest,
                "--commit",
                "a" * 40,
            ],
            text=True,
            capture_output=True,
            check=False,
            timeout=15,
        )
        assert not result.stderr
        assert str(tmp_path) not in result.stdout
        assert not absent.exists()
        return result.returncode, json.loads(result.stdout)

    code, rejected = cli("0" * 64)
    assert code == 1 and rejected["error"]["code"] == "runtime_digest_mismatch"
    assert not target.exists()

    assert cli(pin) == (
        0,
        {"commit": "a" * 40, "archive_sha256": pin, "installed_binaries": len(BINARIES)},
    )
    receipt = (target / "manifest.json").read_bytes()
    code, duplicate = cli(pin)
    assert code == 1 and duplicate["error"]["code"] == "runtime_destination_exists"
    assert (target / "manifest.json").read_bytes() == receipt
    assert sorted(p.name for p in root.iterdir()) == ["first"]
