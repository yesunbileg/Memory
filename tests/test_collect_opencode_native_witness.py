"""Installed OpenCode source selection and dependency-witness regressions."""

import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

import pytest

from ai_memory import rust_opencode_json as bridge
from ai_memory.importer import _fingerprint, collect_into
from ai_memory.rust_sync_finish_cleanup import _seal_packet
from ai_memory.store import Store

pytestmark = pytest.mark.skipif(
    os.environ.get("AI_MEMORY_REQUIRE_NATIVE_COMMAND") != "1",
    reason="requires installed native command wheel",
)


@pytest.fixture
def private_root(monkeypatch):
    if sys.platform != "linux" or os.geteuid() == 0:
        pytest.skip("requires private non-root Linux fixtures")
    monkeypatch.delenv("AI_MEMORY_DB", raising=False)
    monkeypatch.syspath_prepend(str(Path(__file__).resolve().parents[1] / "scripts"))
    with tempfile.TemporaryDirectory(prefix="memory-opencode-witness-", dir=Path.home()) as work:
        yield Path(work)


@pytest.fixture
def executable():
    artifact, pin, size = bridge._wheel_artifact()
    binary, _ = bridge._pinned_read(
        artifact, bridge._MAX_BINARY, pin, executable=True, installed=True
    )
    assert len(binary) == size
    fd = _seal_packet(binary, "memory-opencode-json-executable")
    try:
        os.fchmod(fd, 0o500)
        yield fd
    finally:
        os.close(fd)


def _fixture(root, kind):
    from check_wheel_opencode_collect import fixture, sqlite_fixture

    if kind == "graph":
        storage, source, meta, part = fixture(root)
        return source, (storage, meta, part)
    return sqlite_fixture(root / "private-donor", int(kind)), None


def _append(source, extra, kind):
    from check_wheel_opencode_collect import sqlite_turn, turn, write

    if kind == "graph":
        storage, meta, _ = extra
        meta["time"]["updated"] = 4000
        write(source, meta)
        turn(storage, "two", 3000, "Synthetic append")
    else:
        sqlite_turn(source, int(kind), 2)


def _pair(root):
    roots = [root / name for name in ("native", "oracle")]
    dbs = [path / "data/conversations.sqlite" for path in roots]
    for path in roots:
        path.mkdir(mode=0o700)
        (path / "data").mkdir(mode=0o700)
    with Store(dbs[0]):
        pass
    shutil.copyfile(dbs[0], dbs[1])
    dbs[1].chmod(0o600)
    return roots, dbs


@pytest.mark.parametrize("kind", ["graph", "1", "2"])
def test_native_source_receipt_matches_python(private_root, executable, monkeypatch, kind):
    source, extra = _fixture(private_root, kind)
    donor = kind != "graph"
    sid = None if donor else "ses_source"
    monkeypatch.chdir(private_root)
    for spelling in (
        source,
        source.relative_to(private_root),
        Path("~") / source.relative_to(Path.home()),
    ):
        assert bridge._native_select_source(executable, spelling) == (source, donor, sid)
    witness = bridge._closed_sqlite_witness if donor else bridge._graph_witness
    for phase in ("fresh", "append"):
        if phase == "append":
            _append(source, extra, kind)
        measured = bridge._native_witness(executable, source, sqlite_donor=donor)
        assert measured == witness(source)
        assert measured[0] == _fingerprint("opencode", source, source, source.name, not donor)
    alias_root = private_root / "alias"
    alias_root.symlink_to(source.parent, target_is_directory=True)
    assert bridge._native_select_source(executable, alias_root / source.name) is None
    assert bridge._native_witness(executable, source, sqlite_donor=not donor) is None
    source.chmod(0o644)
    try:
        assert bridge._native_witness(executable, source, sqlite_donor=donor) is None
    finally:
        source.chmod(0o600)

    for command, name, error, body in (
        (
            "--private-opencode-select",
            "memory-opencode-select-packet",
            "opencode_select_legacy",
            {"version": 1, "source": str(source)},
        ),
        (
            "--private-opencode-witness",
            "memory-opencode-witness-packet",
            "opencode_witness_legacy",
            {"version": 1, "source": str(source), "sqlite_donor": donor},
        ),
    ):
        fd = os.memfd_create(name, os.MFD_ALLOW_SEALING)
        try:
            os.write(fd, json.dumps(body).encode())
            result = subprocess.run(
                [f"/proc/self/fd/{executable}", command, str(fd)],
                pass_fds=(executable, fd),
                capture_output=True,
                timeout=5,
            )
            assert (result.returncode, result.stdout, result.stderr) == (
                1, b"", (error + "\n").encode()
            )
        finally:
            os.close(fd)


