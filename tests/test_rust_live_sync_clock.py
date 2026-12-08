import os
import subprocess
import sys
from pathlib import Path

import pytest

from ai_memory.store import Store


def test_installed_rust_decides_live_automatic_sync(tmp_path, monkeypatch):
    from ai_memory import rust_live_sync_clock

    configured = os.environ.get("AI_MEMORY_RUST_LIVE_SYNC_TEST_BIN")
    if not configured:
        pytest.skip("requires the built live sync clock")
    monkeypatch.setattr(rust_live_sync_clock, "_binary", lambda: Path(configured))
    with Store(tmp_path / "archive.sqlite") as store:
        store.set_setting("tui_auto_sync", True)
        store.set_setting("notebook_id", "fixture-notebook")
        legacy = store._auto_sync_due_python
        cases = [
            ("", None),
            (
                """INSERT INTO segments(id,state,revision,created_at,content_hash)
                  VALUES('S','sealed',2,'2026-12-05','fixture')""",
                0,
            ),
            (
                """INSERT INTO sync_jobs(segment_id,revision,title,stage,next_attempt)
                 VALUES('S',1,'old.md','uncertain',1800),
                       ('S',2,'new.md','pending',0)""",
                1800,
            ),
            ("UPDATE sync_jobs SET stage='missing' WHERE revision=1", None),
        ]
        for sql, expected in cases:
            if sql:
                with store.connection:
                    store.connection.execute(sql)
            assert legacy() == expected
            monkeypatch.setattr(
                store,
                "_auto_sync_due_python",
                lambda: pytest.fail("ordinary decision fell back to Python"),
            )
            assert store.auto_sync_due() == expected
        store.set_setting("tui_auto_sync", False)
        assert store.auto_sync_due() is None


def test_missing_native_binary_uses_existing_clock(tmp_path, monkeypatch):
    from ai_memory import rust_live_sync_clock

    monkeypatch.setattr(rust_live_sync_clock, "_binary", lambda: tmp_path / "absent")
    with Store(tmp_path / "archive.sqlite") as store:
        assert store.auto_sync_due() is None


def test_live_clock_is_installed_on_default_path(tmp_path, monkeypatch):
    from ai_memory.rust_live_sync_clock import _binary, live_auto_due

    if not os.environ.get("AI_MEMORY_REQUIRE_BUNDLED_SYNC"):
        pytest.skip("only run against the installed native wheel")
    assert _binary().is_file()
    with Store(tmp_path / "archive.sqlite") as store:
        assert live_auto_due(store) == (True, None)
        store.set_setting("tui_auto_sync", True)
        store.set_setting("notebook_id", "fixture-notebook")
        store.connection.execute(
            """INSERT INTO segments(id,state,revision,created_at,content_hash)
               VALUES('S','sealed',2,'2026-12-05','fixture')"""
        )
        # A separate reader must not decide from a different transaction.
        assert live_auto_due(store) == (False, None)
        store.connection.commit()
        assert live_auto_due(store) == (True, 0)
        assert store.auto_sync_due() == 0
        # Ordinary installed CLI must defer before opening any provider.
        with store.connection:
            store.connection.execute(
                """INSERT INTO sync_jobs(segment_id,revision,title,stage,next_attempt)
                   VALUES('S',2,'future.md','pending',253402300799)"""
            )
        cli = Path(sys.executable).with_name("ai-memory")
        result = subprocess.run(
            [cli, "--db", store.path, "sync", "--automatic"],
            capture_output=True,
            timeout=10,
            check=True,
        )
        assert result.stdout == result.stderr == b""
        assert store.get_setting("automatic_sync_started_at") is None

    # The paired runtime now admits eligible jobs through the installed ABI
    # rather than the old reconciliation subprocess. Keep a real witness at
    # that boundary and use only a synthetic provider.
    import asyncio

    from test_native_sync_job_installed import A, admit_archive, witness_native_jobs
    from test_store import conversation
    from test_sync import Remote

    from ai_memory.segments import SegmentBuilder
    from ai_memory.sync import SyncEngine

    traces = witness_native_jobs(monkeypatch)

    async def manual_with_lost_response():
        provider = Remote()
        provider.lose_response = True
        db = tmp_path / "manual.sqlite"
        md = tmp_path / "md"
        with Store(db) as store:
            admit_archive(store)
            store.ingest(conversation())
            engine = SyncEngine(store, SegmentBuilder(store), provider, md)
            assert (await engine.run_once())["completed"] == 0
            assert store.connection.execute("SELECT stage FROM sync_jobs").fetchone()[0] == (
                "uncertain"
            )
            with store.connection:
                store.connection.execute("UPDATE sync_jobs SET next_attempt=0")
        with Store(db, existing=True) as store:
            engine = SyncEngine(store, SegmentBuilder(store), provider, md)
            assert (await engine.run_once())["completed"] == 1
            await engine.run_once()
            assert store.connection.execute("SELECT stage FROM sync_jobs").fetchone()[0] == "done"
        assert len(provider.sources) == 1
        assert sum(op[0] == "upload" for op in provider.operations) == 1
        assert traces[0] == ("pending", False, A.VALIDATE_THEN_FRESH)
        assert any(stage == "uncertain" and action != A.VALIDATE_THEN_FRESH
                   for stage, _, action in traces[1:])

    asyncio.run(manual_with_lost_response())


