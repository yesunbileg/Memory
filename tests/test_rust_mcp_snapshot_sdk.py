"""Smoke the detached Rust transport with the actual Python MCP SDK."""

import asyncio
import json
import os
from pathlib import Path

import pytest
from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client
from test_store import conversation

from ai_memory.archive_files import backup_archive
from ai_memory.store import Store


async def test_official_sdk_only_sees_detached_rust_metadata(tmp_path):
    configured = os.environ.get("AI_MEMORY_RUST_MCP_TEST_BIN")
    if not configured:
        pytest.skip("Set AI_MEMORY_RUST_MCP_TEST_BIN to smoke test the real Rust MCP binary")
    binary = Path(configured)
    assert binary.is_absolute() and binary.is_file() and os.access(binary, os.X_OK)
    snapshot = tmp_path / "SYNTHETIC_PRIVATE_PATH Монгол.sqlite"
    secret = "SYNTHETIC_PRIVATE_SOURCE_TEXT"
    with Store(tmp_path / "live.sqlite") as store:
        packet = conversation(title=secret, account=secret)
        packet["messages"][0]["text"] = secret
        store.ingest(packet)
        backup_archive(store, snapshot)
    original = snapshot.read_bytes(), snapshot.stat().st_mode
    parameters = StdioServerParameters(command=str(binary), args=["--snapshot", str(snapshot)])
    async with asyncio.timeout(15), stdio_client(parameters) as streams:
        async with ClientSession(*streams) as client:
            initial = await client.initialize()
            assert initial.protocolVersion == "2025-06-18"
            assert initial.serverInfo.name == "memory-rust-mcp"
            listed = await client.list_tools()
            (tool,) = listed.tools
            assert tool.name == "memory_snapshot_counts"
            assert tool.inputSchema["additionalProperties"] is False
            assert tool.annotations.readOnlyHint
            result = await client.call_tool(tool.name, {})
            assert result.isError is False
            assert result.structuredContent == {
                "schema_version": 3,
                "conversations": 1,
                "messages": 1,
                "active_segments": 0,
                "mapped_sources": 0,
                "pending_jobs": 0,
            }
            assert json.loads(result.content[0].text) == result.structuredContent
            assert str(snapshot) not in str(result) and secret not in str(result)
    assert (snapshot.read_bytes(), snapshot.stat().st_mode) == original
    assert not list(tmp_path.glob(snapshot.name + "-*"))


def _seed_source(
    store,
    label,
    *,
    mapped=True,
    revision=1,
    current=1,
    content=True,
    state="sealed",
    policy=None,
    receipt=True,
    remote="ready",
    corrupt=False,
):
    from ai_memory.privacy import MASKING_POLICY, snapshot_sha256

    sid = f"SYNTHETIC_PRIVATE_SEGMENT_{label}"
    source = f"SYNTHETIC_PRIVATE_SOURCE_{label}"
    body = b"SYNTHETIC_PRIVATE_SNAPSHOT_BODY"
    sha = snapshot_sha256(body)
    policy = MASKING_POLICY if policy is None else policy
    db = store.connection
    db.execute(
        "INSERT INTO segments(id,state,revision,created_at,content_hash) VALUES(?,?,?,?,?)",
        (sid, state, current, "2026-07-01T00:00:00Z", sha if content else ""),
    )
    if mapped:
        db.execute("INSERT INTO source_map VALUES(?,?,?)", (sid, source, revision))
    if receipt:
        db.execute(
            "INSERT INTO outbound_revisions VALUES(?,?,?,?,?)", (sid, revision, policy, sha, body)
        )
        db.execute(
            "INSERT INTO source_receipts(source_id,segment_id,revision,masking_policy,sha256,verified_at,remote_state) VALUES(?,?,?,?,?,?,?)",
            (source, sid, revision, policy, "bad" if corrupt else sha, 0, remote),
        )
    return sid, source, sha


