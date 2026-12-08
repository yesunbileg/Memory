"""Real SDK lifecycle and bounded-protocol tests for the reusable Rust child."""

import json
import os
import sys
from pathlib import Path

import pytest
from mcp.shared.memory import create_connected_server_and_client_session
from test_gateway import SimulatedNotebook, seed_archive
from test_rust_mcp_gateway import rust_bin

from ai_memory import gateway, rust_mcp_citations
from ai_memory.rust_catalog import _BridgeError
from ai_memory.rust_mcp_citation_worker import CitationWorker
from ai_memory.store import Store


async def test_default_sdk_worker_reuses_child_and_reaps_it_on_scope_change(tmp_path, monkeypatch):
    binary = Path(rust_bin())
    db = tmp_path / "state" / "bound.sqlite"
    cid, _, message_ids = seed_archive(db)
    processes = []
    active_pids = []
    provider = SimulatedNotebook(
        [
            {
                "source_id": "owned-source",
                "citation_number": 1,
                "cited_text": f"### {cid} · 0002 · Assistant · 2026-11-10T10:01:00Z",
            }
        ]
    )

    original_ask = provider.ask

    async def maybe_change_binding(question, source_ids=None):
        if question == "Change during synthetic query":
            with Store(db, existing=True) as owner:
                owner.set_setting("notebook_identity", {"account": "new-synthetic-account"})
        return await original_ask(question, source_ids)

    provider.ask = maybe_change_binding

    class Instrumented(CitationWorker):
        def request(self, binary, packet):
            result = super().request(binary, packet)
            processes.append(self._process)
            active_pids.append(self._process.pid)
            assert b"owned-source" not in packet
            assert b"Earlier question?" not in packet
            assert b"NotebookLM answer" not in packet
            return result

    monkeypatch.setattr(gateway, "CitationWorker", Instrumented)
    monkeypatch.setattr(gateway, "NotebookLMAdapter", lambda *args: provider)
    monkeypatch.setattr(rust_mcp_citations, "bundled_helper", lambda _: binary)

    async def request(client):
        reply = await client.call_tool("memory_ask", {"question": "Earlier question?"})
        result = reply.structuredContent
        assert result["sources"][0]["message_ids"] == [message_ids[1]]
        assert result == json.loads(reply.content[0].text)
        return result

    async with create_connected_server_and_client_session(gateway.create_server(db)) as client:
        expected = await request(client)
        assert expected == await request(client)
        assert expected == await request(client)
        assert len(set(active_pids)) == 1
        changed = await client.call_tool(
            "memory_ask", {"question": "Change during synthetic query"}
        )
        assert changed.structuredContent["error"]["code"] == "unverified_sources"
        assert processes[0].poll() is not None  # reaped before any subsequent query
        assert len(active_pids) == 3
        assert expected == await request(client)
        assert active_pids[-1] != active_pids[0]
        assert processes[-1].poll() is None
    assert all(child.poll() is not None for child in processes)
    assert provider.queries == (
        [("Earlier question?", ["owned-source"])] * 3
        + [("Change during synthetic query", ["owned-source"])]
        + [("Earlier question?", ["owned-source"])]
    )


def test_mismatched_serial_discards_worker_and_does_not_restart_bad_binary(tmp_path):
    binary = tmp_path / "broken-child"
    started = tmp_path / "starts"
    binary.write_text(
        f"#!{sys.executable}\n"
        "from pathlib import Path\n"
        "import sys\n"
        f"p=Path({str(started)!r});p.write_bytes(p.read_bytes()+b'x' if p.exists() else b'x')\n"
        "out=sys.stdout.buffer;inp=sys.stdin.buffer\n"
        "out.write(b'memory-rust-citation-worker-v1\\n');out.flush()\n"
        "inp.read(int.from_bytes(inp.read(4),'big'))\n"
        "out.write(bytes.fromhex('0000000c0000000000000002')+b'null');out.flush()\n"
        "inp.read()\n"
    )
    os.chmod(binary, 0o700)
    worker = CitationWorker()
    try:
        for _ in range(2):
            with pytest.raises(_BridgeError, match="rust_citation_worker_unavailable"):
                worker.request(binary, b"{}")
            assert worker._process is None
        assert started.read_bytes() == b"x"
    finally:
        worker.close()


