import os
from types import SimpleNamespace

from test_store import conversation

from ai_memory import auto_publish
from ai_memory.store import Store


def test_capture_starts_at_most_one_detached_publisher(tmp_path, monkeypatch):
    launched = []
    inherited = []

    def popen(argv, **kwargs):
        launched.append((argv, kwargs))
        inherited.append(os.dup(kwargs["pass_fds"][0]))

    monkeypatch.setattr(
        auto_publish,
        "subprocess",
        SimpleNamespace(Popen=popen, DEVNULL=auto_publish.subprocess.DEVNULL),
    )
    try:
        with Store(tmp_path / "archive.sqlite") as store:
            store.ingest(conversation())
            auto_publish.kick_sync(store)
            assert not launched
            store.set_setting("notebook_id", "synthetic-notebook")
            auto_publish.kick_sync(store)
            assert not launched
            store.set_setting("tui_auto_sync", True)
            auto_publish.kick_sync(store)
            auto_publish.kick_sync(store)
            assert len(launched) == 1
            argv, options = launched[0]
            assert argv[1:3] == ["-m", "ai_memory.auto_publish"]
            assert tuple(map(int, argv[-2:])) == store.telemetry_file_identity
            assert options["start_new_session"] is True
            assert options["stdout"] == auto_publish.subprocess.DEVNULL
            os.close(inherited.pop())
            auto_publish.kick_sync(store)
            assert len(launched) == 2
    finally:
        for fd in inherited:
            os.close(fd)


async def test_worker_consumes_trailing_capture_after_the_debounce(tmp_path, monkeypatch):
    from ai_memory import cli

    clock = [1_000]
    changes = [0]
    sends = []

    async def sleep(seconds):
        clock[0] += seconds

    async def sync(_, *, automatic):
        assert automatic
        sends.append(clock[0])
        if len(sends) == 1:
            # An import lands while that first source is being verified.
            changes.append(0)
        changes.pop(0)
        store.set_setting(auto_publish.STARTED_AT, clock[0])
        return {"completed": 1}

    monkeypatch.setattr(auto_publish, "time", SimpleNamespace(time=lambda: clock[0]))
    monkeypatch.setattr(auto_publish.asyncio, "sleep", sleep)
    monkeypatch.setattr(cli, "sync_archive", sync)
    with Store(tmp_path / "archive.sqlite") as store:
        monkeypatch.setattr(store, "auto_sync_due", lambda: changes[0] if changes else None)
        with auto_publish._lock(store.path, ".publish-worker.lock") as fd:
            await auto_publish._publish(store, os.dup(fd))
        assert sends == [1_000, 1_600]
        with auto_publish._lock(store.path, ".publish-worker.lock", nonblocking=True) as fd:
            assert fd is not None


async def test_worker_stops_when_outbound_snapshot_conflicts(tmp_path, monkeypatch):
    from ai_memory import cli

    calls = 0

    async def sync(_store, *, automatic):
        nonlocal calls
        assert automatic
        calls += 1
        return {"blocked": [{"reason": "outbound_snapshot_conflict"}]}

    with Store(tmp_path / "archive.sqlite") as store:
        monkeypatch.setattr(store, "auto_sync_due", lambda: 0 if calls < 2 else None)
        monkeypatch.setattr(cli, "sync_archive", sync)
        with auto_publish._lock(store.path, ".publish-worker.lock") as fd:
            await auto_publish._publish(store, os.dup(fd))
        assert calls == 1


async def test_automatic_cli_never_opens_provider_after_archive_path_is_replaced(
    tmp_path, monkeypatch
):
    import pytest

    from ai_memory import notebook
    from ai_memory.cli import sync_archive

    path = tmp_path / "archive.sqlite"
    replacement = tmp_path / "replacement.sqlite"
    with Store(replacement) as other:
        other.set_setting("fixture_marker", "replacement")
    replacement_bytes = replacement.read_bytes()

    def unexpected_provider(*_args, **_kwargs):
        pytest.fail("Provider opened against a replaced archive")

    monkeypatch.setattr(notebook, "NotebookLMAdapter", unexpected_provider)
    with Store(path) as store:
        store.set_setting("tui_auto_sync", True)
        store.set_setting("notebook_id", "earlier-notebook")
        store.ingest(conversation())

        def due_then_replace():
            replacement.replace(path)
            return 0

        monkeypatch.setattr(store, "auto_sync_due", due_then_replace)
        assert await sync_archive(store, automatic=True) == {"automatic": "stopped"}
        assert not store.get_setting(auto_publish.STARTED_AT)
        assert not store.connection.execute("SELECT 1 FROM sync_jobs").fetchone()
    assert path.read_bytes() == replacement_bytes


def test_capture_cannot_start_publisher_for_replaced_archive(tmp_path, monkeypatch):
    import pytest

    path = tmp_path / "archive.sqlite"
    replacement = tmp_path / "replacement.sqlite"
    with Store(replacement) as other:
        other.set_setting("fixture_marker", "replacement")

    def unexpected_spawn(*_args, **_kwargs):
        pytest.fail("Stale capture requested a publisher for the new archive")

    monkeypatch.setattr(auto_publish.subprocess, "Popen", unexpected_spawn)
    with Store(path) as store:
        store.set_setting("tui_auto_sync", True)
        store.set_setting("notebook_id", "earlier-notebook")
        store.ingest(conversation())
        replacement.replace(path)
        monkeypatch.setattr(store, "auto_sync_due", lambda: 0)
        auto_publish.kick_sync(store)


def test_detached_worker_declines_replacement_after_spawn(tmp_path, monkeypatch):
    import pytest

    from ai_memory import store as store_module

    path = tmp_path / "archive.sqlite"
    replacement = tmp_path / "replacement.sqlite"
    with Store(path) as original:
        identity = original.telemetry_file_identity
    with Store(replacement) as other:
        other.set_setting("fixture_marker", "replacement")
    assert identity is not None
    replacement.replace(path)
    before = path.read_bytes()

    def unexpected_open(*_args, **_kwargs):
        pytest.fail("An old launch must not open the replacement as a writable Store")

    monkeypatch.setattr(store_module, "Store", unexpected_open)
    auto_publish.main(str(path), "0", *map(str, identity))
    assert path.read_bytes() == before
