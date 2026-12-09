"""Normal CLI routes a qualified read through a pinned native installation."""

import hashlib
import json
import os
import shutil
import subprocess
import sys
from pathlib import Path

import pytest

from ai_memory.store import Store

ROOT = Path(__file__).resolve().parents[1]


def run(*args, home):
    return subprocess.run(
        [sys.executable, "-m", "ai_memory", *map(str, args)],
        cwd=home,
        env={"HOME": str(home), "PATH": os.defpath, "PYTHONPATH": str(ROOT / "src")},
        capture_output=True,
        check=False,
        timeout=15,
    )


@pytest.mark.skipif(
    getattr(os, "geteuid", lambda: 0)() == 0,
    reason="Native production reader refuses privileged owners",
)
def test_default_show_uses_verified_frontend_only_for_protected_wal(tmp_path):
    raw = os.environ.get("AI_MEMORY_RUST_NATIVE_TEST_BIN")
    if not raw:
        pytest.skip("Set the compiled native CLI path")
    native = Path(raw)
    home = tmp_path / "home"
    home.mkdir(mode=0o700)
    binaries = tmp_path / "bin"
    binaries.mkdir()
    from test_rust_runtime_bundle import BINARIES, bundle

    # The compiled native CLI is the sole executed member. The other headers
    # carry the same valid ELF to keep the test independent of extra binaries.
    for name in (*BINARIES, "memory-rust-cli"):
        shutil.copyfile(native, binaries / name)
        (binaries / name).chmod(0o500)
    artifact = tmp_path / "runtime.tar"
    assert bundle(binaries, artifact, "--format-version", "2").returncode == 0
    pin = hashlib.sha256(artifact.read_bytes()).hexdigest()
    install = run(
        "rust-runtime-install",
        "--bundle",
        artifact,
        "--sha256",
        pin,
        "--commit",
        "a" * 40,
        home=home,
    )
    assert install.returncode == 0, install.stderr
    assert json.loads(install.stdout)["installed_binaries"] == 7

    private = tmp_path / "protected"
    private.mkdir(mode=0o700)
    db = private / "archive.sqlite"
    with Store(db) as store:
        store.connection.execute("PRAGMA wal_autocheckpoint=0")
        cid = store.ingest(
            {
                "platform": "chatgpt",
                "external_id": "native-default",
                "account": "synthetic",
                "messages": [
                    {"native_id": "1", "sequence": 1, "role": "user", "text": "Synthetic Ө\r\n\0"}
                ],
            }
        )
        baseline = run("--db", db, "show", cid, home=home)
        assert baseline.returncode == 0, baseline.stdout
        expected_status = run("--db", db, "status", home=home)
        assert expected_status.returncode == 0, expected_status.stdout
        sidecars = [Path(f"{db}-{suffix}") for suffix in ("wal", "shm")]
        assert sidecars[0].stat().st_size > 32
        files = [db, *sidecars]
        for file in files:
            file.chmod(0o400)
        private.chmod(0o500)
        try:
            prev = [path.read_bytes() for path in files[:2]]
            ordinary = run("--db", db, "show", cid, home=home)
            assert (ordinary.returncode, ordinary.stdout, ordinary.stderr) == (
                0,
                baseline.stdout,
                b"",
            )
            status = run("--db", db, "status", home=home)
            assert (status.returncode, status.stdout, status.stderr) == (
                0,
                expected_status.stdout,
                b"",
            )
            # Python Store's writable setup changes this to 0600.
            assert db.stat().st_mode & 0o777 == 0o400
            assert [path.read_bytes() for path in files[:2]] == prev
            missing = run("--db", db, "show", "CG-0000000000000001", home=home)
            assert missing.returncode == 1
            assert json.loads(missing.stdout)["error"]["code"] == "invalid_configuration"

            runtime = home / ".ai-memory-runtime" / "native-show-v2"
            receipt = runtime / "manifest.json"
            saved_receipt = receipt.read_bytes()
            binary = runtime / "bin" / "memory-rust-cli"
            saved_binary = binary.read_bytes()
            selected = next(runtime.parent.glob("trusted-*.pin"))
            saved_pin = selected.read_bytes()

            def rewrite(path, data, mode):
                path.chmod(mode | 0o200)
                path.write_bytes(data)
                path.chmod(mode)

            def require_legacy():
                fallback = run("--db", db, "show", cid, home=home)
                assert (fallback.returncode, fallback.stdout, fallback.stderr) == (
                    0,
                    baseline.stdout,
                    b"",
                )
                assert db.stat().st_mode & 0o777 == 0o600
                db.chmod(0o400)

            # A coherent replacement to BOTH members under the candidate dir
            # remains untrusted without the independent managed pin.
            modified = saved_binary[:-1] + bytes([saved_binary[-1] ^ 1])
            fake = json.loads(saved_receipt)
            next(row for row in fake["binaries"] if row["name"] == binary.name)["sha256"] = (
                hashlib.sha256(modified).hexdigest()
            )
            rewrite(binary, modified, 0o500)
            rewrite(receipt, json.dumps(fake).encode(), 0o400)
            require_legacy()
            rewrite(binary, saved_binary, 0o500)
            rewrite(receipt, saved_receipt, 0o400)

            rewrite(selected, b"0" * 64 + b"\n", 0o400)
            require_legacy()
            rewrite(selected, saved_pin, 0o400)

            disabled = runtime.with_name("rollback")
            runtime.rename(disabled)
            require_legacy()
            disabled.rename(runtime)
            reenabled = run("--db", db, "show", cid, home=home)
            assert (reenabled.returncode, reenabled.stdout, reenabled.stderr) == (
                0,
                baseline.stdout,
                b"",
            )
            assert db.stat().st_mode & 0o777 == 0o400

            # Rust rejects individual stored JSON values beyond its 1 MiB
            # bound. The normal command must not evade that qualified read
            # limit by reopening this archive with writable Python Store.
            private.chmod(0o700)
            for file in files:
                file.chmod(0o600)
            store.connection.execute(
                "UPDATE conversations SET models=? WHERE id=?",
                (json.dumps(["synthetic_private_" + "x" * (1024 * 1024)]), cid),
            )
            store.connection.commit()
            for file in files:
                file.chmod(0o400)
            private.chmod(0o500)
            before_decline = [path.read_bytes() for path in files[:2]]
            declined = run("--db", db, "show", cid, home=home)
            assert declined.returncode == 1
            assert json.loads(declined.stdout)["error"]["code"] == "native_show_unavailable"
            assert not declined.stderr and b"synthetic_private_" not in declined.stdout
            assert all(path.stat().st_mode & 0o777 == 0o400 for path in files)
            assert [path.read_bytes() for path in files[:2]] == before_decline
        finally:
            private.chmod(0o700)
            for file in files:
                file.chmod(0o600)


