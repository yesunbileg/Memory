"""Ordinary MCP memory_status parity on explicitly supported closed backups."""

import asyncio
import json
import os
import shutil
import sys
from contextlib import AsyncExitStack
from pathlib import Path

import pytest
from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client
from mcp.shared.exceptions import McpError

from ai_memory.archive_files import backup_archive
from ai_memory.store import Store


@pytest.fixture
def binary():
    path = os.environ.get("AI_MEMORY_RUST_MCP_TEST_BIN")
    if not path:
        pytest.skip("Set AI_MEMORY_RUST_MCP_TEST_BIN to the real Rust MCP binary")
    return path


async def client(stack, params):
    streams = await stack.enter_async_context(stdio_client(params))
    session = await stack.enter_async_context(ClientSession(*streams))
    await session.initialize()
    return session


def packet(identifier):
    return {
        "platform": "chatgpt",
        "account": "SYNTHETIC_PRIVATE_ACCOUNT",
        "external_id": identifier,
        "title": "SYNTHETIC_PRIVATE_HEADER",
        "messages": [
            {
                "native_id": "fixture",
                "sequence": 1,
                "role": "user",
                "text": "SYNTHETIC_PRIVATE_TRANSCRIPT",
            }
        ],
    }


@pytest.mark.parametrize(
    "state", ["empty", "pending", "retry", "preflight", "dot_only", "mixed_dot"]
)
async def test_ordinary_status_matches_python_sdk_on_unbound_snapshots(tmp_path, binary, state):
    pending = state in ("pending", "retry", "mixed_dot")
    has_dot = state in ("dot_only", "mixed_dot")
    retry = state == "retry"
    snapshot = tmp_path / "SYNTHETIC_PRIVATE_BACKUP.sqlite"
    oracle = tmp_path / "python.sqlite"
    with Store(tmp_path / "owner.sqlite") as store:
        if has_dot:
            fixture_id = "dot:" + "a" * 64 + "~" + "b" * 32
            store.ingest(packet(fixture_id))
            if state == "mixed_dot":
                store.ingest({**packet(fixture_id), "platform": "claude"})
        if state == "preflight":
            from ai_memory.diagnostics import SAFE_FAILURES

            codes = sorted(SAFE_FAILURES)
            store.set_setting(
                "sync_preflight_errors",
                ["SYNTHETIC_PRIVATE_IGNORED_SCALAR", None, ["SYNTHETIC_PRIVATE_IGNORED_LIST"]]
                + [{"reason": code, "token": "SYNTHETIC_PRIVATE_FIELD"} for code in codes]
                + [{"reason": "SYNTHETIC_PRIVATE_ERROR"}, {"reason": 3}, {}, {"reason": None}],
            )
        if pending:
            db = store.connection
            first = store.ingest(packet("one"))
            store.ingest(packet("two"))
            first_message = db.execute(
                "SELECT id FROM messages WHERE conversation_id=?", (first,)
            ).fetchone()[0]
            db.execute(
                "INSERT INTO segments(id,state,revision,created_at) VALUES ('SYNTHETIC_PRIVATE_SEG','sealed',2,'2026-01-01')"
            )
            db.execute(
                "INSERT INTO segment_messages VALUES ('SYNTHETIC_PRIVATE_SEG',?,0)",
                (first_message,),
            )
            db.execute(
                "INSERT INTO sync_jobs(segment_id,revision,title,stage) VALUES ('SYNTHETIC_PRIVATE_SEG',2,'opaque','missing')"
            )
            db.execute("INSERT INTO checkpoints VALUES ('capture-conflict:test','{}')")
            if retry:
                from ai_memory.diagnostics import SAFE_FAILURES

                reasons = sorted(SAFE_FAILURES) + ["SYNTHETIC_PRIVATE_ERROR"]
                for index, reason in enumerate(reasons, 100):
                    segment = f"SEG-{index}"
                    db.execute(
                        "INSERT INTO segments(id,state,revision,created_at) VALUES(?, 'sealed', 1, '2026-01-01')",
                        (segment,),
                    )
                    sha = store.save_outbound(segment, 1, "synthetic fixture")
                    db.execute(
                        """INSERT INTO sync_jobs(
                          segment_id,revision,title,stage,error,attempts,next_attempt
                        ) VALUES(?,1,?,'blocked',?,2,?)""",
                        (segment, f"{segment}-r1-{sha[:16]}.md", reason, index / 10),
                    )
            db.commit()
        backup_archive(store, snapshot)
    shutil.copyfile(snapshot, oracle)
    before = snapshot.read_bytes(), snapshot.stat().st_mode

    root = Path(__file__).resolve().parents[1]
    python = StdioServerParameters(
        command=sys.executable,
        env={"PYTHONPATH": str(root / "src"), "AI_MEMORY_RUST_MCP_VALIDATOR": ""},
        args=["-m", "ai_memory", "--db", str(oracle), "mcp"],
    )
    rust = StdioServerParameters(
        command=binary, args=["--snapshot", str(snapshot), "--source-eligibility"]
    )
    async with asyncio.timeout(15), AsyncExitStack() as stack:
        py = await client(stack, python)
        rs = await client(stack, rust)
        py_tools = {t.name: t for t in (await py.list_tools()).tools}
        rs_tools = {t.name: t for t in (await rs.list_tools()).tools}
        assert set(py_tools) == {
            "memory_status",
            "memory_ask",
            "memory_ask_all_goals_requirements",
        }
        assert set(py_tools) <= set(rs_tools)
        actual = rs_tools["memory_status"]
        expected = py_tools["memory_status"]
        assert actual.inputSchema == expected.inputSchema
        assert actual.outputSchema == expected.outputSchema
        result = await rs.call_tool(actual.name, {})
        reference = await py.call_tool(actual.name, {})
        assert result.isError is reference.isError is False
        assert result.structuredContent == reference.structuredContent
        assert json.loads(result.content[0].text) == json.loads(reference.content[0].text)
        fields = result.structuredContent
        assert fields["last_verified_remote"] == {"managed_sources": [], "eligible_sources": 0}
        assert fields["notebook"] == {"configured": False, "connected": False}
        assert fields["pending_jobs"] == int(pending) + (len(reasons) if retry else 0)
        if retry:
            assert [item["reason"] for item in fields["sync_errors"]] == [
                *reasons[:-1],
                "operation_failed",
            ]
        if state == "preflight":
            assert fields["sync_preflight_errors"] == [
                {"reason": code} for code in [*codes, *(["operation_failed"] * 4)]
            ]
        assert fields["unassigned_messages"] == int(pending) + int(state == "mixed_dot")
        if has_dot:
            assert fields["conversations"] == fields["messages"] == (4 if pending else 1)
            assert fields["pending_conversations"] == (3 if pending else 0)
            assert fixture_id not in str(result.structuredContent)
            if not pending:
                assert fields["next_actions"] == ["Configure the notebook with ai-memory init."]
        assert fields["sync_status"] == ("pending" if pending else "no_sources")
        args = {"path": "SYNTHETIC_PRIVATE_REQUEST"}
        error = await rs.call_tool(actual.name, args)
        expected_error = await py.call_tool(actual.name, args)
        assert error.isError is expected_error.isError is True
        assert error.structuredContent == expected_error.structuredContent
        assert "SYNTHETIC_PRIVATE" not in str((actual, result, error))
        for name, param in (
            ("memory_ask", "question"),
            ("memory_ask_all_goals_requirements", "topic"),
        ):
            denied_tool = rs_tools[name]
            py_tool = py_tools[name]
            assert denied_tool.inputSchema == py_tool.inputSchema
            assert denied_tool.outputSchema == py_tool.outputSchema
            assert denied_tool.annotations.openWorldHint is False
            cap = py_tool.inputSchema["properties"][param]["maxLength"]
            test_cases = [
                ({param: "SYNTHETIC_PRIVATE_PROMPT"}, "not_configured"),
                ({param: "🦀" * cap}, "not_configured"),
                ({param: "🦀" * (cap + 1)}, "invalid_question"),
                ({param: "\x1c\u3000 "}, "invalid_question"),
                ({param: {"SYNTHETIC_PRIVATE_PROMPT": True}}, "invalid_question"),
                ({param: "SYNTHETIC_PRIVATE_PROMPT", "extra": True}, "invalid_question"),
                ({}, "invalid_question"),
            ]
            for arguments, expected_code in test_cases:
                actual_denial = await rs.call_tool(name, arguments)
                python_denial = await py.call_tool(name, arguments)
                assert actual_denial.isError is python_denial.isError is True
                data = actual_denial.structuredContent
                assert data == python_denial.structuredContent
                assert data == json.loads(actual_denial.content[0].text)
                assert data["error"]["code"] == expected_code
                assert "sources" not in data and "answer" not in data
                assert "SYNTHETIC_PRIVATE" not in str(actual_denial)
    assert (snapshot.read_bytes(), snapshot.stat().st_mode) == before
    assert not list(tmp_path.glob(snapshot.name + "-*"))