def test_native_cache_observes_other_writer_and_cold_due(tmp_path, monkeypatch):
    from ai_memory import cold_archive, rust_live_sync_clock
    from ai_memory.web_docs_publication import enable_web_docs

    configured = os.environ.get("AI_MEMORY_RUST_LIVE_SYNC_TEST_BIN")
    if not configured:
        pytest.skip("requires the built live sync clock")
    monkeypatch.setattr(rust_live_sync_clock, "_binary", lambda: Path(configured))
    path = tmp_path / "archive.sqlite"
    with Store(path) as store, Store(path) as writer:
        assert rust_live_sync_clock.live_auto_due(store) == (True, None)
        writer.set_setting("notebook_id", "fixture-notebook")
        writer.set_setting("tui_auto_sync", True)
        writer.set_setting(cold_archive.ENABLED, True)
        enable_web_docs(writer, 1)
        writer.set_setting(cold_archive.NEXT_CHECK, 16000.25)
        assert rust_live_sync_clock.live_auto_due(store) == (True, 16000.25)
        assert store.auto_sync_due() == store._auto_sync_due_python() == 16000.25
        writer.set_setting(cold_archive.PLAN, {"parents": ["OLD"], "children": ["NEW"]})
        assert rust_live_sync_clock.live_auto_due(store) == (False, None)
        assert store.auto_sync_due() == store._auto_sync_due_python()


@pytest.mark.parametrize("started_enabled", [False, True])
def test_store_discards_native_due_if_other_writer_commits(tmp_path, monkeypatch, started_enabled):
    from test_store import conversation

    from ai_memory import rust_live_sync_clock

    path = tmp_path / "archive.sqlite"
    helper = tmp_path / "memory-rust-sync-clock"
    helper.touch()
    with Store(path) as store, Store(path) as writer:
        writer.set_setting("notebook_id", "fixture-notebook")
        writer.set_setting("tui_auto_sync", started_enabled)
        writer.ingest(conversation())
        monkeypatch.setattr(rust_live_sync_clock, "_binary", lambda: helper)

        def clock(_path, _identity):
            stale_due = 0 if started_enabled else None
            assert store._auto_sync_due_python() == stale_due
            writer.set_setting("tui_auto_sync", not started_enabled)
            return True, stale_due

        monkeypatch.setattr(rust_live_sync_clock, "read_auto_due", clock)
        assert store.auto_sync_due() == (None if started_enabled else 0)
        assert getattr(store, "_native_sync_clock", None) is None


def test_native_cache_observes_same_path_helper_replacement(tmp_path, monkeypatch):
    from ai_memory import rust_live_sync_clock

    helper = tmp_path / "memory-rust-sync-clock"
    helper.write_text("before")
    monkeypatch.setattr(rust_live_sync_clock, "_binary", lambda: helper)
    answers = iter([(True, None), (True, 0)])
    monkeypatch.setattr(rust_live_sync_clock, "read_auto_due", lambda *_args: next(answers))

    with Store(tmp_path / "archive.sqlite") as store:
        assert rust_live_sync_clock.live_auto_due(store) == (True, None)
        assert rust_live_sync_clock.live_auto_due(store) == (True, None)
        replacement = tmp_path / "replacement"
        replacement.write_text("after!")
        replacement.replace(helper)
        assert rust_live_sync_clock.live_auto_due(store) == (True, 0)
        assert rust_live_sync_clock.live_auto_due(store) == (True, 0)


