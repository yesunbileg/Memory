"""Exercise the normal uncertain-upload path, including archive reopen."""

import os
from pathlib import Path

import pytest
from test_store import conversation
from test_sync import Remote

from ai_memory import rust_live_sync_clock, rust_sync_reconcile
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine


@pytest.mark.parametrize(
    "observation,expected,packet",
    [
        ("exact", True, b'{"version":1,"evidence":[1]}'),
        ("unreadable", False, b'{"version":1,"evidence":[1,3]}'),
        ("duplicate", False, b'{"version":1,"evidence":[1,1]}'),
        ("claimed", False, b'{"version":1,"evidence":[2]}'),
        ("malformed", False, b'{"version":1,"evidence":[1]}'),
        ("invalid_index", False, b'{"version":1,"evidence":[1]}'),
        ("forged_positive", False, b'{"version":1,"evidence":[1,1]}'),
    ],
)
async def test_bundled_reconciliation_preserves_single_upload(
    tmp_path, monkeypatch, observation, expected, packet
):
    if observation in {"malformed", "invalid_index", "forged_positive"}:
        binary = tmp_path / "bundled-clock-fixture"
        reply = {
            "malformed": '{"version":1,"candidate":0,"candidate":0}',
            "invalid_index": '{"version":1,"candidate":-1}',
            "forged_positive": '{"version":1,"candidate":0}',
        }[observation]
        binary.write_text(
            "#!/bin/sh\n"
            '[ "$1" = --reconcile-receipt ] || exit 1\n'
            "cat >/dev/null\n"
            f"printf '%s\\n' '{reply}'\n"
        )
        binary.chmod(0o700)
    else:
        helper = os.environ.get("AI_MEMORY_RUST_LIVE_SYNC_TEST_BIN")
        if not helper:
            pytest.skip("requires the built sync clock")
        binary = Path(helper)

    # This suite qualifies the legacy subprocess (including deliberately
    # invalid child receipts), even when the newer sibling library is installed.
    monkeypatch.setattr("ai_memory.sync.inventory_planner_loaded", lambda: False)
    monkeypatch.setattr("ai_memory.sync.inventory_planner_available", lambda: False)
    # Only reconciliation gets the fixture; do not replace the other live clock
    # call sites. The env override must not replace the installed binary.
    monkeypatch.setattr(
        rust_sync_reconcile, "rust_live_sync_clock", type("Clock", (), {"_binary": lambda: binary})
    )
    installed = rust_live_sync_clock._binary()
    monkeypatch.setenv("AI_MEMORY_RUST_SYNC_RETRY_BIN", "/nonexistent-advisory")
    assert rust_live_sync_clock._binary() == installed
    assert rust_live_sync_clock._binary() != Path("/nonexistent-advisory")
    child = rust_sync_reconcile._run_local_rust
    calls = []

    def record(argv, **kwargs):
        assert argv == [str(binary), "--reconcile-receipt"]
        calls.append(kwargs["request"])
        return child(argv, **kwargs)

    monkeypatch.setattr(rust_sync_reconcile, "_run_local_rust", record)
    path = tmp_path / "db"
    output = tmp_path / "md"
    provider = Remote()
    provider.lose_response = True
    with Store(path) as store:
        store.ingest(conversation(title="Private fixture title never sent to planner"))
        first_result = await SyncEngine(store, SegmentBuilder(store), provider, output).run_once()
        assert first_result["completed"] == 0
        assert store.connection.execute("SELECT stage FROM sync_jobs").fetchone()[0] == "uncertain"

    source_id = next(iter(provider.sources))
    witness = provider.sources[source_id]
    if observation in {"duplicate", "unreadable", "forged_positive"}:
        provider.sources["additional"] = {
            **witness,
            "text": None if observation == "unreadable" else witness["text"],
        }

    repeats = 1 if expected else 2
    for _ in range(repeats):
        with Store(path, existing=True) as store:
            with store.connection:
                store.connection.execute("UPDATE sync_jobs SET next_attempt=0")
                if observation == "claimed":
                    store.connection.execute(
                        "INSERT OR IGNORE INTO registered_sources VALUES (?)", (source_id,)
                    )
            result = await SyncEngine(store, SegmentBuilder(store), provider, output).run_once()
            assert result["completed"] == int(expected)
            row = store.connection.execute("SELECT stage,new_source_id FROM sync_jobs").fetchone()
            assert tuple(row) == (("done", source_id) if expected else ("uncertain", None))
            assert bool(store.connection.execute("SELECT 1 FROM source_map").fetchone()) == expected
            if not expected:
                assert result["blocked"][0]["reason"] == "UploadUncertain"

    assert [name for name, _ in provider.operations] == (
        ["upload", "ready"] if expected else ["upload"]
    )
    assert calls == [packet] * repeats