async def test_real_stdio_cancellation_does_not_advance_or_relaunch_citation_worker(tmp_path):
    import asyncio

    from mcp import ClientSession, StdioServerParameters, types
    from mcp.client.stdio import stdio_client
    from mcp.shared.exceptions import McpError

    import ai_memory

    binary = rust_bin()
    db = tmp_path / "state" / "stdio.sqlite"
    cid, _, original_ids = seed_archive(db)
    ready = tmp_path / "fake-provider-ready"
    stopped = tmp_path / "fake-provider-cancelled"
    worker_log = tmp_path / "worker-pids"
    reaped = tmp_path / "worker-reaped"
    bootstrap = f"""
import asyncio, sys
from pathlib import Path
from ai_memory import gateway, rust_mcp_citations
from ai_memory.rust_mcp_citation_worker import CitationWorker

class Provider:
    def __init__(self, *args): pass
    async def list_sources(self): return [{{"id":"owned-source","ready":True}}]
    async def ask(self, question, source_ids):
        assert source_ids == ["owned-source"]
        if question == "Synthetic hold":
            Path({str(ready)!r}).touch()
            try:
                await asyncio.Future()
            finally:
                Path({str(stopped)!r}).touch()
        return {{"answer":"synthetic result","references":[{{"source_id":"owned-source",
            "cited_text":{f"### {cid} · 0002 · Assistant · 2026-11-10T10:01:00Z"!r}}}]}}
    async def close(self): pass

class Track(CitationWorker):
    def request(self, binary, packet):
        value = super().request(binary, packet)
        with Path({str(worker_log)!r}).open("a") as f:
            f.write(f"{{self._process.pid}} {{self._serial}}\\n")
        return value
    def close(self):
        child = self._process
        super().close()
        if child is not None and child.poll() is not None:
            Path({str(reaped)!r}).touch()

gateway.CitationWorker = Track
gateway.NotebookLMAdapter = Provider
rust_mcp_citations.bundled_helper = lambda _: Path({binary!r})
asyncio.run(gateway.stdio_main(Path(sys.argv[1])))
"""
    wheel_python = os.environ.get("AI_MEMORY_RUST_MCP_WHEEL_PYTHON")
    params = StdioServerParameters(
        command=wheel_python or sys.executable,
        args=["-c", bootstrap, str(db)],
        env={} if wheel_python else {"PYTHONPATH": str(Path(ai_memory.__file__).parents[1])},
    )

    async def good(client):
        result = await client.call_tool("memory_ask", {"question": "Synthetic ready"})
        assert result.structuredContent["sources"][0]["message_ids"] == [original_ids[1]]

    async with asyncio.timeout(15), stdio_client(params) as streams:
        async with ClientSession(*streams) as client:
            await client.initialize()
            await good(client)
            rid = client._request_id
            query = asyncio.create_task(
                client.call_tool("memory_ask", {"question": "Synthetic hold"})
            )
            while not ready.exists():
                await asyncio.sleep(0.01)
            await client.send_notification(
                types.ClientNotification(
                    types.CancelledNotification(
                        params=types.CancelledNotificationParams(requestId=rid, reason="synthetic")
                    )
                )
            )
            with pytest.raises(McpError, match="Request cancelled"):
                await query
            assert stopped.exists()
            await good(client)
    rows = [line.split() for line in worker_log.read_text().splitlines()]
    assert len(rows) == 2 and rows[0][0] == rows[1][0]
    assert [row[1] for row in rows] == ["1", "2"]
    assert reaped.exists()