@pytest.mark.parametrize("kind", ["graph", "1", "2"])
def test_ordinary_collect_native_witness_parity(private_root, monkeypatch, kind):
    from check_isolated_bound_append import snapshot

    source, extra = _fixture(private_root, kind)
    roots, dbs = _pair(private_root)
    select, native_witness = bridge._native_select_source, bridge._native_witness
    run_local = bridge._run_local_rust
    witness_name = "_graph_witness" if kind == "graph" else "_closed_sqlite_witness"
    python_witness = getattr(bridge, witness_name)
    calls, reads = [], []

    def run(argv, **kwargs):
        calls.append(argv[1])
        assert Path(argv[0]).readlink().name == "memfd:memory-opencode-json-executable (deleted)"
        return run_local(argv, **kwargs)

    def legacy_witness(path):
        reads.append(path)
        return python_witness(path)

    monkeypatch.setattr(bridge, "_run_local_rust", run)
    monkeypatch.setattr(bridge, witness_name, legacy_witness)
    for phase in ("fresh", "append", "replay"):
        if phase == "append":
            _append(source, extra, kind)
        monkeypatch.chdir(roots[0])
        calls.clear()
        reads.clear()
        with Store(dbs[0], existing=True) as store:
            actual = collect_into(store, "opencode", Path("..") / source.relative_to(private_root))
        assert actual["unchanged"] is (phase == "replay")
        expected_calls = ["--private-opencode-select"]
        if phase != "replay" or kind != "graph":
            expected_calls.append("--private-opencode-witness")
            if phase != "replay":
                expected_calls.append("--private-opencode-decode")
            expected_calls += ["--private-opencode-witness", "--private-opencode-json"]
        assert calls == expected_calls
        assert reads == []

        # Force pre-existing Python preflight without bypassing the native writer.
        monkeypatch.chdir(roots[1])
        calls.clear()
        reads.clear()
        monkeypatch.setattr(bridge, "_native_select_source", lambda *_: None)
        monkeypatch.setattr(bridge, "_native_witness", lambda *_, **__: None)
        with Store(dbs[1], existing=True) as store:
            expected = collect_into(store, "opencode", source)
        monkeypatch.setattr(bridge, "_native_select_source", select)
        monkeypatch.setattr(bridge, "_native_witness", native_witness)
        assert actual == expected
        assert reads == ([] if kind == "graph" and phase == "replay" else [source, source])
        assert snapshot(dbs[0]) == snapshot(dbs[1])


@pytest.mark.parametrize("kind", ["graph", "1"])
@pytest.mark.parametrize("change", ["dependency", "receipt_refusal"])
def test_final_native_witness_refuses_before_writer(private_root, monkeypatch, kind, change):
    from check_isolated_bound_append import snapshot

    source, extra = _fixture(private_root, kind)
    roots, dbs = _pair(private_root)
    monkeypatch.chdir(roots[0])
    before = snapshot(dbs[0])
    decode = bridge._native_records
    witness = bridge._native_witness
    run_local = bridge._run_local_rust
    calls, receipts = [], []

    def run(argv, **kwargs):
        calls.append(argv[1])
        return run_local(argv, **kwargs)

    def changed(*args, **kwargs):
        records = decode(*args, **kwargs)
        assert records is not None
        if change == "dependency":
            if kind == "graph":
                # No final dependency list change; directory identity stamp differs.
                transient = extra[2].with_name("prt_transient.json")
                transient.touch()
                transient.unlink()
            else:
                source.with_name("opencode.db-journal").touch(mode=0o600)
        return records

    def measure(*args, **kwargs):
        receipt = witness(*args, **kwargs)
        receipts.append(receipt)
        if change == "receipt_refusal" and len(receipts) == 2:
            return None
        return receipt

    def unexpected_legacy(_path):
        pytest.fail("native final refusal must not downgrade to Python witness")

    monkeypatch.setattr(bridge, "_run_local_rust", run)
    monkeypatch.setattr(bridge, "_native_records", changed)
    monkeypatch.setattr(bridge, "_native_witness", measure)
    monkeypatch.setattr(bridge, "_graph_witness", unexpected_legacy)
    monkeypatch.setattr(bridge, "_closed_sqlite_witness", unexpected_legacy)
    with Store(dbs[0], existing=True) as store:
        assert bridge.collect_wheel_opencode(store, source, "local") is None
    assert calls == [
        "--private-opencode-select",
        "--private-opencode-witness",
        "--private-opencode-decode",
        "--private-opencode-witness",
    ]
    assert len(receipts) == 2 and receipts[0] is not None
    if change == "receipt_refusal":
        assert receipts[0] == receipts[1]
    else:
        assert receipts[0] != receipts[1]
    assert snapshot(dbs[0]) == before


@pytest.mark.parametrize("kind", ["1", "2"])
def test_configured_donor_single_capture_protocol(private_root, executable, kind):
    source, extra = _fixture(private_root, kind)
    for phase in ("fresh", "append"):
        if phase == "append":
            _append(source, extra, kind)
        measured = bridge._closed_sqlite_witness(source)
        records = bridge._native_records(executable, source, measured, sqlite_donor=True)
        assert records
        assert measured[0] == _fingerprint("opencode", source, source, source.name, False)
        assert bridge._native_configured_donor(executable, source, None) == (measured, records)
        assert bridge._native_configured_donor(executable, source, measured[0]) == (measured, None)
    # The replay classification happens before normalization, even if the
    # closed image has a schema the bounded native normalizer cannot accept.
    import sqlite3
    from contextlib import closing

    with closing(sqlite3.connect(source)) as donor, donor:
        donor.execute("DROP TABLE project")
    measured = bridge._closed_sqlite_witness(source)
    assert bridge._native_configured_donor(executable, source, measured[0]) == (measured, None)
    assert bridge._native_configured_donor(executable, source, None) is None
    assert bridge._native_configured_donor(executable, source, "not-a-sha") is None
    journal = source.with_name("opencode.db-journal")
    journal.touch(mode=0o600)
    assert bridge._native_configured_donor(executable, source, measured[0]) is None