@pytest.mark.parametrize("when", ["seal", "seal_fail", "child"])
@pytest.mark.skipif(getattr(os, "geteuid", lambda: 0)() == 0, reason="Native UID guard")
def test_protected_archive_replacement_never_releases_child_or_legacy_output(
    tmp_path, monkeypatch, capsys, when
):
    from ai_memory import entrypoint

    root = tmp_path / "protected"
    alternate = tmp_path / "alternate"
    for directory in (root, alternate):
        directory.mkdir(mode=0o700)
        for name in ("db", "db-wal", "db-shm"):
            path = directory / name
            path.write_bytes(b"synthetic archive identity")
            path.chmod(0o400)
        directory.chmod(0o500)

    def replace():
        root.rename(tmp_path / "old")
        alternate.rename(root)

    def sealed(*args):
        if when in {"seal", "seal_fail"}:
            replace()
        if when == "seal_fail":
            raise OSError("synthetic seal failure")
        return 0

    def child(*args, **kwargs):
        assert when == "child", "must not invoke a child after archive replacement"
        replace()
        return subprocess.CompletedProcess([], 0, b"another archive's synthetic body", b"")

    monkeypatch.setattr(entrypoint, "_sealed_native", sealed)
    monkeypatch.setattr(subprocess, "run", child)
    try:
        status = entrypoint._native(["--db", str(root / "db"), "show", "synthetic"])
        output = capsys.readouterr()
        assert status == 1
        assert json.loads(output.out)["error"]["code"] == "native_show_archive_changed"
        assert not output.err and "synthetic body" not in output.out
    finally:
        for directory in (root, alternate, tmp_path / "old"):
            if directory.is_dir():
                directory.chmod(0o700)