@pytest.mark.parametrize("mode", ["pending_segment", "pending_job", "healthy", "unsupported"])
async def test_exact_heading_worker_batches_truthful_sync_health(tmp_path, monkeypatch, mode):
    binary = Path(rust_bin())
    db = tmp_path / "state" / "bound.sqlite"
    cid, segment, message_ids = seed_archive(db)
    with Store(db) as owner:
        owner.set_setting("synthetic_padding", "x" * (8 * 1024 * 1024))
        if mode in ("pending_segment", "unsupported"):
            owner.connection.execute(
                "INSERT INTO segments(id,state,created_at) VALUES('SEG-002','sealed','2026-01-01')"
            )
        if mode == "pending_job":
            owner.connection.execute(
                "INSERT INTO sync_jobs(segment_id,revision,title,stage) VALUES(?,11,'synthetic','pending')",
                (segment,),
            )
        if mode == "unsupported":
            owner.set_setting("import_failures", [{"synthetic": True}])
        owner.connection.commit()

    provider = SimulatedNotebook(
        [
            {
                "source_id": "owned-source",
                "citation_number": 1,
                "cited_text": f"### {cid} · 0002 · Assistant · 2026-11-10T10:01:00Z",
            }
        ]
    )
    canonical = gateway.MemoryApplication(db, adapter=provider)
    args = {"question": "Synthetic archive lookup"}
    expected = await canonical.call("memory_ask", args)
    assert expected["sync_status"] == ("up_to_date" if mode == "healthy" else "pending")
    observed = []

    class Instrumented(CitationWorker):
        def request(self, helper, packet):
            data = json.loads(packet)
            reply = super().request(helper, packet)
            observed.append((data, reply))
            assert b"synthetic" not in packet and b"SEG-00" not in packet
            return reply

    monkeypatch.setattr(gateway, "CitationWorker", Instrumented)
    monkeypatch.setattr(gateway, "NotebookLMAdapter", lambda *_: provider)
    monkeypatch.setattr(rust_mcp_citations, "bundled_helper", lambda _: binary)
    async with create_connected_server_and_client_session(gateway.create_server(db)) as client:
        for _ in range(2):
            reply = await client.call_tool("memory_ask", args)
            assert reply.structuredContent == expected
            assert reply.structuredContent["sources"][0]["message_ids"] == [message_ids[1]]

    assert len(observed) == 2
    expected_version = 4 if mode in ("pending_segment", "pending_job") else 2
    for packet, reply in observed:
        assert packet["version"] == expected_version
        if expected_version == 4:
            assert reply["sync_status"] == "pending"
            assert set(packet["sync_health"]) == {mode.split("_")[1]}
        else:
            assert "sync_status" not in reply