def _configured_pair(root):
    roots, dbs = _pair(root)
    with Store(dbs[0], existing=True) as store:
        store.archive_instance_id()
        store.set_setting("notebook_id", "synthetic-configured-never-published")
        store.set_setting("tui_auto_sync", False)
    shutil.copyfile(dbs[0], dbs[1])
    dbs[1].chmod(0o600)
    return roots, dbs


@pytest.mark.parametrize("kind", ["1", "2"])
def test_configured_donor_ordinary_single_capture_parity(private_root, monkeypatch, kind):
    from ai_memory import importer
    from check_isolated_bound_append import snapshot

    source, extra = _fixture(private_root, kind)
    roots, dbs = _configured_pair(private_root)
    run_local = bridge._run_local_rust
    legacy_fingerprint = importer._fingerprint
    native_prepare = bridge._native_configured_donor
    calls, stats = [], []

    def run(argv, **kwargs):
        calls.append(argv[1])
        assert Path(argv[0]).readlink().name == "memfd:memory-opencode-json-executable (deleted)"
        return run_local(argv, **kwargs)

    def fingerprint(*args):
        stats.append(args)
        return legacy_fingerprint(*args)

    monkeypatch.setattr(bridge, "_run_local_rust", run)
    monkeypatch.setattr(importer, "_fingerprint", fingerprint)
    for phase in ("fresh", "append"):
        if phase == "append":
            _append(source, extra, kind)
        monkeypatch.chdir(roots[0])
        calls.clear()
        stats.clear()
        with Store(dbs[0], existing=True) as store:
            actual = collect_into(store, "opencode", Path("..") / source.relative_to(private_root))
            assert store._local_collect_no_publish is True
        assert actual["imported_conversations"] == 1
        assert calls == [
            "--private-opencode-select",
            "--private-opencode-decode",
            "--private-opencode-witness",
            "--private-opencode-json",
        ]
        assert stats == []

        # Emulate an older helper that declines the v2 preparation request.
        monkeypatch.chdir(roots[1])
        calls.clear()
        stats.clear()
        monkeypatch.setattr(bridge, "_native_configured_donor", lambda *_: None)
        with Store(dbs[1], existing=True) as store:
            expected = collect_into(store, "opencode", source)
            assert store._local_collect_no_publish is True
        monkeypatch.setattr(bridge, "_native_configured_donor", native_prepare)
        assert actual == expected
        assert calls == [
            "--private-opencode-select",
            "--private-opencode-witness",
            "--private-opencode-decode",
            "--private-opencode-witness",
            "--private-opencode-json",
        ]
        assert len(stats) == 1
        assert snapshot(dbs[0]) == snapshot(dbs[1])

    monkeypatch.chdir(roots[0])
    calls.clear()
    stats.clear()
    with Store(dbs[0], existing=True) as store:
        # Replay is not a configured-local Rust write.
        assert bridge.collect_wheel_opencode(store, source, "local") is None
    assert calls == ["--private-opencode-select", "--private-opencode-decode"]
    assert stats == []
    assert snapshot(dbs[0]) == snapshot(dbs[1])


@pytest.mark.parametrize("kind", ["1", "2"])
def test_configured_donor_final_witness_refusal(private_root, monkeypatch, kind):
    from check_isolated_bound_append import snapshot

    source, _ = _fixture(private_root, kind)
    roots, dbs = _configured_pair(private_root)
    monkeypatch.chdir(roots[0])
    before = snapshot(dbs[0])
    prepare = bridge._native_configured_donor
    run_local = bridge._run_local_rust
    calls = []

    def run(argv, **kwargs):
        calls.append(argv[1])
        return run_local(argv, **kwargs)

    def change_after_prepare(*args):
        prepared = prepare(*args)
        assert prepared is not None and prepared[1]
        source.with_name("opencode.db-journal").touch(mode=0o600)
        return prepared

    def unexpected_legacy(_path):
        pytest.fail("configured donor final witness must not downgrade to Python")

    monkeypatch.setattr(bridge, "_run_local_rust", run)
    monkeypatch.setattr(bridge, "_native_configured_donor", change_after_prepare)
    monkeypatch.setattr(bridge, "_closed_sqlite_witness", unexpected_legacy)
    with Store(dbs[0], existing=True) as store:
        assert bridge.collect_wheel_opencode(store, source, "local") is None
    assert calls == [
        "--private-opencode-select",
        "--private-opencode-decode",
        "--private-opencode-witness",
    ]
    assert snapshot(dbs[0]) == before
