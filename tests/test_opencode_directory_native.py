"""Ordinary directory-shaped OpenCode collection, compared to portable behavior."""

import json
import os
import subprocess
import sys

import pytest
from test_collect_opencode_native_witness import _append, _fixture, _pair
from test_collect_opencode_native_witness import private_root as private_root_fixture
from test_collect_opencode_native_witness import pytestmark as native_wheel_required

from ai_memory import collectors
from ai_memory import rust_opencode_json as bridge
from ai_memory.importer import collect_into
from ai_memory.store import Store

private_root = private_root_fixture
pytestmark = native_wheel_required


@pytest.mark.parametrize("kind", ["1", "2"])
def test_directory_donor_parity(private_root, monkeypatch, kind):
    from check_isolated_bound_append import snapshot

    source, extra = _fixture(private_root, kind)
    roots, dbs = _pair(private_root)
    original = bridge._run_local_rust
    calls = []

    def run(argv, **kwargs):
        calls.append(argv[1])
        return original(argv, **kwargs)

    monkeypatch.setattr(bridge, "_run_local_rust", run)
    for phase in ("fresh", "replay", "append"):
        if phase == "append":
            _append(source, extra, kind)
        monkeypatch.chdir(roots[0])
        calls.clear()
        with monkeypatch.context() as ctx:
            ctx.setattr(
                collectors,
                "collect",
                lambda *_args, **_kwargs: pytest.fail("native directory entered Node collector"),
            )
            with Store(dbs[0], existing=True) as store:
                actual = collect_into(store, "opencode", source.parent)
        assert "--private-opencode-json" in calls
        monkeypatch.chdir(roots[1])
        with monkeypatch.context() as ctx:
            ctx.setattr(bridge, "collect_wheel_opencode", lambda *_: None)
            with Store(dbs[1], existing=True) as store:
                expected = collect_into(store, "opencode", source.parent)
        assert actual == expected
        assert snapshot(dbs[0]) == snapshot(dbs[1])
        with Store(dbs[0], existing=True) as store:
            keys = store.connection.execute(
                "SELECT key FROM checkpoints WHERE key LIKE 'opencode:local:%'"
            ).fetchall()
        assert [row[0] for row in keys] == [f"opencode:local:{source.parent}"]


@pytest.mark.parametrize("change", ["mirror", "directory-replaced"])
def test_directory_donor_mutation_refused_at_write(private_root, monkeypatch, change):
    from check_isolated_bound_append import snapshot

    from ai_memory.diagnostics import PublicInputError

    source, _ = _fixture(private_root, "1")
    roots, dbs = _pair(private_root)
    monkeypatch.chdir(roots[0])
    original = bridge._run_local_rust

    def run(argv, **kwargs):
        if argv[1] == "--private-opencode-json":
            if change == "mirror":
                (source.parent / "storage").mkdir(mode=0o700)
            else:
                retired = source.parent.with_name("previous-donor")
                source.parent.rename(retired)
                source.parent.mkdir(mode=0o700)
                (retired / source.name).rename(source)
        return original(argv, **kwargs)

    monkeypatch.setattr(bridge, "_run_local_rust", run)
    before = snapshot(dbs[0])
    with Store(dbs[0], existing=True) as store, pytest.raises(PublicInputError, match="refused"):
        collect_into(store, "opencode", source.parent)
    assert snapshot(dbs[0]) == before


@pytest.mark.parametrize("entry", ["storage", "project", "opencode.db-wal"])
def test_directory_donor_refuses_ambiguous_layout(private_root, monkeypatch, entry):
    source, _ = _fixture(private_root, "1")
    roots, dbs = _pair(private_root)
    monkeypatch.chdir(roots[0])
    # Dangling paths must not be ignored by directory admission or the DB witness.
    (source.parent / entry).symlink_to(source.parent / "missing")
    original = bridge._run_local_rust

    def run(argv, **kwargs):
        assert argv[1] != "--private-opencode-json"
        return original(argv, **kwargs)

    monkeypatch.setattr(bridge, "_run_local_rust", run)
    with Store(dbs[0], existing=True) as store:
        assert bridge.collect_wheel_opencode(store, source.parent, "local") is None


