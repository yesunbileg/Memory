"""Default Rust compact preparation, small Markdown parity and immutable revisions."""

import hashlib
import json
import os
import subprocess
from pathlib import Path
from types import SimpleNamespace

import pytest
from test_store import conversation

from ai_memory import privacy, revisions, rust_outbound_render, segments
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store, digest


SECRET = "sk-" + "SyntheticLongTokenX" * 3
PLAIN = (
    "Ердийн мэдээ: Өнөөдөр өдөр сайхан байлаа.\r\n"
    "Маргааш өглөө уулзаж, хамтдаа ажлаа тайван үргэлжлүүлье."
)


def seed(store):
    base = conversation()["messages"][0]
    first = store.ingest(
        conversation(
            external_id="synthetic-first",
            title="api_key=" + SECRET,
            account="synthetic-local-account",
            messages=[
                dict(base, native_id="m1", sequence=1, text=PLAIN),
                dict(base, native_id="m2", sequence=2, text="later api_key=" + SECRET),
            ],
        )
    )
    other = store.ingest(
        conversation(
            external_id="synthetic-other",
            messages=[dict(base, text="interleaved Unicode Монгол 🌿")],
        )
    )
    builder = SegmentBuilder(store)
    sid = builder.build()[0]["id"]
    # Late-discovered earlier message: retain the other conversation's slot.
    with store.connection:
        store.connection.execute("UPDATE segment_messages SET position=-position-1")
        for cid, native_id, pos in [(first, "m2", 0), (other, "m1", 1), (first, "m1", 2)]:
            store.connection.execute(
                """UPDATE segment_messages SET position=? WHERE segment_id=? AND message_id=(
                SELECT id FROM messages WHERE conversation_id=? AND native_id=?)""",
                (pos, sid, cid, native_id),
            )
        # Restore the exact current content hash after modifying synthetic positions.
        builder._refresh(sid)
    return builder, sid


@pytest.mark.parametrize("schema", [1, 2])
def test_small_outbound_real_native_default_parity(tmp_path, monkeypatch, schema):
    from ai_memory import rust_raw_outbound
    from ai_memory.outbound_policy import OUTBOUND_POLICY

    supplied = os.environ.get("AI_MEMORY_RUST_NATIVE_TEST_BIN")
    if not supplied:
        pytest.skip("requires compiled native CLI")
    binary = Path(supplied).resolve()
    monkeypatch.setattr(rust_raw_outbound, "bundled_helper", lambda _: None)
    with Store(tmp_path / "small.sqlite") as store:
        builder, sid = seed(store)

        def forbidden(*args, **kwargs):
            pytest.fail("raw publication must not invoke the masking path")

        monkeypatch.setattr(segments, "mask_for_upload", forbidden)
        monkeypatch.setattr(rust_outbound_render, "bundled_helper", forbidden)
        expected = builder.render_outbound(sid, schema=schema)
        assert SECRET in expected and f"\nmasking_policy: {OUTBOUND_POLICY}\n" in expected
        assert "synthetic-local-account" not in expected
        assert expected.index(PLAIN) < expected.index("interleaved Unicode") < expected.index("later")
        assert SECRET in builder.render(sid)
        row = store.connection.execute(
            "SELECT revision,content_hash FROM segments WHERE id=?", (sid,)
        ).fetchone()
        revision = row["revision"]
        assert row["content_hash"] == digest(builder.render(sid))
        with store.connection:
            expected_sha = revisions.save_outbound(store, sid, revision, expected)
        packets = []
        original = rust_raw_outbound._run_local_rust

        def invoke(args, **kwargs):
            assert args == [str(binary), "--render-raw-outbound"]
            request = kwargs["request"]
            packet = json.loads(request)
            assert packet["version"] == OUTBOUND_POLICY == 4
            assert packet["schema"] == schema and len(packet["messages"]) == 3
            assert SECRET.encode() in request
            assert b"synthetic-local-account" not in request
            assert any(m["body"] == PLAIN for m in packet["messages"])
            assert any(m["body"] == "later api_key=" + SECRET for m in packet["messages"])
            assert "proof_policy" not in packet
            assert all("body_admission" not in m for m in packet["messages"])
            result = original(args, **kwargs)
            assert result == expected.encode()
            packets.append(request)
            return result

        monkeypatch.setattr(rust_raw_outbound, "bundled_helper", lambda _: binary)
        monkeypatch.setattr(rust_raw_outbound, "_run_local_rust", invoke)
        for _ in range(2):
            actual = builder.render_outbound(sid, schema=schema)
            assert actual.encode() == expected.encode()
            assert privacy.snapshot_sha256(actual) == privacy.snapshot_sha256(expected)
            with store.connection:
                assert revisions.save_outbound(store, sid, revision, actual) == expected_sha
        assert len(packets) == 2 and packets[0] == packets[1]
        retained = store.connection.execute(
            "SELECT masking_policy,sha256,snapshot FROM outbound_revisions"
        ).fetchall()
        assert [tuple(r) for r in retained] == [(4, expected_sha, expected.encode())]
        assert SECRET in builder.render(sid)

        def refuse(*args, **kwargs):
            raise OSError("synthetic renderer refusal")

        monkeypatch.setattr(rust_raw_outbound, "_run_local_rust", refuse)
        with pytest.raises(rust_raw_outbound.RawOutboundRenderError):
            builder.render_outbound(sid, schema=schema)
        assert [tuple(r) for r in store.connection.execute(
            "SELECT masking_policy,sha256,snapshot FROM outbound_revisions"
        )] == [(4, expected_sha, expected.encode())]


