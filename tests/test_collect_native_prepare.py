"""Installed Codex prepare receipt and ordinary route parity."""

import hashlib
import json
import os
import shutil
import sqlite3
import subprocess
import sys
import tempfile
from contextlib import closing
from pathlib import Path

import pytest

from ai_memory import collectors
from ai_memory import rust_codex_first as bridge
from ai_memory.importer import _fingerprint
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
    for name in (*bridge._ENV, "AI_MEMORY_DB"):
        monkeypatch.delenv(name, raising=False)
    with tempfile.TemporaryDirectory(prefix="memory-prepare-test-", dir=Path.home()) as work:
        yield Path(work)


def _message(mid, role, text, second):
    return {
        "timestamp": f"2026-01-01T12:00:0{second}Z",
        "type": "response_item",
        "payload": {
            "type": "message",
            "role": role,
            "id": mid,
            "content": [{"type": "input_text" if role == "user" else "output_text", "text": text}],
        },
    }


def _source(root):
    source = root / "rollout-synthetic.jsonl"
    rows = [
        {
            "timestamp": "2026-01-01T12:00:00Z",
            "type": "session_meta",
            "payload": {
                "id": "native-prepare-synthetic",
                "timestamp": "2026-01-01T12:00:00.000Z",
                "cwd": "/synthetic/project",
                "originator": "cli",
                "cli_version": "fixture",
            },
        },
        _message("question", "user", "Synthetic question Монгол 🦀", 1),
        _message("answer", "assistant", "Synthetic answer", 2),
    ]
    source.write_text("".join(json.dumps(row, ensure_ascii=False) + "\n" for row in rows))
    source.chmod(0o600)
    return source


def _receipt(source):
    raw, identity = bridge._pinned_read(source, bridge._MAX_WIRE, None)
    return (
        _fingerprint("codex", source, source, source.name, False),
        hashlib.sha256(raw).hexdigest(),
        identity,
    )


def _snapshot(path):
    with closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True)) as db:
        assert db.execute("PRAGMA quick_check").fetchone() == ("ok",)
        assert db.execute("PRAGMA foreign_key_check").fetchall() == []
        return list(db.iterdump())


def _archives(root):
    roots = [root / name for name in ("native", "oracle")]
    for path in roots:
        path.mkdir(mode=0o700)
        (path / "data").mkdir(mode=0o700)
    dbs = [path / "data/conversations.sqlite" for path in roots]
    with Store(dbs[0]):
        pass
    shutil.copyfile(dbs[0], dbs[1])
    dbs[1].chmod(0o600)
    return roots, dbs


def test_native_prepare_receipt_and_refusals(private_root):
    source = _source(private_root)
    artifact, pin, size = bridge._wheel_artifact()
    binary, _ = bridge._pinned_read(
        artifact, bridge._MAX_BINARY, pin, executable=True, installed=True
    )
    assert len(binary) == size
    executable = _seal_packet(binary, "memory-codex-first-executable")
    try:
        os.fchmod(executable, 0o500)
        original = source.read_bytes()
        assert bridge._native_codex_prepare(executable, source) == _receipt(source)
        with source.open("ab") as stream:
            stream.write(b"\n")
        assert bridge._native_codex_prepare(executable, source) == _receipt(source)
        assert source.read_bytes() == original + b"\n"
        empty = private_root / "empty.jsonl"
        empty.touch(mode=0o600)
        alias = private_root / "alias.jsonl"
        alias.symlink_to(source)
        wide = private_root / "wide.jsonl"
        wide.write_bytes(original)
        wide.chmod(0o644)
        wrong = private_root / "wrong.txt"
        wrong.write_bytes(original)
        wrong.chmod(0o600)
        indexed = private_root / "sessions"
        indexed.mkdir(mode=0o700)
        indexed_source = indexed / source.name
        indexed_source.write_bytes(original)
        indexed_source.chmod(0o600)
        for denied in (
            empty,
            alias,
            wide,
            wrong,
            indexed_source,
            private_root / "absent.jsonl",
            Path(source.name),
        ):
            assert bridge._native_codex_prepare(executable, denied) is None
        hardlink = private_root / "hardlink.jsonl"
        os.link(source, hardlink)
        assert bridge._native_codex_prepare(executable, source) is None
        hardlink.unlink()
        unsealed = os.memfd_create("memory-codex-prepare-packet", os.MFD_ALLOW_SEALING)
        try:
            os.write(unsealed, json.dumps({"version": 1, "source": str(source)}).encode())
            result = subprocess.run(
                [f"/proc/self/fd/{executable}", "--private-codex-prepare", str(unsealed)],
                pass_fds=(executable, unsealed),
                capture_output=True,
                timeout=5,
            )
            assert (result.returncode, result.stdout, result.stderr) == (
                1,
                b"",
                b"codex_prepare_legacy\n",
            )
        finally:
            os.close(unsealed)
        assert not (private_root / "data").exists()
    finally:
        os.close(executable)