@pytest.mark.parametrize(
    "unsupported",
    [
        "binding",
        "import_diagnostics",
        "invalid_preflight_container",
        "invalid_preflight_reason",
        "oversized_preflight_list",
        "malformed_storage",
        "unsafe_retry_id",
        "unsafe_retry_stage",
        "oversized_retry_list",
    ],
)
async def test_unproven_status_is_not_advertised_on_snapshot(tmp_path, binary, unsupported):
    snapshot = tmp_path / "closed.sqlite"
    with Store(tmp_path / "owner.sqlite") as store:
        if unsupported == "binding":
            store.set_setting("notebook_id", "SYNTHETIC_PRIVATE_NOTEBOOK")
        elif unsupported == "import_diagnostics":
            store.set_setting("import_failures", [{"message": "SYNTHETIC_PRIVATE"}])
        elif unsupported == "invalid_preflight_container":
            store.set_setting("sync_preflight_errors", {"reason": "SYNTHETIC_PRIVATE"})
        elif unsupported == "invalid_preflight_reason":
            store.set_setting("sync_preflight_errors", [{"reason": ["SYNTHETIC_PRIVATE"]}])
        elif unsupported == "oversized_preflight_list":
            store.set_setting("sync_preflight_errors", [{"reason": "timeout"}] * 129)
        elif unsupported == "malformed_storage":
            store.connection.execute(
                "INSERT INTO settings VALUES('storage_path','SYNTHETIC_PRIVATE_INVALID_JSON')"
            )
            store.connection.commit()
        else:
            db = store.connection
            jobs = 129 if unsupported == "oversized_retry_list" else 1
            for index in range(jobs):
                segment = (
                    "SYNTHETIC_PRIVATE_ID"
                    if unsupported == "unsafe_retry_id"
                    else f"SEG-{index:03}"
                )
                stage = (
                    "SYNTHETIC_PRIVATE_STAGE" if unsupported == "unsafe_retry_stage" else "missing"
                )
                db.execute(
                    "INSERT INTO segments(id,state,revision,created_at) VALUES(?, 'sealed', 1, '2026-01-01')",
                    (segment,),
                )
                sha = (
                    store.save_outbound(segment, 1, "synthetic fixture")
                    if stage != "missing"
                    else None
                )
                db.execute(
                    "INSERT INTO sync_jobs(segment_id,revision,title,stage,error) VALUES(?,1,?,?,'timeout')",
                    (segment, f"{segment}-r1-{sha[:16] if sha else 'missing'}.md", stage),
                )
            db.commit()
        backup_archive(store, snapshot)
    rust = StdioServerParameters(
        command=binary, args=["--snapshot", str(snapshot), "--source-eligibility"]
    )
    async with asyncio.timeout(15), AsyncExitStack() as stack:
        rust = await client(stack, rust)
        listed = (await rust.list_tools()).tools
        assert {tool.name for tool in listed} == {
            "memory_snapshot_counts",
            "memory_snapshot_source_eligibility",
        }
        assert "SYNTHETIC_PRIVATE" not in str(listed)
        with pytest.raises(McpError, match="Invalid params") as denied:
            await rust.call_tool("memory_ask", {"question": "SYNTHETIC_PRIVATE_PROMPT"})
        assert "SYNTHETIC_PRIVATE" not in str(denied.value)


