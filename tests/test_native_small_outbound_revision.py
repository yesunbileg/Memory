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
    supplied = os.environ.get("AI_MEMORY_RUST_NATIVE_TEST_BIN")
    if not supplied:
        pytest.skip("requires compiled native CLI")
    binary = Path(supplied).resolve()
    monkeypatch.setattr(rust_outbound_render, "bundled_helper", lambda _: None)
    with Store(tmp_path / "small.sqlite") as store:
        builder, sid = seed(store)
        expected = builder.render_outbound(sid, schema=schema)
        assert SECRET not in expected
        assert "synthetic-local-account" not in expected
        assert expected.index(PLAIN) < expected.index("interleaved Unicode") < expected.index("later")
        assert SECRET in builder.render(sid)  # Local original is unchanged.
        row = store.connection.execute(
            "SELECT revision,content_hash FROM segments WHERE id=?", (sid,)
        ).fetchone()
        revision = row["revision"]
        assert row["content_hash"] == digest(builder.render(sid))
        with store.connection:
            expected_sha = revisions.save_outbound(store, sid, revision, expected)
        packets, preparations, mask_calls = [], [], []
        run = subprocess.run
        old_mask = segments.mask_for_upload

        def mask(text):
            mask_calls.append(text)
            return old_mask(text)

        def invoke(args, **kwargs):
            assert args == [binary, "--render-masked-outbound"]
            assert SECRET.encode() not in kwargs["input"]
            packet = json.loads(kwargs["input"])
            if packet["version"] == 6:
                assert packet.keys() == {"version", "operation", "masking_policy", "facts"}
                assert packet["operation"] == "prepare_compact_outbound_headings"
                assert packet["masking_policy"] == 3 and len(packet["facts"]) == 3
                result = run(args, **kwargs)
                assert result.returncode == 0 and not result.stderr
                reply = json.loads(result.stdout)
                assert reply[1] == hashlib.sha256(kwargs["input"]).hexdigest()
                preparations.append((packet, reply[2]))
                return result
            assert packet["version"] == 1 and len(packet["messages"]) == 3
            assert "proof_policy" not in packet
            assert all("body_admission" not in m for m in packet["messages"])
            assert b"synthetic-local-account" not in kwargs["input"]
            result = run(args, **kwargs)
            assert result.returncode == 0 and not result.stderr
            assert result.stdout == expected.encode()
            packets.append(packet)
            return result

        monkeypatch.setattr(rust_outbound_render, "bundled_helper", lambda _: binary)
        monkeypatch.setattr(
            rust_outbound_render,
            "subprocess",
            SimpleNamespace(run=invoke, TimeoutExpired=subprocess.TimeoutExpired),
        )
        monkeypatch.setattr(segments, "mask_for_upload", mask)
        original_heading = segments.compact_message_heading
        if schema == 2:
            def portable_heading_forbidden(*args, **kwargs):
                pytest.fail("native preparation must replace Python heading formatting")

            monkeypatch.setattr(segments, "compact_message_heading", portable_heading_forbidden)
        for _ in range(2):
            mask_calls.clear()
            actual = builder.render_outbound(sid, schema=schema)
            assert actual.encode() == expected.encode()
            assert privacy.snapshot_sha256(actual) == privacy.snapshot_sha256(expected)
            assert PLAIN in mask_calls  # Small bodies still use the owner masking oracle.
            if schema == 2:
                assert all(heading in mask_calls for heading in preparations[-1][1])
            with store.connection:
                assert revisions.save_outbound(store, sid, revision, actual) == expected_sha
        assert len(packets) == 2 and packets[0] == packets[1]
        assert len(preparations) == (2 if schema == 2 else 0)
        if schema == 2:
            assert preparations[0] == preparations[1]
            monkeypatch.setattr(segments, "compact_message_heading", original_heading)
        assert store.connection.execute("SELECT count(*) FROM outbound_revisions").fetchone()[0] == 1
        assert SECRET in builder.render(sid)

        def refuse(args, **kwargs):
            return subprocess.CompletedProcess(args, 1, b"", b"")

        monkeypatch.setattr(
            rust_outbound_render,
            "subprocess",
            SimpleNamespace(run=refuse, TimeoutExpired=subprocess.TimeoutExpired),
        )
        assert builder.render_outbound(sid, schema=schema).encode() == expected.encode()


@pytest.mark.parametrize("schema", [1, 2])
def test_policy_change_never_replaces_retained_snapshot(tmp_path, monkeypatch, schema):
    path = tmp_path / "immutable.sqlite"
    monkeypatch.setattr(rust_outbound_render, "bundled_helper", lambda _: None)
    with Store(path) as store:
        builder, sid = seed(store)
        revision = store.connection.execute(
            "SELECT revision FROM segments WHERE id=?", (sid,)
        ).fetchone()[0]
        original = builder.render_outbound(sid, schema=schema)
        with store.connection:
            sha = revisions.save_outbound(store, sid, revision, original)
        assert sha == privacy.snapshot_sha256(original)
        old_row = (3, sha, original.encode())

        def forbidden(*args, **kwargs):
            pytest.fail("policy-3 Rust renderer invoked under changed policy")

        monkeypatch.setattr(rust_outbound_render, "bundled_helper", lambda _: Path("/synthetic/helper"))
        monkeypatch.setattr(
            rust_outbound_render,
            "subprocess",
            SimpleNamespace(run=forbidden, TimeoutExpired=subprocess.TimeoutExpired),
        )
        # Direct bridge guard even if a caller retains the old imported constant.
        monkeypatch.setattr(privacy, "MASKING_POLICY", 4)
        assert builder.render_outbound(sid) == original
        monkeypatch.setattr(segments, "MASKING_POLICY", 4)
        monkeypatch.setattr(revisions, "MASKING_POLICY", 4)
        changed = builder.render_outbound(sid)
        assert changed != original and "\nmasking_policy: 4\n" in changed
        assert segments.outbound_schema(changed) == schema
        for candidate in (original, changed):
            with pytest.raises(revisions.OutboundSnapshotConflict), store.connection:
                revisions.save_outbound(store, sid, revision, candidate)
        assert tuple(store.connection.execute(
            "SELECT masking_policy,sha256,snapshot FROM outbound_revisions WHERE segment_id=? AND revision=?",
            (sid, revision),
        ).fetchone()) == old_row
    with Store(path, existing=True) as reopened:
        assert tuple(reopened.connection.execute(
            "SELECT masking_policy,sha256,snapshot FROM outbound_revisions WHERE segment_id=? AND revision=?",
            (sid, revision),
        ).fetchone()) == old_row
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