def test_ordinary_collect_uses_native_prepare_and_matches_old_preflight(private_root, monkeypatch):
    source = _source(private_root)
    roots, dbs = _archives(private_root)
    command = Path(sys.executable).absolute().with_name("ai-memory")
    assert command.read_bytes().startswith(b"\x7fELF")
    reads, calls = [], []
    pinned_read, run_local = bridge._pinned_read, bridge._run_local_rust
    prepare = bridge._native_codex_prepare
    select = bridge._native_codex_select_source
    selections = []
    legacy_select = collectors.selected_source

    def select_legacy(path):
        selections.append(path)
        return legacy_select(path)

    monkeypatch.setattr(collectors, "selected_source", select_legacy)

    def read(path, *args, **kwargs):
        if path == source:
            reads.append(path)
        return pinned_read(path, *args, **kwargs)

    def run(argv, **kwargs):
        if argv[1].startswith("--private-codex-"):
            calls.append(argv[1])
            assert Path(argv[0]).readlink().name == "memfd:memory-codex-first-executable (deleted)"
        return run_local(argv, **kwargs)

    monkeypatch.setattr(bridge, "_pinned_read", read)
    monkeypatch.setattr(bridge, "_run_local_rust", run)
    for phase in ("fresh", "append", "replay"):
        if phase == "append":
            with source.open("a") as stream:
                stream.write(
                    json.dumps(_message("added", "assistant", "Synthetic append", 3)) + "\n"
                )
        monkeypatch.chdir(roots[0])
        calls.clear()
        reads.clear()
        selections.clear()
        with Store(dbs[0], existing=True) as store:
            actual = bridge.collect_reviewed_codex(store, Path("..") / source.name, "local")
        assert actual is not None and actual["unchanged"] is (phase == "replay")
        assert calls == [
            "--private-codex-select-source",
            "--private-codex-prepare",
            "--private-codex-decode",
            "--private-codex-prepare",
            "--private-codex-first",
        ]
        assert reads == [] and selections == []
        monkeypatch.chdir(roots[1])
        calls.clear()
        reads.clear()
        monkeypatch.setattr(bridge, "_native_codex_select_source", lambda *_: None)
        monkeypatch.setattr(bridge, "_native_codex_prepare", lambda *_: None)
        with Store(dbs[1], existing=True) as store:
            expected = bridge.collect_reviewed_codex(store, source, "local")
        monkeypatch.setattr(bridge, "_native_codex_prepare", prepare)
        monkeypatch.setattr(bridge, "_native_codex_select_source", select)
        assert selections and selections[0] == source
        assert actual == expected
        assert reads == [source, source]
        assert _snapshot(dbs[0]) == _snapshot(dbs[1])
        public = subprocess.run(
            [command, "collect", "codex", source], cwd=roots[0], capture_output=True, timeout=30
        )
        assert public.returncode == 0 and public.stderr == b""
        assert json.loads(public.stdout)["unchanged"] is True
        assert _snapshot(dbs[0]) == _snapshot(dbs[1])


@pytest.mark.parametrize("change", ["bytes", "same_bytes_new_inode", "mtime", "refused"])
def test_changed_source_after_native_prepare_never_starts_writer(private_root, monkeypatch, change):
    source = _source(private_root)
    roots, dbs = _archives(private_root)
    monkeypatch.chdir(roots[0])
    before = _snapshot(dbs[0])
    decode, run_local = bridge._native_codex_records, bridge._run_local_rust
    prepare = bridge._native_codex_prepare
    calls, receipts, reads = [], [], []
    pinned_read = bridge._pinned_read

    def read(path, *args, **kwargs):
        if path == source:
            reads.append(path)
        return pinned_read(path, *args, **kwargs)

    def witness(*args):
        value = prepare(*args)
        receipts.append(value)
        if change == "refused" and len(receipts) == 2:
            return None
        return value

    def run(argv, **kwargs):
        calls.append(argv[1])
        return run_local(argv, **kwargs)

    def change_after_decode(*args):
        records = decode(*args)
        assert records
        if change == "bytes":
            with source.open("ab") as stream:
                stream.write(b"\n")
        elif change == "same_bytes_new_inode":
            replacement = source.with_name("replacement.jsonl")
            replacement.write_bytes(source.read_bytes())
            replacement.chmod(0o600)
            replacement.replace(source)
        elif change == "mtime":
            st = source.stat()
            os.utime(source, ns=(st.st_atime_ns, st.st_mtime_ns + 1_000_000_000))
        return records

    monkeypatch.setattr(bridge, "_run_local_rust", run)
    monkeypatch.setattr(bridge, "_native_codex_records", change_after_decode)
    monkeypatch.setattr(bridge, "_native_codex_prepare", witness)
    monkeypatch.setattr(bridge, "_pinned_read", read)
    with Store(dbs[0], existing=True) as store:
        assert bridge.collect_reviewed_codex(store, source, "local") is None
    assert calls == [
        "--private-codex-select-source",
        "--private-codex-prepare",
        "--private-codex-decode",
        "--private-codex-prepare",
    ]
    assert reads == []
    assert len(receipts) == 2 and receipts[0] is not None and receipts[1] is not None
    if change == "refused":
        assert receipts[0] == receipts[1]
    else:
        assert receipts[0] != receipts[1]
        if change != "bytes":
            assert receipts[0][1] == receipts[1][1]
    assert _snapshot(dbs[0]) == before