@pytest.mark.parametrize("failure", ["timeout", "private_error", "malformed_missing"])
@pytest.mark.skipif(getattr(os, "geteuid", lambda: 0)() == 0, reason="Native UID guard")
def test_authenticated_reader_failure_never_emits_child_diagnostics(
    tmp_path, monkeypatch, capsys, failure
):
    from ai_memory import entrypoint

    root = tmp_path / "protected"
    root.mkdir(mode=0o700)
    for name in ("db", "db-wal", "db-shm"):
        path = root / name
        path.write_bytes(b"synthetic archive identity")
        path.chmod(0o400)
    root.chmod(0o500)

    def child(args, **kwargs):
        assert args[1:] == ["--db", str(root / "db"), "show", "synthetic"]
        if failure == "timeout":
            raise subprocess.TimeoutExpired(args, kwargs["timeout"], output=b"private stdout")
        if failure == "malformed_missing":
            return subprocess.CompletedProcess(
                args, 1, b'{"private": "raw", "code": "invalid_configuration"}\n', b""
            )
        return subprocess.CompletedProcess(args, 1, b"private stdout", b"private stderr")

    monkeypatch.setattr(entrypoint, "_sealed_native", lambda *args: 0)
    monkeypatch.setattr(subprocess, "run", child)
    try:
        status = entrypoint._native(["--db", str(root / "db"), "show", "synthetic"])
        output = capsys.readouterr()
        assert status == 1
        assert json.loads(output.out)["error"]["code"] == "native_show_unavailable"
        assert not output.err and "private" not in output.out
    finally:
        root.chmod(0o700)


@pytest.mark.skipif(sys.platform != "linux" or os.geteuid() == 0, reason="Sealed Linux reader")
@pytest.mark.parametrize("failure", [None, "missing-seals", "get-seals", "add-seals"])
def test_managed_executable_requires_verified_kernel_seals(tmp_path, monkeypatch, failure):
    import fcntl
    from contextlib import ExitStack
    from ai_memory import entrypoint, _sealed_memfd

    managed = tmp_path / "managed"
    runtime = managed / "runtime"
    bins = runtime / "bin"
    for directory in (managed, runtime, bins):
        directory.mkdir(mode=0o700)
    payload = b"\x7fELFsynthetic pinned executable"
    binary = bins / entrypoint._NAME
    binary.write_bytes(payload)
    binary.chmod(0o500)
    receipt = json.dumps({
        "format_version": 2, "purpose": "managed_native_show", "commit": "a" * 40,
        "archive_sha256": "b" * 64, "os": "linux", "architecture": "x86_64",
        "binaries": [{"name": entrypoint._NAME, "bytes": len(payload),
                      "sha256": hashlib.sha256(payload).hexdigest()}],
    }).encode()
    manifest = runtime / "manifest.json"
    manifest.write_bytes(receipt)
    manifest.chmod(0o400)
    envelope = hashlib.sha256(receipt).hexdigest()
    pin = managed / f"trusted-{envelope}.pin"
    pin.write_text(envelope + "\n", encoding="ascii")
    pin.chmod(0o400)
    monkeypatch.delattr(os, "memfd_create", raising=False)
    real_create = _sealed_memfd.create_sealable_memfd
    created = []

    def track(name):
        fd = real_create(name)
        created.append(fd)
        return fd

    monkeypatch.setattr(_sealed_memfd, "create_sealable_memfd", track)
    real_fcntl = fcntl.fcntl
    add = getattr(fcntl, "F_ADD_SEALS", 1033)
    get = getattr(fcntl, "F_GET_SEALS", 1034)

    def inject(fd, cmd, *args):
        if cmd == add and failure == "add-seals":
            raise OSError("synthetic F_ADD_SEALS failure")
        if cmd == get:
            if failure == "missing-seals":
                return 0
            if failure == "get-seals":
                raise OSError("synthetic F_GET_SEALS failure")
        return real_fcntl(fd, cmd, *args)

    monkeypatch.setattr(fcntl, "fcntl", inject)
    with ExitStack() as stack:
        if failure:
            with pytest.raises(OSError):
                entrypoint._sealed_native(runtime, os.geteuid(), stack)
        else:
            fd = entrypoint._sealed_native(runtime, os.geteuid(), stack)
            assert real_fcntl(fd, get) & 15 == 15
            assert not os.get_inheritable(fd)
            assert os.fstat(fd).st_mode & 0o777 == 0o500
            assert os.pread(fd, len(payload), 0) == payload
            with pytest.raises(OSError):
                os.pwrite(fd, b"x", 0)
    assert len(created) == 1
    with pytest.raises(OSError):
        os.fstat(created[0])
