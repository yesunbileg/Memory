"""Complete synthetic inventory, using the ordinary existing-source proof path."""

import json
from types import SimpleNamespace

import pytest

from ai_memory import rust_sync_reconcile as reconcile
from ai_memory.sync import SyncEngine, UploadUncertain

TITLE = "synthetic-target.md"
BODY = "synthetic body"
HOLD = 2**64 - 2
INVALID = 2**64 - 1


def inventory():
    rows = [{"id": f"fixture-{i}", "title": "foreign.md"} for i in range(50)]
    for i in (0, 1, 2, 49):
        rows[i]["title"] = TITLE
    return rows


def standin(phase, count, prior, excluded, title, inspected, exact, claimed, unreadable):
    """Independent local test double, not a compiled native execution."""
    candidates = [
        i for i in range(count)
        if title & (1 << i) and not (prior | excluded) & (1 << i)
    ]
    if phase == 0:
        return sum(1 << i for i in candidates)
    assert phase == 1
    assert inspected == sum(1 << i for i in candidates)
    winners = [i for i in candidates if exact & (1 << i)]
    return winners[0] if len(winners) == 1 and not (claimed or unreadable) else HOLD


def engine(monkeypatch, reader, claimed=False):
    monkeypatch.setattr("ai_memory.sync.source_names.submitted_markdown_name", lambda *_: TITLE)
    monkeypatch.setattr("ai_memory.sync.inventory_planner_loaded", lambda: True)
    return SimpleNamespace(
        store=SimpleNamespace(get_setting=lambda _: None),
        docs_client=None,
        adapter=SimpleNamespace(get_source_text=reader),
        _source_id_reserved=lambda sid: claimed and sid == "fixture-49",
    )


@pytest.mark.parametrize(
    "first,second,claimed,expected",
    [
        (BODY, "different", False, "fixture-2"),
        ("different", BODY, False, "fixture-49"),
        (BODY, BODY, False, None),
        (BODY, BODY, True, None),
        (BODY, None, False, None),
        ("different", "different", False, None),
    ],
)
@pytest.mark.parametrize("native", [True, False])
async def test_complete_inventory_no_extra_child(
    monkeypatch, tmp_path, first, second, claimed, expected, native
):
    reads, phases, children = [], [], []
    binary = tmp_path / "clock"
    binary.touch()
    monkeypatch.setattr(reconcile.rust_live_sync_clock, "_binary", lambda: binary)
    # An absent new symbol still uses the original selection route.
    monkeypatch.setattr(reconcile, "select_retained_inventory", lambda _: NotImplemented)

    def call(*args):
        phases.append(args)
        return standin(*args)

    monkeypatch.setattr(
        reconcile, "resident_reconciliation_planner", lambda: call if native else None
    )

    def child(argv, *, request, **kwargs):
        children.append(argv[-1])
        assert argv[-1] == "--reconcile-receipt"
        evidence = json.loads(request)["evidence"]
        assert len(evidence) == 2
        winners = [i for i, item in enumerate(evidence) if item == 1]
        selected = winners[0] if len(winners) == 1 and not {2, 3}.intersection(evidence) else None
        return json.dumps({"version": 1, "candidate": selected}).encode()

    monkeypatch.setattr(reconcile, "_run_local_rust", child)

    async def read(sid):
        reads.append(sid)
        return {"fixture-2": first, "fixture-49": second}[sid]

    target = engine(monkeypatch, read, claimed)
    args = (
        target, {"prior_source_ids": '["fixture-0","absent"]'}, inventory(), BODY, {"fixture-1"}
    )
    if expected is None:
        with pytest.raises(UploadUncertain):
            await SyncEngine._prove_uncertain_registration(*args)
    else:
        assert await SyncEngine._prove_uncertain_registration(*args) == expected
    assert reads == ["fixture-2", "fixture-49"]
    if native:
        title = 7 | (1 << 49)
        mask = 4 | (1 << 49)
        assert phases[0] == (0, 50, 1, 2, title, 0, 0, 0, 0)
        assert phases[1][:6] == (1, 50, 1, 2, title, mask)
        assert len(phases) == 2 and not children
    else:
        assert not phases and children == ["--reconcile-receipt"]