@pytest.mark.parametrize("schema", [1, 2])
def test_policy_change_never_replaces_retained_snapshot(tmp_path, monkeypatch, schema):
    from ai_memory import rust_raw_outbound
    from ai_memory.outbound_policy import OUTBOUND_POLICY

    path = tmp_path / "immutable.sqlite"
    monkeypatch.setattr(rust_raw_outbound, "bundled_helper", lambda _: None)
    assert OUTBOUND_POLICY == 4
    with Store(path) as store:
        builder, sid = seed(store)
        revision = store.connection.execute(
            "SELECT revision FROM segments WHERE id=?", (sid,)
        ).fetchone()[0]
        raw = builder.render_outbound(sid, schema=schema)
        assert SECRET in raw
        assert f"\nmasking_policy: {OUTBOUND_POLICY}\n" in raw
        current_receipt = revisions.receipt_marker(store, sid, revision, policy=OUTBOUND_POLICY)
        historical_receipt = revisions.receipt_marker(store, sid, revision, policy=3)
        assert current_receipt != historical_receipt
        # Seed a synthetic pre-upgrade snapshot, not a new policy-3 approval.
        original = (
            raw.replace(f"\nmasking_policy: {OUTBOUND_POLICY}\n", "\nmasking_policy: 3\n", 1)
            .replace(f"archive_receipt: {current_receipt}", f"archive_receipt: {historical_receipt}", 1)
            .replace(SECRET, "*" * len(SECRET))
        ).encode()
        assert SECRET.encode() not in original
        assert b"\nmasking_policy: 3\n" in original
        assert segments.outbound_schema(original) == schema
        sha = hashlib.sha256(original).hexdigest()
        assert sha == privacy.snapshot_sha256(original)
        old_row = (3, sha, original)
        with store.connection:
            store.connection.execute(
                "INSERT INTO outbound_revisions VALUES(?,?,?,?,?)", (sid, revision, *old_row)
            )

        def forbidden(*args, **kwargs):
            pytest.fail("policy-3 Rust renderer invoked under current outbound policy")

        monkeypatch.setattr(rust_outbound_render, "bundled_helper", lambda _: Path("/synthetic/helper"))
        monkeypatch.setattr(
            rust_outbound_render,
            "subprocess",
            SimpleNamespace(run=forbidden, TimeoutExpired=subprocess.TimeoutExpired),
        )
        changed = builder.render_outbound(sid)
        assert changed == raw and changed.encode() != original
        assert f"\nmasking_policy: {OUTBOUND_POLICY}\n" in changed
        assert segments.outbound_schema(changed) == schema
        assert SECRET in changed and SECRET in builder.render(sid)
        # Neither historical bytes under the new policy nor new bytes replace history.
        for candidate in (original, changed):
            with pytest.raises(revisions.OutboundSnapshotConflict), store.connection:
                revisions.save_outbound(store, sid, revision, candidate)
        with store.connection:
            assert revisions.save_outbound(store, sid, revision, original, policy=3) == sha
        with pytest.raises(revisions.OutboundSnapshotConflict), store.connection:
            revisions.save_outbound(store, sid, revision, changed, policy=3)
        assert tuple(store.connection.execute(
            "SELECT masking_policy,sha256,snapshot FROM outbound_revisions WHERE segment_id=? AND revision=?",
            (sid, revision),
        ).fetchone()) == old_row
    with Store(path, existing=True) as reopened:
        retained = tuple(reopened.connection.execute(
            "SELECT masking_policy,sha256,snapshot FROM outbound_revisions WHERE segment_id=? AND revision=?",
            (sid, revision),
        ).fetchone())
        assert retained == old_row
        assert segments.outbound_schema(retained[2]) == schema
        assert hashlib.sha256(retained[2]).hexdigest() == retained[1]
        assert reopened.connection.execute("SELECT count(*) FROM outbound_revisions").fetchone()[0] == 1


