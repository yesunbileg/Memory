"""Exercise the existing MCP transport with an explicitly selected Rust validator."""

import json
import os
import stat
import subprocess
import sys
from pathlib import Path

import pytest
from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client

import ai_memory
from ai_memory.cli import main
from ai_memory.gateway import GOALS_QUESTION, GOALS_TOOL, MemoryApplication

BIN_ENV = "AI_MEMORY_RUST_MCP_TEST_BIN"


def rust_bin():
    path = os.environ.get(BIN_ENV)
    if not path:
        pytest.skip(f"Set {BIN_ENV} to the locally built official Rust validator")
    return str(Path(path).resolve(strict=True))


def validator_wrapper(tmp_path, binary, *, invalid=False):
    log = tmp_path / "validator-inputs.jsonl"
    script = tmp_path / "trusted-wrapper"
    script.write_text(
        f"#!{sys.executable}\n"
        "import subprocess, sys\n"
        "payload = sys.stdin.buffer.read()\n"
        f"with open({str(log)!r}, 'ab') as file: file.write(payload + b'\\n')\n"
        + (
            "print('invalid output')\n"
            if invalid
            else f"result = subprocess.run([{binary!r}, *sys.argv[1:]], input=payload)\n"
            "sys.exit(result.returncode)\n"
        ),
        encoding="utf-8",
    )
    script.chmod(stat.S_IRUSR | stat.S_IWUSR | stat.S_IXUSR)
    return script, log


@pytest.mark.parametrize("invalid", [False, True])
async def test_production_stdio_rust_validation_does_not_send_input_values(tmp_path, invalid):
    binary = rust_bin()
    script, log = validator_wrapper(tmp_path, binary, invalid=invalid)
    db = tmp_path / "archive.sqlite"
    assert main(["--db", str(db), "init"]) == 0
    parameters = StdioServerParameters(
        env={
            "PYTHONPATH": str(Path(ai_memory.__file__).resolve().parents[1]),
            "AI_MEMORY_RUST_MCP_VALIDATOR": str(script),
        },
        command=sys.executable,
        args=["-m", "ai_memory", "--db", str(db), "mcp"],
    )
    test_calls = [
        ("memory_status", {}),
        ("memory_status", {"SYNTHETIC_PRIVATE_KEY": "opaque"}),
        ("memory_ask", {"question": "Нууц_SYNTHETIC_PRIVATE_VALUE"}),
        ("memory_ask", {"question": "\x1c\u2003\n"}),
        ("memory_ask", {"question": "🧪" * 4000}),
        ("memory_ask", {"question": "🧪" * 4001}),
        (GOALS_TOOL, {"topic": "🧪" * (4000 - len(GOALS_QUESTION.format(topic="")) + 1)}),
    ]
    async with stdio_client(parameters) as streams:
        async with ClientSession(*streams) as client:
            await client.initialize()
            tool_names = {entry.name for entry in (await client.list_tools()).tools}
            assert tool_names == {"memory_status", "memory_ask", GOALS_TOOL}
            app = MemoryApplication(db)
            for tool, args in test_calls:
                result = await client.call_tool(tool, args)
                expected = await app.call(tool, args)
                # The SDK may add optional schema-external serialization fields;
                # the original application payload must remain identical.
                assert result.structuredContent == expected
                assert result.isError == ("error" in expected)

    raw = log.read_text(encoding="utf-8")
    assert str(db) not in raw
    assert "SYNTHETIC_PRIVATE" not in raw
    assert "🧪" not in raw
    data = [json.loads(line) for line in raw.splitlines()]
    assert len(data) == len(test_calls)
    assert data[0] == {"version": 1, "tool": "memory_status", "arguments": {}}
    assert data[3]["arguments"] == {"question": "   "}
    assert len(data[4]["arguments"]["question"]) == 4000
    assert len(data[5]["arguments"]["question"]) == 4001


def test_validator_wire_has_fixed_bounded_errors():
    binary = rust_bin()
    for payload in (b'{"version":99,"tool":"SYNTHETIC_PRIVATE"}', b"X" * 8193):
        result = subprocess.run(
            [binary, "--validate-input-v1"],
            input=payload,
            capture_output=True,
            check=False,
            timeout=5,
        )
        assert result.returncode == 2
        assert result.stdout == b""
        assert result.stderr == b"invalid_request\n"