@pytest.mark.parametrize("docs,cleanup,wanted", [(False, False, (3, 1)), (True, True, (6, 4))])
async def test_official_sdk_detached_source_eligibility_matches_python_oracle(
    tmp_path, docs, cleanup, wanted
):
    from mcp.shared.exceptions import McpError

    from ai_memory.cold_archive import PLAN
    from ai_memory.privacy import MASKING_POLICY
    from ai_memory.publication import allowed_sources
    from ai_memory.web_docs_publication import enable_web_docs

    binary = os.environ.get("AI_MEMORY_RUST_MCP_TEST_BIN")
    if not binary:
        pytest.skip("Set AI_MEMORY_RUST_MCP_TEST_BIN to the real Rust MCP binary")
    snapshot = tmp_path / "SYNTHETIC_PRIVATE_PATH Монгол.sqlite"
    with Store(tmp_path / "owner.sqlite") as store:
        if docs:
            store.set_setting("notebook_id", "SYNTHETIC_PRIVATE_NOTEBOOK")
            enable_web_docs(store, 1)
        _seed_source(store, "current")
        _seed_source(store, "stale", current=2)
        _seed_source(store, "no-content", content=False)
        _seed_source(store, "retired", state="retired")
        _seed_source(store, "not-ready", remote="processing")
        _seed_source(store, "wrong-policy", policy=MASKING_POLICY - 1)
        _seed_source(store, "wrong-hash", corrupt=True)
        _seed_source(store, "unmapped", mapped=False)
        _seed_source(store, "missing-receipt", receipt=False)
        missing, _, _ = _seed_source(store, "missing-job")
        store.connection.execute(
            "INSERT INTO sync_jobs(segment_id,revision,title,stage) VALUES (?,2,'opaque','missing')",
            (missing,),
        )
        staged, _, _ = _seed_source(store, "staged")
        plan = {"children": [staged]}
        if cleanup:
            plan["cleanup"] = None
        store.set_setting(PLAN, plan)
        if docs:
            full, full_source, sha = _seed_source(store, "docs-full")
            pending, pending_source, _ = _seed_source(store, "docs-pending")
            second = "SYNTHETIC_PRIVATE_DOCS_PART_1"
            db = store.connection
            db.executemany(
                "INSERT INTO google_docs_publications VALUES(?,1,?,2)",
                [(full, 0), (pending, 1)],
            )
            db.executemany(
                "INSERT INTO google_docs_parts(segment_id,part,source_id) VALUES (?,?,?)",
                [(full, 0, full_source), (full, 1, second), (pending, 0, pending_source)],
            )
            db.execute(
                "INSERT INTO source_receipts(source_id,segment_id,revision,masking_policy,sha256,verified_at,remote_state) VALUES(?,?,1,?,?,0,'ready')",
                (second, full, MASKING_POLICY, sha),
            )
        store.connection.commit()
        sources = allowed_sources(store)
        current = sum(
            bool(entry["content_hash"]) and entry["source_revision"] == entry["revision"]
            for entry in sources.values()
        )
        assert (len(sources), current) == wanted
        backup_archive(store, snapshot)

    original = snapshot.read_bytes(), snapshot.stat().st_mode
    expected = {
        "schema_version": 3,
        "eligible_sources": wanted[0],
        "current_sources": wanted[1],
        "stale_sources": wanted[0] - wanted[1],
    }
    default = StdioServerParameters(command=binary, args=["--snapshot", str(snapshot)])
    async with asyncio.timeout(15), stdio_client(default) as streams:
        async with ClientSession(*streams) as client:
            await client.initialize()
            (default_tool,) = (await client.list_tools()).tools
            default_counts = await client.call_tool(default_tool.name, {})

    params = StdioServerParameters(
        command=binary, args=["--snapshot", str(snapshot), "--source-eligibility"]
    )
    async with asyncio.timeout(15), stdio_client(params) as streams:
        async with ClientSession(*streams) as client:
            init = await client.initialize()
            assert init.capabilities.tools.listChanged is False
            listed = await client.list_tools()
            by_name = {tool.name: tool for tool in listed.tools}
            assert set(by_name) == {"memory_snapshot_counts", "memory_snapshot_source_eligibility"}
            assert by_name[default_tool.name] == default_tool
            assert await client.call_tool(default_tool.name, {}) == default_counts
            tool = by_name["memory_snapshot_source_eligibility"]
            assert tool.annotations.readOnlyHint and tool.annotations.openWorldHint is False
            assert tool.inputSchema == {
                "type": "object",
                "properties": {},
                "additionalProperties": False,
            }
            assert set(tool.outputSchema["required"]) == expected.keys()
            result = await client.call_tool(tool.name, {})
            assert result.isError is False and result.structuredContent == expected
            assert json.loads(result.content[0].text) == expected
            assert "SYNTHETIC_PRIVATE" not in str((init, listed, result))
            with pytest.raises(McpError, match="Invalid params") as error:
                await client.call_tool(tool.name, {"path": "SYNTHETIC_PRIVATE_ATTACKER_ARGUMENT"})
            assert "SYNTHETIC_PRIVATE" not in str(error.value)
    assert (snapshot.read_bytes(), snapshot.stat().st_mode) == original
    assert not list(tmp_path.glob(snapshot.name + "-*"))


async def test_malformed_source_setting_fails_closed_without_disabling_counts(tmp_path):
    from mcp.shared.exceptions import McpError

    binary = os.environ.get("AI_MEMORY_RUST_MCP_TEST_BIN")
    if not binary:
        pytest.skip("Set AI_MEMORY_RUST_MCP_TEST_BIN to the real Rust MCP binary")
    snapshot = tmp_path / "SYNTHETIC_PRIVATE_PATH.sqlite"
    with Store(tmp_path / "owner.sqlite") as store:
        _seed_source(store, "current")
        store.connection.execute(
            "INSERT INTO settings VALUES ('cold_archive_plan','SYNTHETIC_PRIVATE_INVALID_JSON')"
        )
        store.connection.commit()
        backup_archive(store, snapshot)
    before = snapshot.read_bytes()
    params = StdioServerParameters(
        command=binary, args=["--snapshot", str(snapshot), "--source-eligibility"]
    )
    trace = tmp_path / "stderr.txt"
    with trace.open("w+") as errlog:
        async with asyncio.timeout(15), stdio_client(params, errlog=errlog) as streams:
            async with ClientSession(*streams) as client:
                await client.initialize()
                with pytest.raises(
                    McpError, match="Snapshot source eligibility unavailable"
                ) as error:
                    await client.call_tool("memory_snapshot_source_eligibility", {})
                assert "SYNTHETIC_PRIVATE" not in str(error.value)
                data = await client.call_tool("memory_snapshot_counts", {})
                assert data.isError is False and data.structuredContent["mapped_sources"] == 1
        errlog.seek(0)
        assert not errlog.read()
    assert snapshot.read_bytes() == before
    assert not list(tmp_path.glob(snapshot.name + "-*"))