@pytest.mark.parametrize("bad_mask", [0, 4, 1 << 49, 5 | (1 << 49), 1 << 50, INVALID, True])
async def test_bad_candidate_receipt_holds_before_content(monkeypatch, bad_mask):
    def call(*args):
        assert args[0] == 0
        return bad_mask

    monkeypatch.setattr(reconcile, "resident_reconciliation_planner", lambda: call)

    async def read(_):
        pytest.fail("incomplete plan cannot inspect any source")

    target = engine(monkeypatch, read)
    with pytest.raises(UploadUncertain):
        await SyncEngine._prove_uncertain_registration(
            target, {"prior_source_ids": '["fixture-0"]'}, inventory(), BODY, {"fixture-1"}
        )


@pytest.mark.parametrize(
    "case",
    ["nonlist", "duplicate", "prior-duplicate", "prior-nonlist", "row", "missing-id",
     "missing-title", "too-many"],
)
async def test_invalid_container_or_identity_holds_before_content(monkeypatch, case):
    monkeypatch.setattr(
        reconcile, "resident_reconciliation_planner",
        lambda: pytest.fail("invalid inventory must not use native planner"),
    )

    async def read(_):
        pytest.fail("invalid inventory must not inspect content")

    rows = inventory()
    prior = '["fixture-0"]'
    if case == "nonlist":
        rows = tuple(rows)
    elif case == "duplicate":
        rows[-1] = rows[2]
    elif case == "prior-duplicate":
        prior = '["fixture-0","fixture-0"]'
    elif case == "prior-nonlist":
        prior = '{}'
    elif case == "row":
        rows[-1] = None
    elif case == "missing-id":
        rows[-1] = {"title": TITLE}
    elif case == "missing-title":
        rows[-1] = {"id": "unique"}
    elif case == "too-many":
        rows.append({"id": "extra", "title": TITLE})
    with pytest.raises(UploadUncertain):
        await SyncEngine._prove_uncertain_registration(
            engine(monkeypatch, read), {"prior_source_ids": prior}, rows, BODY, {"fixture-1"}
        )


@pytest.mark.parametrize("case", ["empty", "excluded", "forged", "replaced", "docs-changed"])
async def test_empty_forged_and_rebound_sessions_hold(monkeypatch, case):
    calls = []
    reads = []

    def call(*args):
        calls.append(args)
        return 2 if case == "forged" and args[0] == 1 else standin(*args)

    monkeypatch.setattr(reconcile, "resident_reconciliation_planner", lambda: call)
    monkeypatch.setattr(reconcile, "_run_local_rust", lambda *a, **k: pytest.fail("no fallback child"))

    async def read(sid):
        reads.append(sid)
        if case == "replaced":
            monkeypatch.setattr(reconcile, "resident_reconciliation_planner", lambda: None)
        if case == "docs-changed":
            target.store.get_setting = lambda _: True
        return BODY

    rows = [] if case == "empty" else inventory()
    excluded = {"fixture-1", "fixture-2", "fixture-49"} if case == "excluded" else {"fixture-1"}
    target = engine(monkeypatch, read)
    with pytest.raises(UploadUncertain):
        await SyncEngine._prove_uncertain_registration(
            target, {"prior_source_ids": '["fixture-0"]'}, rows, BODY, excluded
        )
    assert len(calls) == (1 if case in {"replaced", "docs-changed"} else 2)
    assert reads == ([] if case in {"empty", "excluded"} else ["fixture-2", "fixture-49"])


async def test_portable_no_bundle_keeps_legacy_witness(monkeypatch, tmp_path):
    reads = []
    monkeypatch.setattr(reconcile, "resident_reconciliation_planner", lambda: None)
    monkeypatch.setattr(reconcile, "select_retained_inventory", lambda _: NotImplemented)
    monkeypatch.setattr(reconcile.rust_live_sync_clock, "_binary", lambda: tmp_path / "absent")
    monkeypatch.delenv(reconcile.RETRY_BIN_ENV, raising=False)
    monkeypatch.setattr(reconcile, "_run_local_rust", lambda *a, **k: pytest.fail("no binary"))

    async def read(sid):
        reads.append(sid)
        return BODY

    rows = [{"id": "previous"}, {"id": "excluded"}, {"id": "new", "title": TITLE}]
    assert await SyncEngine._prove_uncertain_registration(
        engine(monkeypatch, read), {"prior_source_ids": '["previous"]'}, rows, BODY, {"excluded"}
    ) == "new"
    assert reads == ["new"]