def test_native_explicit_selection_matches_python_scope(private_root, monkeypatch):
    source = _source(private_root)
    monkeypatch.chdir(private_root)
    child = private_root / "child"
    child.mkdir(mode=0o700)
    unicode_dir = private_root / "Монгол"
    unicode_dir.mkdir(mode=0o700)
    unicode_source = unicode_dir / source.name
    shutil.copyfile(source, unicode_source)
    alias = private_root / "alias.jsonl"
    alias.symlink_to(source)
    dir_alias = private_root / "dir-alias"
    dir_alias.symlink_to(unicode_dir, target_is_directory=True)
    indexed = []
    for name in ("sessions", "archived_sessions"):
        directory = private_root / name
        directory.mkdir(mode=0o700)
        candidate = directory / source.name
        shutil.copyfile(source, candidate)
        indexed.append(candidate)
    for name in ("rollout.jsonl.zst", "opencode.db", ".jsonl", "notes.txt"):
        (private_root / name).write_bytes(b"fixture")
    directory_source = private_root / "directory.jsonl"
    directory_source.mkdir(mode=0o700)
    fifo = private_root / "fifo.jsonl"
    os.mkfifo(fifo, 0o600)
    artifact, pin, size = bridge._wheel_artifact()
    binary, _ = bridge._pinned_read(
        artifact, bridge._MAX_BINARY, pin, executable=True, installed=True
    )
    assert len(binary) == size
    executable = _seal_packet(binary, "memory-codex-first-executable")
    try:
        os.fchmod(executable, 0o500)
        accepted = [
            source,
            Path(source.name),
            child / ".." / source.name,
            unicode_source,
            Path("~") / source.relative_to(Path.home()),
            Path("./" + source.name),
            str(private_root) + "//" + source.name,
        ]
        for candidate in accepted:
            assert bridge._native_codex_select_source(executable, candidate) == (
                collectors.selected_source(candidate)
            )
        denied = [
            alias,
            dir_alias / source.name,
            *indexed,
            private_root / "absent.jsonl",
            private_root / "rollout.jsonl.zst",
            private_root / "opencode.db",
            private_root / ".jsonl",
            private_root / "notes.txt",
            directory_source,
            fifo,
            private_root / "absent" / ".." / source.name,
            "/" + str(source),
        ]
        for candidate in denied:
            assert bridge._native_codex_select_source(executable, candidate) is None
        unsealed = os.memfd_create("memory-codex-select-packet", os.MFD_ALLOW_SEALING)
        try:
            os.write(unsealed, json.dumps({"version": 1, "source": str(source)}).encode())
            result = subprocess.run(
                [f"/proc/self/fd/{executable}", "--private-codex-select-source", str(unsealed)],
                pass_fds=(executable, unsealed),
                capture_output=True,
                timeout=5,
            )
            assert (result.returncode, result.stdout, result.stderr) == (
                1,
                b"",
                b"codex_select_legacy\n",
            )
        finally:
            os.close(unsealed)
        assert not (private_root / "data").exists()
    finally:
        os.close(executable)


def test_native_selection_refusal_never_dispatches_writer(private_root, monkeypatch):
    source = _source(private_root)
    roots, dbs = _archives(private_root)
    alias = private_root / "alias.jsonl"
    alias.symlink_to(source)
    indexed = private_root / "sessions"
    indexed.mkdir(mode=0o700)
    indexed_source = indexed / source.name
    shutil.copyfile(source, indexed_source)
    indexed_source.chmod(0o600)
    monkeypatch.chdir(roots[0])
    before = _snapshot(dbs[0])
    run_local = bridge._run_local_rust
    calls = []

    def run(argv, **kwargs):
        calls.append(argv[1])
        return run_local(argv, **kwargs)

    monkeypatch.setattr(bridge, "_run_local_rust", run)
    for candidate in (alias, indexed_source, private_root / "absent.jsonl"):
        calls.clear()
        with Store(dbs[0], existing=True) as store:
            assert bridge.collect_reviewed_codex(store, candidate, "local") is None
        assert calls == ["--private-codex-select-source"]
        assert _snapshot(dbs[0]) == before