@pytest.mark.parametrize("complete", [True, False])
@pytest.mark.parametrize("body", [False, True, "masked-fallback"])
async def test_bounded_full_sync_coverage_can_prove_healthy_or_waiting(
    tmp_path, monkeypatch, complete, body
):
    from ai_memory.segments import SegmentBuilder

    binary = Path(rust_bin())
    db = tmp_path / "state" / "bound.sqlite"
    quote = "A verified synthetic passage inside the compact outbound message."
    if body == "masked-fallback":
        quote = "A verified synthetic **** passage inside the compact outbound message."
    cid, _, message_ids = seed_archive(db, decision=quote)
    with Store(db) as owner:
        owner.set_setting("synthetic_padding", "s" * (8 * 1024 * 1024))
        owner.connection.execute(
            """WITH RECURSIVE n(i) AS (SELECT 3 UNION ALL SELECT i+1 FROM n WHERE i<8200)
               INSERT INTO messages(id,conversation_id,native_id,sequence,role,kind,text,content_hash)
               SELECT 'message-'||i,?,'id-'||i,i,'user','text','synthetic text','synthetic-hash' FROM n""",
            (cid,),
        )
        owner.connection.execute(
            "INSERT INTO segments(id,state,created_at) VALUES('SEG-002','sealed','2026-01-01')"
        )
        owner.connection.execute(
            """INSERT INTO segment_messages(segment_id,message_id,position)
               SELECT 'SEG-002',id,sequence-3 FROM messages WHERE conversation_id=?
               AND sequence>=3 AND sequence<=?""",
            (cid, 8200 if complete else 8199),
        )
        builder = SegmentBuilder(owner)
        builder._refresh("SEG-002")
        revision = owner.connection.execute(
            "SELECT revision FROM segments WHERE id='SEG-002'"
        ).fetchone()[0]
        owner.save_outbound("SEG-002", revision, builder.render_outbound("SEG-002"))
        owner.connection.execute(
            "INSERT INTO source_map VALUES('SEG-002','coverage-source',?)", (revision,)
        )
        owner.attest_source("coverage-source", "SEG-002", revision)
        owner.connection.commit()

    class Provider(SimulatedNotebook):
        async def list_sources(self):
            return [{"id": "owned-source", "ready": True}, {"id": "coverage-source", "ready": True}]

    fake = Provider(
        [
            {
                "source_id": "owned-source",
                "cited_text": quote
                if body
                else f"### {cid} · 0002 · Assistant · 2026-11-10T10:01:00Z",
            }
        ]
    )
    calls = []

    class Observe(CitationWorker):
        def request(self, binary, packet, **kwargs):
            request = json.loads(packet)
            result = super().request(binary, packet, **kwargs)
            calls.append((request, result))
            return result

    monkeypatch.setattr(gateway, "NotebookLMAdapter", lambda *_: fake)
    monkeypatch.setattr(gateway, "CitationWorker", Observe)
    monkeypatch.setattr(rust_mcp_citations, "bundled_helper", lambda _: binary)
    args = {"question": "Synthetic covered message"}
    expected = await gateway.MemoryApplication(db, adapter=fake).call("memory_ask", args)
    assert expected["sync_status"] == ("up_to_date" if complete else "pending")
    async with create_connected_server_and_client_session(gateway.create_server(db)) as client:
        if body:
            cold = await client.call_tool("memory_ask", args)
            assert cold.structuredContent == expected
            assert not calls
            reference = fake.references[0]
            reference["cited_text"] = f"### {cid} · 0002 · Assistant · 2026-11-10T10:01:00Z"
            await client.call_tool("memory_ask", args)
            assert calls[0][0]["version"] == 4
            calls.clear()
            reference["cited_text"] = quote
        result = await client.call_tool("memory_ask", args)
    assert result.structuredContent == expected
    assert result.structuredContent["sources"][0]["message_ids"] == [message_ids[1]]
    if body == "masked-fallback":
        assert calls == []
        return
    [(packet, reply)] = calls
    assert packet["version"] == (5 if body else 4)
    assert quote not in json.dumps(packet)
    assert packet["sync_health"] == {
        "coverage": [[8200, 8200 if complete else 8199]],
        "eligible": 2,
    }
    assert reply["sync_status"] == expected["sync_status"]


def test_over_budget_coverage_rejects_before_scanning_published_memberships(tmp_path, monkeypatch):
    from ai_memory import publication
    from ai_memory.rust_mcp_sync_health import pending_witness

    db = tmp_path / "state" / "bound.sqlite"
    seed_archive(db)
    with Store(db) as owner:
        owner.set_setting("synthetic_padding", "x" * (8 * 1024 * 1024))
        owner.connection.execute(
            """WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<257)
               INSERT INTO conversations(id,external_id,platform,account,models)
               SELECT 'coverage-'||i,'source-'||i,'synthetic','fixture','[]' FROM n"""
        )
        owner.connection.execute(
            """INSERT INTO messages(id,conversation_id,native_id,sequence,role,kind,text,content_hash)
               SELECT 'message-'||id,id,'one',1,'user','text','fixture','fixture'
               FROM conversations WHERE id LIKE 'coverage-%'"""
        )
        owner.connection.commit()
        scope = publication.allowed_sources(owner)

        def cannot_scan(*args, **kwargs):
            pytest.fail("published membership scan triggered for over-budget coverage")

        monkeypatch.setattr(publication, "published_message_counts", cannot_scan)
        with owner.read_snapshot():
            assert pending_witness(owner, scope, coverage=True) is None