async def test_snapshot_counts_do_not_substitute_for_configured_local_status(tmp_path, binary):
    import subprocess

    archive = tmp_path / "owner.sqlite"
    snapshot = tmp_path / "closed.sqlite"
    with Store(archive) as store:
        store.ingest(packet("dot:" + "a" * 64 + "~" + "b" * 32))
        store.ingest({**packet("ordinary"), "platform": "claude"})
        store.set_setting("notebook_id", "SYNTHETIC_PRIVATE_NOTEBOOK")
        backup_archive(store, snapshot)

    result = subprocess.run(
        [sys.executable, "-m", "ai_memory", "--db", archive, "status"],
        capture_output=True,
        check=True,
        timeout=10,
    )
    local = json.loads(result.stdout)
    assert local["notebook_configured"] is True
    assert local["messages"] == 2
    assert local["pending_conversations"] == 1
    assert local["unassigned_messages"] == 1
    assert local["sync_status"] == "pending"
    assert "notebook" not in local  # The live MCP response adds this envelope.

    rust = StdioServerParameters(
        command=binary, args=["--snapshot", str(snapshot), "--source-eligibility"]
    )
    async with asyncio.timeout(15), AsyncExitStack() as stack:
        rs = await client(stack, rust)
        assert {tool.name for tool in (await rs.list_tools()).tools} == {
            "memory_snapshot_counts",
            "memory_snapshot_source_eligibility",
        }
        counts = await rs.call_tool("memory_snapshot_counts", {})
        assert counts.isError is False
        assert counts.structuredContent["messages"] == local["messages"]
        assert "pending_conversations" not in counts.structuredContent
        assert "notebook_configured" not in counts.structuredContent