@pytest.mark.parametrize("kind", ["1", "2"])
def test_installed_cli_directory_donor_without_node(private_root, kind):
    source, extra = _fixture(private_root, kind)
    roots, dbs = _pair(private_root)
    no_node = private_root / "no-node"
    no_node.mkdir(mode=0o700)
    env = {**os.environ, "PATH": str(no_node)}
    for phase in ("fresh", "replay", "append"):
        if phase == "append":
            _append(source, extra, kind)
        result = subprocess.run(
            [
                sys.executable,
                "-m",
                "ai_memory",
                "--db",
                str(dbs[0]),
                "collect",
                "opencode",
                str(source.parent),
            ],
            env=env,
            cwd=roots[0],
            text=True,
            capture_output=True,
            timeout=15,
            check=False,
        )
        assert result.returncode == 0, result.stderr
        payload = json.loads(result.stdout)
        assert payload["unchanged"] is (phase == "replay")
        assert payload["imported_conversations"] == (0 if phase == "replay" else 1)


def _multi_donor(root, version, count=3):
    from contextlib import closing

    from test_audit_collectors import opencode_db

    parent = root / "private-multi-donor"
    parent.mkdir(mode=0o700)
    with closing(opencode_db(parent, version, count=count)) as db, db:
        if version == 1:
            db.execute("DELETE FROM part WHERE id='p-hidden'")
            db.execute(
                "INSERT INTO message VALUES ('m2','s-1',1001,2000,?)",
                (json.dumps({"role": "assistant"}),),
            )
            db.execute(
                "INSERT INTO part VALUES ('p2','m2','s-1',1001,3000,?)",
                (json.dumps({"type": "text", "text": "Second synthetic chat"}),),
            )
        else:
            db.execute(
                "INSERT INTO session_message VALUES ('m2','s-1','assistant',1,1001,3000,?)",
                (json.dumps({"content": [{"type": "text", "text": "Second synthetic chat"}]}),),
            )
    (parent / "opencode.db").chmod(0o600)
    return parent


@pytest.mark.parametrize(("version", "expected_count"), [(1, 3), (2, 2)])
def test_directory_multi_first_import_matches_portable(
    private_root, monkeypatch, version, expected_count
):
    from check_isolated_bound_append import snapshot

    source = _multi_donor(private_root, version)
    roots, dbs = _pair(private_root)
    monkeypatch.chdir(roots[1])
    with monkeypatch.context() as ctx:
        ctx.setattr(bridge, "collect_wheel_opencode", lambda *_: None)
        with Store(dbs[1], existing=True) as store:
            portable = collect_into(store, "opencode", source)
    assert portable["imported_conversations"] == expected_count
    monkeypatch.chdir(roots[0])
    original = bridge._run_local_rust
    calls = []

    def run(argv, **kwargs):
        calls.append(argv[1])
        return original(argv, **kwargs)

    monkeypatch.setattr(bridge, "_run_local_rust", run)
    monkeypatch.setattr(
        collectors,
        "collect",
        lambda *a, **k: pytest.fail("bounded multi-session import reached portable collector"),
    )
    with Store(dbs[0], existing=True) as store:
        actual = collect_into(store, "opencode", source)
    assert actual == portable
    assert calls.count("--private-opencode-json") == 1
    assert snapshot(dbs[0]) == snapshot(dbs[1])

    before = snapshot(dbs[0])
    calls.clear()
    with Store(dbs[0], existing=True) as store:
        repeated = collect_into(store, "opencode", source)
    assert repeated["unchanged"] and repeated["imported_conversations"] == 0
    assert repeated["conversation_ids"] == []
    assert calls.count("--private-opencode-json") == 1
    assert snapshot(dbs[0]) == before

    from ai_memory.diagnostics import PublicInputError

    with Store(dbs[0], existing=True) as store:
        with store.connection:
            store.connection.execute(
                "DELETE FROM checkpoints WHERE key=(SELECT min(key) FROM checkpoints "
                "WHERE key GLOB 'message-version:*')"
            )
        tampered = snapshot(dbs[0])
        with pytest.raises(PublicInputError, match="refused"):
            collect_into(store, "opencode", source)
    assert snapshot(dbs[0]) == tampered


