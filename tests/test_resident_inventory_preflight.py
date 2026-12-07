import pytest

from ai_memory import notebook
from ai_memory import rust_sync_inventory_inprocess as owner


def scalar_oracle(count, *words):
    slots = [word >> (6 * i) & 63 for word in words for i in range(10)]
    assert all(word >> 60 == 0 for word in words)
    assert all(value == 0 for value in slots[count:])
    assert all(0 <= value <= count for value in slots[:count])
    return int(0 not in slots[:count] and len(set(slots[:count])) == count)


@pytest.fixture
def resident(monkeypatch):
    calls = []

    def call(count, *words):
        calls.append((count, words))
        return scalar_oracle(count, *words)

    monkeypatch.setattr(owner, "inventory_planner_loaded", lambda: True)
    monkeypatch.setattr(owner, "_call_slot", lambda index: call if index == 15 else None)
    monkeypatch.setattr(notebook, "_inventory_binary", lambda: None)
    return calls


def test_fresh_generation_validation_and_no_provider_helper(resident, monkeypatch):
    def forbidden(_):
        pytest.fail("bounded resident route launched the old validator")

    monkeypatch.setattr(notebook, "_native_inventory_decision", forbidden)
    rows = [{"id": "a", "ready": True}, {"id": "b", "ready": False}]
    assert notebook.validate_source_inventory(rows, resident_preflight=True) is rows
    rows[1]["id"] = "a"
    with pytest.raises(notebook.NotebookLMError, match="invalid or repeated"):
        notebook.validate_source_inventory(rows, resident_preflight=True)
    rows[1]["id"] = "c"
    rows[0]["ready"] = False
    assert notebook.validate_source_inventory(rows, resident_preflight=True) is rows
    assert len(resident) == 3
    assert resident[0] != resident[1]


@pytest.mark.parametrize("rows", [[], [{"id": "\ud800"}], [{"id": str(i)} for i in range(50)]])
def test_supported_exact_rows(resident, rows):
    assert notebook.validate_source_inventory(rows, resident_preflight=True) is rows
    assert len(resident) == 1


@pytest.mark.parametrize("rows", [[{"id": ""}], [{"id": None}], [{"title": "x"}]])
def test_invalid_rows_are_not_absence(resident, rows):
    with pytest.raises(notebook.NotebookLMError, match="invalid or repeated"):
        notebook.validate_source_inventory(rows, resident_preflight=True)
    assert len(resident) == 1


@pytest.mark.parametrize("rows", [
    [{"id": "a", "drive_document_id": "synthetic"}],
    [{"id": str(i)} for i in range(51)],
    [{"id": "x" * 1025}],
    [{"id": 3}],
    None,
])
def test_unsupported_goes_to_exact_old_validator(resident, monkeypatch, rows):
    calls = []
    monkeypatch.setattr(notebook, "_native_inventory_decision", lambda value: calls.append(value))
    if rows is None or (rows and rows[0].get("id") == 3):
        with pytest.raises(notebook.NotebookLMError):
            notebook.validate_source_inventory(rows, resident_preflight=True)
    else:
        assert notebook.validate_source_inventory(rows, resident_preflight=True) is rows
    assert calls == [rows]
    assert resident == []


def test_malformed_resident_receipt_does_not_override_old_validation(resident, monkeypatch):
    monkeypatch.setattr(owner, "_call_slot", lambda _: lambda *args: 1)
    monkeypatch.setattr(notebook, "_native_inventory_decision", lambda _: None)
    with pytest.raises(notebook.NotebookLMError, match="invalid or repeated"):
        notebook.validate_source_inventory([{"id": "x"}, {"id": "x"}], resident_preflight=True)


def test_untrusted_existing_helper_still_refuses(resident, monkeypatch):
    def untrusted():
        raise notebook.NotebookLMError(notebook._INVENTORY_UNAVAILABLE)

    monkeypatch.setattr(notebook, "_inventory_binary", untrusted)
    with pytest.raises(notebook.NotebookLMError, match="validation is unavailable"):
        notebook.validate_source_inventory([{"id": "x"}], resident_preflight=True)



def test_reconciliation_uses_fresh_preflight_and_excludes_historical_docs(resident, monkeypatch):
    import asyncio
    import sqlite3
    from contextlib import nullcontext
    from types import SimpleNamespace

    from ai_memory import sync

    db = sqlite3.connect(":memory:")
    try:
        db.executescript("""
            CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT);
            CREATE TABLE source_map (source_id TEXT);
            INSERT INTO source_map VALUES ('a');
            CREATE TABLE checkpoints (key TEXT);
            CREATE TABLE sync_jobs (failure_phase TEXT);
        """)
        rows = [{"id": "a", "ready": True}, {"id": "b", "ready": False}]
        reads = []
        observations = []
        legacy = []

        async def list_sources():
            reads.append(1)
            return rows

        def observe(store, sources, *, use_inprocess, resident_preflight,
                    use_grouped_resident, reconcile_batch, expected_binding):
            assert not use_grouped_resident
            assert reconcile_batch == resident_preflight
            notebook.validate_source_inventory(sources, resident_preflight=resident_preflight)
            observations.append(tuple((r["id"], r["ready"]) for r in sources))
            return set()

        engine = SimpleNamespace(
            store=SimpleNamespace(connection=db, get_setting=lambda _: None),
            docs_client=None,
            adapter=SimpleNamespace(list_sources=list_sources),
            _queue_unready_sources=lambda *args, **kwargs: None,
        )
        for name in ("_list_sources", "_ordinary_inventory_preflight", "_reconcile_mapped_sources",
                     "_observe_mapped_sources"):
            setattr(engine, name, getattr(sync.SyncEngine, name).__get__(engine))
        monkeypatch.setattr(sync, "inventory_planner_loaded", lambda: True)
        monkeypatch.setattr(sync, "provider_timing", lambda _: nullcontext())
        monkeypatch.setattr(sync, "observe_inventory", observe)
        monkeypatch.setattr(notebook, "_native_inventory_decision", lambda value: legacy.append(value))
        assert asyncio.run(engine._reconcile_mapped_sources()) == []
        rows[1]["id"] = "a"
        with pytest.raises(notebook.NotebookLMError):
            asyncio.run(engine._reconcile_mapped_sources())
        assert len(observations) == 1
        rows[1].update(id="c", ready=True)
        assert asyncio.run(engine._reconcile_mapped_sources()) == []
        assert observations[-1] == (("a", True), ("c", True))
        assert len(reads) == 3 and len(resident) == 5 and legacy == []
        db.execute("CREATE TABLE google_docs_parts (source_id TEXT)")
        assert asyncio.run(engine._reconcile_mapped_sources()) == []
        assert len(reads) == 4 and len(resident) == 5 and len(legacy) == 2
    finally:
        db.close()
