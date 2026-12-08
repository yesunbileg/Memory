"""Policy-4 framing parity through the ordinary caller and a real Rust ELF."""
import json
import os
import subprocess
from pathlib import Path

import pytest
from test_store import conversation

from ai_memory import rust_raw_outbound
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store


@pytest.fixture
def binary():
    path = os.environ.get("TEST_MEMORY_RUST_CLI")
    if path is None:
        pytest.skip("set TEST_MEMORY_RUST_CLI to the locally built Memory CLI")
    path = Path(path).resolve()
    assert path.is_file() and os.access(path, os.X_OK)
    return path


@pytest.mark.parametrize("schema", [1, 2])
@pytest.mark.parametrize("refresh", [False, True])
def test_policy4_real_native_markdown_matches_portable(binary, monkeypatch, tmp_path, schema, refresh):
    with Store(tmp_path / "archive.db") as store:
        base = conversation()["messages"][0]
        raw = 'synthetic only: api_key: FAKE\r\n```yaml\npassword: fixture\n```\nМонгол 🚀\n'
        cid = store.ingest(
            conversation(
                title='Мэдээлэл\t"\n🚀\x03',
                models=["alpha", "бета"],
                messages=[
                    dict(base, native_id="first", sequence=1, text=raw, timestamp="1999-07-01T00:00:00Z"),
                    dict(base, native_id="second", sequence=2, text="End", timestamp=None),
                ],
            )
        )
        other = store.ingest(conversation(external_id="other"))
        builder = SegmentBuilder(store)
        monkeypatch.setattr(rust_raw_outbound, "bundled_helper", lambda _: None)
        (segment,) = builder.build()
        with store.connection:
            store.connection.execute("UPDATE segment_messages SET position=-position-1")
            for key, nid, position in ((cid,"second",0),(other,"m1",1),(cid,"first",2)):
                store.connection.execute(
                    """UPDATE segment_messages SET position=? WHERE message_id=(
                           SELECT id FROM messages WHERE conversation_id=? AND native_id=?)""",
                    (position,key,nid),
                )
        args = dict(refresh_metadata=refresh, schema=schema)
        expected = builder.render_outbound(segment["id"], **args)
        monkeypatch.setattr(rust_raw_outbound, "bundled_helper", lambda _: binary)
        original = rust_raw_outbound.native_render_raw
        produced = []

        def capture(*args):
            reply = original(*args)
            produced.append(reply)
            return reply

        monkeypatch.setattr(rust_raw_outbound, "native_render_raw", capture)
        assert builder.render_outbound(segment["id"], **args) == expected
        assert produced == [expected]  # cannot pass by falling back
        assert raw in produced[0]
        assert "masking_policy: 4" in produced[0]
        assert builder.render_outbound_native(segment["id"]) is None


def test_separate_policy_wires_never_relabel_legacy_payload(binary):
    packet = dict(version=1, schema=2, segment_id="SEG-001", receipt="a" * 64,
                  messages=[], metadata=[])

    def call(route):
        return subprocess.run(
            [binary, route], input=json.dumps(packet).encode(), capture_output=True, check=False
        )

    assert b"masking_policy: 3" in call("--render-masked-outbound").stdout
    assert call("--render-raw-outbound").returncode != 0
    packet["version"] = 4
    assert b"masking_policy: 4" in call("--render-raw-outbound").stdout
    assert call("--render-masked-outbound").returncode != 0
    packet["proof_policy"] = "not a policy 4 field"
    assert call("--render-raw-outbound").returncode != 0


@pytest.mark.asyncio
@pytest.mark.parametrize("failure", ["rust_timeout", "rust_output_too_large", b"wrong"])
async def test_failed_raw_render_blocks_sync_without_portable_retry(tmp_path, monkeypatch, failure):
    from ai_memory.sync import SyncEngine

    class NoProvider:
        def __getattr__(self, name):
            pytest.fail(f"provider callback after failed local render: {name}")

    calls = []

    def fail(argv, **kwargs):
        assert argv[1:] == ["--render-raw-outbound"]
        assert kwargs["response_limit"] == rust_raw_outbound._MAX_BYTES
        calls.append(argv[1])
        if isinstance(failure, str):
            raise rust_raw_outbound._BridgeError(failure)
        return failure

    monkeypatch.setattr(rust_raw_outbound, "bundled_helper", lambda _: "/installed/native")
    monkeypatch.setattr(rust_raw_outbound, "_run_local_rust", fail)
    with Store(tmp_path / "archive.sqlite") as store:
        store.ingest(conversation())
        out = tmp_path / "snapshots"
        result = await SyncEngine(store, SegmentBuilder(store), NoProvider(), out).run_once()
        assert result["blocked"] == [{"reason": "SnapshotError"}]
        assert result["completed"] == 0
        assert calls == ["--render-raw-outbound"]
        assert not list(out.glob("*.md"))
        assert store.connection.execute("SELECT COUNT(*) FROM sync_jobs").fetchone()[0] == 0
        assert store.connection.execute("SELECT COUNT(*) FROM outbound_revisions").fetchone()[0] == 0