async def test_native_gate_wakes_one_real_worker_cycle_then_idles(tmp_path, monkeypatch):
    from test_store import conversation
    from test_sync import Remote

    from ai_memory import rust_live_sync_clock
    from ai_memory.cli import sync_archive

    configured = os.environ.get("AI_MEMORY_RUST_LIVE_SYNC_TEST_BIN")
    if not configured:
        pytest.skip("requires the built live sync clock")
    # Exercise the trusted shipped executable on a paired install. A build
    # tree override is valid for the editable clock test, not for a pinned
    # installed archive queue owner.
    if not rust_live_sync_clock._binary().is_file():
        monkeypatch.setattr(rust_live_sync_clock, "_binary", lambda: Path(configured))

    class ObservedRemote(Remote):
        visits = 0

        async def close(self):
            self.visits += 1

    remote = ObservedRemote()
    monkeypatch.setattr("ai_memory.notebook.NotebookLMAdapter", lambda *_args: remote)
    with Store(tmp_path / "archive.sqlite") as store:
        store.set_setting("tui_auto_sync", True)
        store.set_setting("notebook_id", "fixture-notebook")
        store.set_setting("archive_instance_id", "ab" * 16)
        dot = conversation(external_id="dot:test")
        dot["platform"] = "chatgpt"
        store.ingest(dot)
        assert await sync_archive(store, automatic=True) == {"automatic": "idle"}
        assert remote.visits == 0
        store.ingest(conversation(external_id="publishable"))
        result = await sync_archive(store, automatic=True)
        assert result["completed"] == 1, result
        assert remote.visits == 1
        assert await sync_archive(store, automatic=True) == {"automatic": "idle"}
        assert remote.visits == 1
        assert sum(op == "upload" for op, _ in remote.operations) == 1


def test_tui_uses_native_clock_for_coherent_committed_snapshot(tmp_path, monkeypatch):
    from test_store import conversation

    from ai_memory import rust_live_sync_clock
    from mem_backend import Backend

    configured = os.environ.get("AI_MEMORY_RUST_LIVE_SYNC_TEST_BIN")
    if not configured:
        pytest.skip("requires the built live sync clock")
    monkeypatch.setattr(rust_live_sync_clock, "_binary", lambda: Path(configured))
    with Store(tmp_path / "archive.sqlite") as store:
        store.set_setting("tui_auto_sync", True)
        store.set_setting("notebook_id", "fixture-notebook")
        store.ingest(conversation())
        monkeypatch.setattr(
            Store,
            "_auto_sync_due_python",
            lambda self: pytest.fail("the coherent TUI snapshot repeated the Python decision"),
        )
        assert Backend(store.path).snapshot()["auto_sync_due"] == 0


def test_tui_defers_a_native_answer_if_capture_changed_the_snapshot(tmp_path, monkeypatch):
    from test_store import conversation

    from ai_memory import rust_live_sync_clock
    from mem_backend import Backend

    configured = os.environ.get("AI_MEMORY_RUST_LIVE_SYNC_TEST_BIN")
    if not configured:
        pytest.skip("requires the built live sync clock")
    monkeypatch.setattr(rust_live_sync_clock, "_binary", lambda: Path(configured))
    read_auto_due = rust_live_sync_clock.read_auto_due
    with Store(tmp_path / "archive.sqlite") as writer:
        writer.set_setting("tui_auto_sync", True)
        writer.set_setting("notebook_id", "fixture-notebook")
        writer.ingest(conversation())

        def concurrent_change(path, identity):
            answer = read_auto_due(path, identity)
            assert answer == (True, 0)
            writer.set_setting("tui_auto_sync", False)
            return answer

        monkeypatch.setattr(rust_live_sync_clock, "read_auto_due", concurrent_change)
        assert Backend(writer.path).snapshot()["auto_sync_due"] is None


def test_prepare_rechecks_archive_path_identity_after_helper(tmp_path, monkeypatch):
    from ai_memory import rust_live_sync_clock

    configured = os.environ.get("AI_MEMORY_RUST_LIVE_SYNC_TEST_BIN")
    if not configured:
        pytest.skip("requires the built live sync clock")
    monkeypatch.setattr(rust_live_sync_clock, "_binary", lambda: Path(configured))
    path = tmp_path / "archive.sqlite"
    replacement = tmp_path / "replacement.sqlite"
    with Store(replacement) as writer, writer.connection as db:
        db.execute(
            """INSERT INTO segments(id,state,revision,created_at)
               VALUES ('changed','open',1,'2026-01-01')"""
        )
    with Store(path) as store:
        read_clock = rust_live_sync_clock._read_clock

        def observe_before_replace(*args):
            answer = read_clock(*args)
            assert answer == b"unchanged\n"
            replacement.replace(path)
            return answer

        monkeypatch.setattr(rust_live_sync_clock, "_read_clock", observe_before_replace)
        assert rust_live_sync_clock.needs_local_preparation(store)