@pytest.mark.parametrize("fault", ["policy", "label", "clock", "extra", "empty"])
def test_compact_preparation_refuses_unsupported_input(fault):
    supplied = os.environ.get("AI_MEMORY_RUST_NATIVE_TEST_BIN")
    if not supplied:
        pytest.skip("requires compiled native CLI")
    packet = {
        "version": 6,
        "operation": "prepare_compact_outbound_headings",
        "masking_policy": 3,
        "facts": [[True, "codex", "other", [2, 29, 0, 5]]],
    }
    if fault == "policy":
        packet["masking_policy"] = 4
    elif fault == "label":
        packet["facts"][0][1] = SECRET
    elif fault == "clock":
        packet["facts"][0][3] = [2, 30, 0, 5]
    elif fault == "extra":
        packet["extra"] = SECRET
    else:
        packet["facts"] = []
    result = subprocess.run(
        [supplied, "--render-masked-outbound"],
        input=json.dumps(packet).encode(), capture_output=True, timeout=3, check=False,
    )
    assert result.returncode != 0 and not result.stdout and not result.stderr


@pytest.mark.parametrize("role,platform,kind,stamp", [
    ("user", "chatgpt", "text", "2026-01-01T20:05:00Z"),
    ("assistant", "codex", "progress", "2024-02-29T00:05:00+08:00"),
    ("assistant", "opencode", "thinking_summary", "2026-01-01T01:00:00-08:00"),
    ("tool", "unrecognized", "other", "naive"),
    ("assistant", "claude", "text", None),
    ("assistant", "gemini", "text", "2026-01-01T00:00:00"),
])
def test_native_compact_heading_exact_owner_parity(role, platform, kind, stamp):
    supplied = os.environ.get("AI_MEMORY_RUST_NATIVE_TEST_BIN")
    if not supplied:
        pytest.skip("requires compiled native CLI")
    row = {"role": role, "kind": kind, "timestamp": stamp}
    facts = [segments._compact_heading_facts(row, platform)]
    actual = rust_outbound_render._prepare_compact_headings(Path(supplied), facts)
    assert actual == [segments.compact_message_heading(row, platform)]