@pytest.mark.parametrize(
    ("setting", "value"),
    [
        ("storage_path", {"SYNTHETIC_PRIVATE_STORAGE": True}),
        ("storage_path", "SYNTHETIC_PRIVATE\x00PATH"),
        ("notebook_identity", ["SYNTHETIC_PRIVATE_IDENTITY"]),
    ],
)
async def test_unbound_snapshot_does_not_hide_gateway_binding_errors(
    tmp_path, binary, setting, value
):
    snapshot = tmp_path / "closed.sqlite"
    oracle = tmp_path / "oracle.sqlite"
    with Store(tmp_path / "owner.sqlite") as store:
        store.set_setting(setting, value)
        backup_archive(store, snapshot)
    shutil.copyfile(snapshot, oracle)
    before = snapshot.read_bytes(), snapshot.stat().st_mode

    python = StdioServerParameters(
        command=sys.executable,
        args=["-m", "ai_memory", "--db", str(oracle), "mcp"],
    )
    rust = StdioServerParameters(
        command=binary, args=["--snapshot", str(snapshot), "--source-eligibility"]
    )
    async with asyncio.timeout(15), AsyncExitStack() as stack:
        py = await client(stack, python)
        rs = await client(stack, rust)
        error = await py.call_tool("memory_status", {})
        assert error.isError is True
        assert error.structuredContent["error"]["code"] == "archive_error"
        listed = (await rs.list_tools()).tools
        assert {tool.name for tool in listed} == {
            "memory_snapshot_counts",
            "memory_snapshot_source_eligibility",
        }
        assert "SYNTHETIC_PRIVATE" not in str((error, listed))
    assert (snapshot.read_bytes(), snapshot.stat().st_mode) == before