async def test_manual_sync_skips_local_rebuild_but_checks_remote_inventory(tmp_path, monkeypatch):
    from test_store import conversation
    from test_sync import Remote

    from ai_memory import rust_live_sync_clock
    from ai_memory.segments import SegmentBuilder
    from ai_memory.sync import SyncEngine

    configured = os.environ.get("AI_MEMORY_RUST_LIVE_SYNC_TEST_BIN")
    if not configured:
        pytest.skip("requires the built live sync clock")
    monkeypatch.setattr(rust_live_sync_clock, "_binary", lambda: Path(configured))

    class ObservedRemote(Remote):
        inventories = 0

        async def list_sources(self):
            self.inventories += 1
            return await super().list_sources()

    remote = ObservedRemote()
    with Store(tmp_path / "archive.sqlite") as store:
        store.ingest(conversation())
        builder = SegmentBuilder(store)
        local_builds = 0
        original_build = builder.build

        def build():
            nonlocal local_builds
            local_builds += 1
            return original_build()

        monkeypatch.setattr(builder, "build", build)
        engine = SyncEngine(store, builder, remote, tmp_path / "exports")
        assert (await engine.run_once())["completed"] == 1
        assert local_builds == 1
        first_inventories = remote.inventories
        assert (await engine.run_once())["completed"] == 0
        assert remote.inventories > first_inventories
        assert local_builds == 1
        store.ingest(conversation(external_id="new-work"))
        assert (await engine.run_once())["completed"] == 1
        assert local_builds == 2


@pytest.mark.parametrize("stage", ["registered", "processing", "ready"])
def test_older_exact_adoption_holds_successor_until_mapping(tmp_path, monkeypatch, stage):
    from ai_memory import rust_live_sync_clock
    from ai_memory.sync_schedule import read_hold_roots

    configured = os.environ.get("AI_MEMORY_RUST_LIVE_SYNC_TEST_BIN")
    with Store(tmp_path / "archive.sqlite") as store:
        store.set_setting("tui_auto_sync", True)
        store.set_setting("notebook_id", "fixture-notebook")
        with store.connection as db:
            db.execute(
                """INSERT INTO segments(id,state,revision,created_at,content_hash)
                   VALUES('S','sealed',2,'2026-12-05','fixture')"""
            )
            db.execute("""INSERT INTO outbound_revisions VALUES('S',1,3,'fixture',X'11')""")
            db.execute(
                """INSERT INTO sync_jobs(segment_id,revision,title,stage,next_attempt,
                                         new_source_id,failure_phase)
                   VALUES('S',1,'old.md',?,1800,'original','readiness'),
                         ('S',2,'new.md','pending',0,NULL,NULL)""",
                (stage,),
            )
            db.execute("INSERT INTO checkpoints VALUES('source-adoption:original','discovered')")
        assert read_hold_roots(store.connection) == {"S"}
        assert store._auto_sync_due_python() == 1800
        if configured:
            monkeypatch.setattr(rust_live_sync_clock, "_binary", lambda: Path(configured))
            assert rust_live_sync_clock.live_auto_due(store) == (True, 1800)


@pytest.mark.parametrize("cached", [False, True])
def test_auto_due_rechecks_archive_path_identity_before_accepting_answer(
    tmp_path, monkeypatch, cached
):
    from ai_memory import rust_live_sync_clock

    path = tmp_path / "archive.sqlite"
    replacement = tmp_path / "replacement.sqlite"
    helper = tmp_path / "memory-rust-sync-clock"
    helper.touch()
    with Store(replacement) as writer:
        writer.set_setting("notebook_id", "different-notebook")
    with Store(path) as store:
        monkeypatch.setattr(rust_live_sync_clock, "_binary", lambda: helper)
        if cached:
            monkeypatch.setattr(rust_live_sync_clock, "read_auto_due", lambda *_: (True, None))
            assert rust_live_sync_clock.live_auto_due(store) == (True, None)
            take_stamp = rust_live_sync_clock._change_stamp

            def stamp_then_replace(*args):
                stamp = take_stamp(*args)
                replacement.replace(path)
                return stamp

            monkeypatch.setattr(rust_live_sync_clock, "_change_stamp", stamp_then_replace)
        else:

            def answer_then_replace(*_):
                replacement.replace(path)
                return True, None

            monkeypatch.setattr(rust_live_sync_clock, "read_auto_due", answer_then_replace)
        assert rust_live_sync_clock.live_auto_due(store) == (False, None)
