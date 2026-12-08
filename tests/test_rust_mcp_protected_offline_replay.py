"""Compare protected live MCP retrieval denials against ordinary Python stdio."""

import sys

import test_rust_mcp_protected_live_status as protected
import test_rust_mcp_protocol_replay as protocol

native = protected.native
wal = protected.wal
offline_archive = protocol.offline_archive


async def test_protected_mcp_replays_ordinary_unbound_retrieval_errors(
    native, wal, offline_archive
):
    _, path, files = wal
    ordinary, _ = offline_archive
    before = [(file.stat().st_ino, file.stat().st_mode, file.read_bytes()) for file in files[:2]]
    initialize, initialized, tools, *_ = protocol._call("2025-06-18")
    asks = [
        ("memory_ask", {"question": protocol._PRIVATE + " Монгол"}),
        ("memory_ask", {"question": ""}),
        ("memory_ask", {"question": "x" * 4001}),
        ("memory_ask_all_goals_requirements", {"topic": protocol._PRIVATE}),
        ("memory_ask_all_goals_requirements", {"topic": " "}),
        ("memory_ask_all_goals_requirements", {"topic": "x" * 4000}),
    ]
    frames = [initialize, initialized, tools]
    frames.extend(
        {
            "jsonrpc": "2.0",
            "id": index,
            "method": "tools/call",
            "params": {"name": name, "arguments": args},
        }
        for index, (name, args) in enumerate(asks, start=3)
    )
    baseline = await protocol._replay(
        [
            sys.executable,
            "-c",
            "import asyncio, sys; from pathlib import Path; "
            "from ai_memory.gateway import stdio_main; asyncio.run(stdio_main(Path(sys.argv[1])))",
            str(ordinary),
        ],
        frames,
    )
    assert [item["structuredContent"]["error"]["code"] for item in baseline[2:]] == [
        "not_configured",
        "invalid_question",
        "invalid_question",
        "not_configured",
        "invalid_question",
        "invalid_question",
    ]
    candidate = await protocol._replay([native, "--protected-live-status", str(path)], frames)

    def schemas(payload):
        return {
            tool["name"]: (tool["inputSchema"], tool["outputSchema"]) for tool in payload["tools"]
        }

    assert schemas(candidate[1]) == schemas(baseline[1])
    for actual, expected in zip(candidate[2:], baseline[2:], strict=True):
        assert actual["isError"] is expected["isError"] is True
        assert actual["structuredContent"] == expected["structuredContent"]
        assert "answer" not in actual["structuredContent"]
        assert "sources" not in actual["structuredContent"]
        assert protected._PRIVATE not in str(actual["content"])
    assert [
        (file.stat().st_ino, file.stat().st_mode, file.read_bytes()) for file in files[:2]
    ] == before