def test_batch_duplicate_record_rolls_back_the_first_insert(private_root, monkeypatch):
    from check_isolated_bound_append import snapshot

    from ai_memory.diagnostics import PublicInputError

    source = _multi_donor(private_root, 2)
    roots, dbs = _pair(private_root)
    monkeypatch.chdir(roots[0])
    original = bridge._run_local_rust

    def run(argv, **kwargs):
        if argv[1] != "--private-opencode-json":
            return original(argv, **kwargs)
        argv = list(argv)
        old = int(argv[2])
        raw = os.pread(old, os.fstat(old).st_size, 0)
        packet = json.loads(raw)
        assert packet["directory_batch"] is True and len(packet["normalized"]) == 2
        # The first conversation stages successfully, then a synthetic duplicate
        # causes batch admission to roll back. No alternate writer is allowed.
        packet["normalized"][1] = packet["normalized"][0]
        new = bridge._seal_packet(json.dumps(packet).encode(), "memory-opencode-json-packet")
        try:
            argv[2] = str(new)
            kwargs["pass_fds"] = tuple(new if fd == old else fd for fd in kwargs["pass_fds"])
            return original(argv, **kwargs)
        finally:
            os.close(new)

    monkeypatch.setattr(bridge, "_run_local_rust", run)
    monkeypatch.setattr(collectors, "collect", lambda *a, **k: pytest.fail("unexpected retry"))
    before = snapshot(dbs[0])
    with Store(dbs[0], existing=True) as store, pytest.raises(PublicInputError, match="refused"):
        collect_into(store, "opencode", source)
    assert snapshot(dbs[0]) == before


def test_oversize_multi_donor_declines_before_writer(private_root, monkeypatch):
    from check_isolated_bound_append import snapshot

    source = _multi_donor(private_root, 1, count=17)
    roots, dbs = _pair(private_root)
    monkeypatch.chdir(roots[0])
    original = bridge._run_local_rust

    def run(argv, **kwargs):
        assert argv[1] != "--private-opencode-json"
        return original(argv, **kwargs)

    monkeypatch.setattr(bridge, "_run_local_rust", run)
    before = snapshot(dbs[0])
    with Store(dbs[0], existing=True) as store:
        assert bridge.collect_wheel_opencode(store, source, "local") is None
    assert snapshot(dbs[0]) == before


def test_v2_reused_native_id_takes_portable_path_before_writer(private_root, monkeypatch):
    import sqlite3
    from contextlib import closing

    source = _multi_donor(private_root, 2)
    with closing(sqlite3.connect(source / "opencode.db")) as db, db:
        db.execute("UPDATE session_message SET id='m' WHERE session_id='s-1'")
    roots, dbs = _pair(private_root)
    monkeypatch.chdir(roots[0])
    original = bridge._run_local_rust
    calls = []

    def run(argv, **kwargs):
        calls.append(argv[1])
        return original(argv, **kwargs)

    monkeypatch.setattr(bridge, "_run_local_rust", run)
    with Store(dbs[0], existing=True) as store:
        result = collect_into(store, "opencode", source)
        shared = store.connection.execute(
            "SELECT count(DISTINCT conversation_id) FROM messages WHERE native_id='m'"
        ).fetchone()[0]
    assert result["imported_conversations"] == shared == 2
    assert "--private-opencode-decode" in calls
    assert "--private-opencode-json" not in calls
