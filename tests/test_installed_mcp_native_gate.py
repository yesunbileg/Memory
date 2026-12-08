"""Opt-in, offline native MCP release gate for a regular paired wheel install.

AI_MEMORY_MCP_PAIRED_BIN must name the installed bin directory containing an
ELF ai-memory and its Python compatibility sibling. AI_MEMORY_MCP_BASELINE_RED=1
allows testing the known old fallback instead of expecting native acceptance.
No flags or Python monkeypatches are passed to the MCP server. On hosts that
enforce trusted archive ancestry, set pytest --basetemp to a private (0700),
trusted tree outside /tmp. Use an unconfigured synthetic archive only.
"""

import asyncio
import json
import os
import re
import shlex
import shutil
import sqlite3
import subprocess
import sys
from contextlib import closing
from pathlib import Path

import pytest
from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client

TOOLS = ("memory_status", "memory_ask", "memory_ask_all_goals_requirements")
NOT_CONFIGURED = "not_configured"
BINDING = "fixture-notebook"
QUESTION = "Synthetic fixture question"
DENY_NETWORK = r"""
import ctypes as c, errno, os, socket, sys
lib = c.CDLL("libseccomp.so.2")
class Compare(c.Structure):
    _fields_ = [("arg", c.c_uint), ("op", c.c_int), ("a", c.c_uint64), ("b", c.c_uint64)]
lib.seccomp_init.argtypes = (c.c_uint32,)
lib.seccomp_init.restype = c.c_void_p
lib.seccomp_rule_add_array.argtypes = (c.c_void_p, c.c_uint32, c.c_int, c.c_uint, c.POINTER(Compare))
lib.seccomp_syscall_resolve_name.argtypes = (c.c_char_p,)
lib.seccomp_load.argtypes = (c.c_void_p,)
context = lib.seccomp_init(0x7fff0000)
assert context
deny = 0x00050000 | errno.EPERM
for call in (b"socket", b"socketpair", b"io_uring_setup"):
    number = lib.seccomp_syscall_resolve_name(call)
    assert number >= 0
    cmp = Compare(0, 1, int(socket.AF_UNIX), 0)  # SCMP_CMP_NE
    assert lib.seccomp_rule_add_array(context, deny, number,
        0 if call == b"io_uring_setup" else 1,
        None if call == b"io_uring_setup" else c.byref(cmp)) == 0
assert lib.seccomp_load(context) == 0
for domain in (socket.AF_INET, socket.AF_INET6):
    try:
        with socket.socket(domain):
            raise RuntimeError("network isolation not active")
    except OSError as error:
        assert error.errno == errno.EPERM
os.execv(sys.argv[1], sys.argv[1:])
"""


def _offline_args(command, *args):
    return [sys.executable, "-I", "-c", DENY_NETWORK, str(command), *map(str, args)]


def _clean_env(home):
    return {
        "HOME": str(home),
        "XDG_CONFIG_HOME": str(home / "config"),
        "XDG_CACHE_HOME": str(home / "cache"),
        "XDG_DATA_HOME": str(home / "data"),
        "XDG_STATE_HOME": str(home / "state"),
        "PATH": "/usr/bin:/bin",
        "LANG": "C.UTF-8",
    }


def _init(oracle, home, archive):
    result = subprocess.run(
        _offline_args(oracle, "--db", archive, "init"),
        env=_clean_env(home),
        capture_output=True,
        text=True,
        timeout=10,
    )
    assert result.returncode == 0, (result.stdout, result.stderr)


def _bind(archive, bound):
    # This deliberately simulates an external change during the *same* stdio
    # session. The fixture contains no synced receipts, transcripts or accounts.
    with closing(sqlite3.connect(archive, timeout=3)) as con, con:
        if bound:
            con.execute(
                "INSERT INTO settings(key,value) VALUES (?, ?)",
                ("notebook_id", json.dumps(BINDING)),
            )
        else:
            con.execute("DELETE FROM settings WHERE key = 'notebook_id'")


async def _run(command, archive, home, log, trace=None, *, native_local=False):
    launcher = _offline_args(command, "--db", archive, "mcp")
    if trace:
        launcher = [
            shutil.which("strace"),
            "-f",
            "-qq",
            "-s",
            "4096",
            "-o",
            str(trace),
            "-e",
            "trace=execve,execveat",
            "--",
            *launcher,
        ]
    params = StdioServerParameters(
        command=launcher[0],
        args=launcher[1:],
        env=_clean_env(home),
        cwd=home,
    )
    with log.open("w+", encoding="utf-8") as errors:
        async with (
            asyncio.timeout(15),
            stdio_client(params, errlog=errors) as streams,
            ClientSession(*streams) as session,
        ):
            init = await session.initialize()
            tools = await session.list_tools()
            assert tuple(tool.name for tool in tools.tools) == TOOLS
            ping = await session.send_ping()
            status = await session.call_tool(TOOLS[0])
            ask = await session.call_tool(TOOLS[1], {"question": QUESTION})
            goals = await session.call_tool(TOOLS[2], {"topic": QUESTION})
            bad = await session.call_tool(TOOLS[1], {"question": []})
            assert not status.structuredContent["notebook"]["configured"]
            assert ask.structuredContent["error"]["code"] == NOT_CONFIGURED
            assert goals.structuredContent["error"]["code"] == NOT_CONFIGURED
            assert bad.structuredContent["error"]["code"] == "invalid_question"
            _bind(archive, True)
            configured = await session.call_tool(TOOLS[0])
            unavailable = await session.call_tool(TOOLS[1], {"question": QUESTION})
            if native_local:
                # A native MCP session is admitted only to its unconfigured
                # archive. A different binding cannot add new authority.
                for result in (configured, unavailable):
                    assert result.isError
                    assert result.structuredContent["error"]["code"] == "native_mcp_scope_changed"
            else:
                assert configured.structuredContent["notebook"]["configured"]
                assert unavailable.structuredContent["error"]["code"] == "no_synced_sources"
            _bind(archive, False)
            after_status = await session.call_tool(TOOLS[0])
            assert not after_status.structuredContent["notebook"]["configured"]
            after_ask = await session.call_tool(TOOLS[1], {"question": QUESTION})
            assert after_ask.structuredContent["error"]["code"] == NOT_CONFIGURED
            assert await session.list_tools() == tools
            return (
                init,
                tools,
                ping,
                status,
                ask,
                goals,
                bad,
                configured,
                unavailable,
                after_status,
                after_ask,
            )


def _assert_native_trace(trace, install):
    # strace does not emit a separate exec for a shebang interpreter. Require
    # every successful exec other than the known harness to be an ELF in the
    # exercised install. Do not count a forked native helper as Python.
    entries = trace.read_text().splitlines()
    paths = []
    for line in entries:
        if "execve" not in line:
            continue
        # Ignore an unsuccessful synchronous call, but never accept split or
        # anonymous exec traces as proof.
        if re.search(r" = -1 [A-Z]+ ", line):
            continue
        match = re.search(r'execve\("([^"\\]+)", .*\)\s*= 0$', line)
        assert match is not None, "Unrecognized successful or incomplete exec trace"
        paths.append(Path(match[1]))
    assert paths[:2] == [Path(sys.executable), install / "ai-memory"]
    for path in paths[1:]:
        assert path.resolve().is_relative_to(install)
        with path.open("rb") as handle:
            assert handle.read(4) == b"\x7fELF"
        assert path.name in {"ai-memory", "memory-rust-mcp-isolated", "memory-rust-mcp"}


@pytest.mark.skipif(not sys.platform.startswith("linux"), reason="Linux release gate")
async def test_installed_mcp_native_gate(tmp_path):
    supplied = os.getenv("AI_MEMORY_MCP_PAIRED_BIN")
    if not supplied:
        pytest.skip("provide an installed paired wheel bin directory")
    install = Path(supplied).resolve(strict=True)
    native = install / "ai-memory"
    with native.open("rb") as handle:
        assert handle.read(4) == b"\x7fELF", "paired ai-memory is not a native executable"
    oracle = install / "ai-memory-python"
    assert oracle.is_file()

    # Do not edit the real install. Preserve script shebangs and helper
    # siblings in the scratch copy; replace only the compatibility script.
    candidate = tmp_path / "bin"
    shutil.copytree(install, candidate, symlinks=True)
    marker = tmp_path / "compatibility-invoked"
    shim = candidate / "ai-memory-python"
    shim.unlink()
    shim.write_text(f"#!/bin/sh\nprintf fallback > {shlex.quote(str(marker))}\nexit 99\n")
    shim.chmod(0o700)

    legacy_home = tmp_path / "legacy-home"
    legacy_home.mkdir(mode=0o700)
    legacy = legacy_home / "fixture.sqlite"
    _init(oracle, legacy_home, legacy)
    expected = await _run(oracle, legacy, legacy_home, tmp_path / "legacy.stderr")

    baseline = os.getenv("AI_MEMORY_MCP_BASELINE_RED") == "1"
    # Compare the unmodified installed path to the explicit compatibility
    # oracle as well. This distinguishes a healthy fallback from a broken CLI.
    stock_home = tmp_path / "stock-home"
    stock_home.mkdir(mode=0o700)
    stock = stock_home / "fixture.sqlite"
    _init(oracle, stock_home, stock)
    stock_result = await _run(
        native, stock, stock_home, tmp_path / "stock.stderr", native_local=not baseline
    )
    if baseline:
        assert [_mcp_semantic(value) for value in stock_result] == [
            _mcp_semantic(value) for value in expected
        ]
    else:
        assert [_mcp_semantic(value) for value in stock_result[:7] + stock_result[9:]] == [
            _mcp_semantic(value) for value in expected[:7] + expected[9:]
        ]

    home = tmp_path / "native-home"
    home.mkdir(mode=0o700)
    archive = home / "fixture.sqlite"
    _init(oracle, home, archive)
    probe = shutil.which("strace")
    has_ptrace = (
        probe
        and subprocess.run(
            [probe, "-qq", "-e", "trace=execve", "/bin/true"],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=5,
        ).returncode
        == 0
    )
    trace = tmp_path / "native.exec" if has_ptrace else None
    try:
        actual = await _run(
            candidate / "ai-memory", archive, home, tmp_path / "native.stderr", trace,
            native_local=True,
        )
    except Exception:
        if marker.exists():
            if baseline:
                assert marker.read_text() == "fallback"
                return
            pytest.fail(
                "ordinary ai-memory mcp entered its Python compatibility shim", pytrace=False
            )

        raise
    assert not baseline, "baseline native route did not enter compatibility shim"
    assert not marker.exists(), "ordinary ai-memory mcp entered its Python compatibility shim"
    assert [_mcp_semantic(value) for value in actual] == [
        _mcp_semantic(value) for value in stock_result
    ]
    if trace is None:
        pytest.skip("shim and response parity passed; ptrace denied, no full native proof")
    _assert_native_trace(trace, candidate)


def _mcp_semantic(value):
    """Compare complete SDK results; JSON text echoes may vary in formatting."""
    response = value.model_dump(mode="json", by_alias=True)
    if "structuredContent" in response:
        for block in response["content"]:
            if block.get("type") == "text":
                block["text"] = json.loads(block["text"])
    return response


@pytest.mark.skipif(not sys.platform.startswith("linux"), reason="Linux protected WAL gate")
@pytest.mark.parametrize("installed", [False, True], ids=["helper", "installed"])
@pytest.mark.parametrize("warm", [False, True], ids=["cold", "active"])
async def test_mcp_ordinary_local_candidate(tmp_path, warm, installed):
    marker = None
    if installed:
        supplied = os.getenv("AI_MEMORY_MCP_LOCAL_PAIRED_BIN")
        if not supplied:
            pytest.skip("provide the installed candidate paired wheel bin directory")
        package = Path(supplied).resolve(strict=True)
        candidate = tmp_path / "bin"
        shutil.copytree(package, candidate, symlinks=True)
        binary = candidate / "ai-memory"
        oracle = package / "ai-memory-python"
        marker = tmp_path / "unexpected-python"
        shim = candidate / "ai-memory-python"
        shim.unlink()
        shim.write_text(f"#!/bin/sh\nprintf reached > {shlex.quote(str(marker))}\nexit 99\n")
        shim.chmod(0o700)
        for executable in (binary, candidate / "memory-rust-mcp-isolated"):
            with executable.open("rb") as handle:
                assert handle.read(4) == b"\x7fELF"
    else:
        binary = os.getenv("AI_MEMORY_MCP_ORDINARY_LOCAL_BIN")
        oracle = os.getenv("AI_MEMORY_MCP_ORACLE")
        if not binary or not oracle:
            pytest.skip("provide a native helper and the pinned Python MCP oracle")
        binary = Path(binary).resolve(strict=True)
        oracle = Path(oracle).resolve(strict=True)
    tmp_path.chmod(0o700)
    oracle_home = tmp_path / "oracle"
    oracle_home.mkdir(mode=0o700)
    oracle_db = oracle_home / "fixture.sqlite"
    _init(oracle, oracle_home, oracle_db)
    expected = await _run(oracle, oracle_db, oracle_home, tmp_path / "oracle.stderr")

    local_home = tmp_path / "native"
    local_home.mkdir(mode=0o700)
    local_db = local_home / "fixture.sqlite"
    _init(oracle, local_home, local_db)
    # A cold archive has no companions; the active case retains a regular
    # SQLite connection throughout. Both cases use the same normal tool flow.
    local_db.chmod(0o600)
    sidecars = [Path(str(local_db) + suffix) for suffix in ("-wal", "-shm")]
    conn = sqlite3.connect(local_db) if warm else None
    try:
        if conn is not None:
            conn.execute("SELECT count(*) FROM sqlite_schema").fetchone()
            for sidecar in sidecars:
                sidecar.chmod(0o600)
        else:
            assert not any(sidecar.exists() for sidecar in sidecars)
        first_bytes = local_db.read_bytes()
        env = _clean_env(local_home)
        if installed:
            launcher = _offline_args(binary, "--db", local_db, "mcp")
        else:
            launcher = _offline_args(binary, "--ordinary-local-v1", local_db)
        params = StdioServerParameters(
            command=launcher[0],
            args=launcher[1:],
            env=env,
            cwd=local_home,
        )
        with (tmp_path / "native.stderr").open("w+", encoding="utf-8") as log:
            async with (
                asyncio.timeout(15),
                stdio_client(params, errlog=log) as streams,
                ClientSession(*streams) as session,
            ):
                init = await session.initialize()
                tools = await session.list_tools()
                ping = await session.send_ping()
                args = {"question": QUESTION}
                topics = {"topic": QUESTION}
                status = await session.call_tool(TOOLS[0])
                ask = await session.call_tool(TOOLS[1], args)
                goals = await session.call_tool(TOOLS[2], topics)
                malformed = await session.call_tool(TOOLS[1], {"question": []})
                actual = (init, tools, ping, status, ask, goals, malformed)
                assert [_mcp_semantic(value) for value in actual] == [
                    _mcp_semantic(value) for value in expected[:7]
                ]

                assert local_db.read_bytes() == first_bytes
                if not warm:
                    assert not any(sidecar.exists() for sidecar in sidecars)
                _bind(local_db, True)
                for name, arguments in zip(TOOLS, ({}, args, topics), strict=True):
                    refused = await session.call_tool(name, arguments)
                    assert refused.isError
                    assert refused.structuredContent["error"]["code"] == "native_mcp_scope_changed"
                strict_env = {**env, "AI_MEMORY_MCP_LOCAL_CANDIDATE": "1"} if installed else env
                if installed:
                    # Configured MCP does not become local merely because the Rust
                    # runtime is now the default for definitively local archives.
                    compatibility = subprocess.run(
                        launcher, input="", text=True, capture_output=True, timeout=5, env=env,
                    )
                    assert compatibility.returncode == 99
                    assert marker is not None and marker.exists()
                    marker.unlink()
                other = subprocess.run(
                    launcher,
                    input='{"jsonrpc":"2.0","method":"ping","id":1}\n',
                    text=True,
                    capture_output=True,
                    timeout=5,
                    env=strict_env,
                )
                assert other.returncode == 78
                assert other.stderr.strip() == "native_mcp_configured"
                assert not other.stdout

                # An invalid login-setting shape cannot authorize the
                # configured route and is redacted before stdio starts.
                with closing(sqlite3.connect(local_db, timeout=3)) as writer, writer:
                    writer.execute(
                        "INSERT INTO settings(key,value) VALUES('notebook_identity',?)",
                        ('"synthetic-invalid-identity"',),
                    )
                ambiguous = subprocess.run(
                    launcher,
                    input="",
                    text=True,
                    capture_output=True,
                    timeout=5,
                    env=strict_env,
                )
                assert ambiguous.returncode == 78
                assert ambiguous.stderr.strip() == "native_mcp_scope_changed"
                assert not ambiguous.stdout
                with closing(sqlite3.connect(local_db, timeout=3)) as writer, writer:
                    writer.execute("DELETE FROM settings WHERE key='notebook_identity'")
                _bind(local_db, False)
                recovered = await session.call_tool(TOOLS[0])
                assert recovered == status, recovered.structuredContent
                assert await session.call_tool(TOOLS[1], args) == ask
                assert await session.call_tool(TOOLS[2], topics) == goals
                assert await session.list_tools() == tools
                if not warm:
                    assert not any(sidecar.exists() for sidecar in sidecars)
                    replacement = local_home / "replacement.sqlite"
                    _init(oracle, local_home, replacement)
                    replacement.chmod(0o600)
                    os.replace(replacement, local_db)
                    stale = await session.call_tool(TOOLS[0])
                    assert stale.isError
                    assert stale.structuredContent["error"]["code"] == "native_mcp_scope_changed"
                    assert not any(sidecar.exists() for sidecar in sidecars)
        if installed:
            assert marker is not None and not marker.exists(), "native route ran compatibility shim"
            # Removing the native helper must refuse before negotiating, not
            # delegate to a working compatibility script.
            helper = candidate / "memory-rust-mcp-isolated"
            helper.unlink()
            denied = subprocess.run(
                launcher,
                input="",
                env=strict_env,
                capture_output=True,
                text=True,
                timeout=5,
            )
            assert denied.returncode == 78
            assert denied.stdout == ""
            assert "installed native local MCP command unavailable" in denied.stderr
            assert not marker.exists()
    finally:
        if conn is not None:
            conn.close()


@pytest.mark.skipif(not sys.platform.startswith("linux"), reason="Linux paired-wheel gate")
async def test_installed_configured_mcp_default_unchanged(tmp_path):
    supplied = os.getenv("AI_MEMORY_MCP_LOCAL_PAIRED_BIN")
    if not supplied:
        pytest.skip("provide the installed candidate paired wheel bin directory")
    package = Path(supplied).resolve(strict=True)
    oracle = package / "ai-memory-python"
    results = []
    for exe in (oracle, package / "ai-memory"):
        home = tmp_path / exe.name
        home.mkdir(mode=0o700)
        db = home / "configured.sqlite"
        _init(oracle, home, db)
        _bind(db, True)
        # Intentionally no native opt-in in the inherited environment.
        launch = _offline_args(exe, "--db", db, "mcp")
        params = StdioServerParameters(
            command=launch[0],
            args=launch[1:],
            env=_clean_env(home),
            cwd=home,
        )
        with (home / "mcp.stderr").open("w+", encoding="utf-8") as log:
            async with (
                asyncio.timeout(15),
                stdio_client(params, errlog=log) as streams,
                ClientSession(*streams) as session,
            ):
                init = await session.initialize()
                tools = await session.list_tools()
                status = await session.call_tool(TOOLS[0])
                ask = await session.call_tool(TOOLS[1], {"question": QUESTION})
                assert status.structuredContent["notebook"]["configured"]
                assert ask.structuredContent["error"]["code"] == "no_synced_sources"
                results.append([_mcp_semantic(value) for value in (init, tools, status, ask)])
    assert results[0] == results[1]


@pytest.mark.skipif(not sys.platform.startswith("linux"), reason="Linux raw parity gate")
async def test_mcp_native_local_raw_sdk_envelopes(tmp_path):
    binary = os.getenv("AI_MEMORY_MCP_ORDINARY_LOCAL_BIN")
    oracle = os.getenv("AI_MEMORY_MCP_ORACLE")
    if not binary or not oracle:
        pytest.skip("provide the native local helper and pinned Python SDK command")
    hello = {
        "protocolVersion": "2025-11-25",
        "capabilities": {},
        "clientInfo": {"name": "Synthetic fixture", "version": "1"},
    }
    huge = 10**350
    paged = {
        "cursor": "SYNTHETIC_CURSOR Монгол 🐧",
        "_meta": {"progressToken": huge},
        "task": {"ttl": 2**100},
    }
    requests = [
        {"id": 0, "method": "ping", "params": None},
        {"id": "early-list", "method": "tools/list"},
        {"id": 1, "method": "initialize", "params": hello},
        {"method": "notifications/initialized"},
        {"method": "notifications/cancelled", "params": {"requestId": "absent"}},
        {"id": "ordinary unicode · id", "method": "tools/list", "params": paged},
        {"id": huge, "method": "tools/list", "params": {"cursor": None}},
        {
            "id": -huge,
            "method": "tools/call",
            "params": {"name": "memory_status", "arguments": None},
        },
        {
            "id": 5,
            "method": "tools/call",
            "params": {"name": "memory_ask", "arguments": {"question": []}, **paged},
        },
        {"id": 6, "method": "tools/call", "params": {"name": "unknown", "arguments": {}}},
        {"id": 7, "method": "tools/call", "params": {"name": "memory_status", "arguments": []}},
        {"id": 8, "method": "resources/list", "params": {}},
        {"id": 9, "method": "tools/list", "params": {"cursor": 8}},
        {"id": 10, "method": "ping", "params": {"_meta": {"progressToken": 12.0}}},
        {"id": 11, "method": "tools/list", "params": {"_meta": {"progressToken": 1.25}}},
        {"id": 12, "method": "tools/list", "params": None},
        {"id": 13, "method": "initialize", "params": {**hello, "protocolVersion": "2025-06-18"}},
        {"id": 14, "method": "prompts/list", "params": paged},
        {"id": 15, "method": "prompts/list", "params": {"cursor": False}},
        {"id": 16, "method": "ping"},
    ]
    all_frames = []
    paired = os.getenv("AI_MEMORY_MCP_LOCAL_PAIRED_BIN")
    modes = ("oracle", "helper", "installed") if paired else ("oracle", "helper")
    for mode in modes:
        home = tmp_path / f"raw-{mode}"
        home.mkdir(mode=0o700)
        db = home / "archive.sqlite"
        _init(oracle, home, db)
        db.chmod(0o600)
        env = _clean_env(home)
        if mode == "installed":
            env["AI_MEMORY_MCP_LOCAL_CANDIDATE"] = "1"
            cmd = _offline_args(Path(paired).resolve() / "ai-memory", "--db", db, "mcp")
        elif mode == "helper":
            cmd = _offline_args(binary, "--ordinary-local-v1", db)
        else:
            cmd = _offline_args(oracle, "--db", db, "mcp")
        process = await asyncio.create_subprocess_exec(
            *cmd,
            stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
            env=env,
        )
        frames = []
        try:
            async with asyncio.timeout(15):
                for request in requests:
                    packet = json.dumps({"jsonrpc": "2.0", **request}) + "\n"
                    process.stdin.write(packet.encode())
                    await process.stdin.drain()
                    if "id" not in request:
                        continue
                    reply = json.loads(await process.stdout.readline())
                    assert reply["id"] == request["id"]
                    result = reply.get("result", {})
                    for block in result.get("content", ()):
                        if block.get("type") == "text":
                            block["text"] = json.loads(block["text"])
                    frames.append(reply)
                process.stdin.close()
                tail, stderr = await process.communicate()
                assert not tail and process.returncode == 0
                assert b"SYNTHETIC_CURSOR" not in stderr
        finally:
            if process.returncode is None:
                process.kill()
                await process.wait()
        all_frames.append(frames)
    assert all(frames == all_frames[0] for frames in all_frames[1:])


@pytest.mark.skipif(not sys.platform.startswith("linux"), reason="Linux paired-wheel gate")
async def test_installed_configured_mcp_refuses_exact_stale_citation(tmp_path):
    import runpy

    supplied = os.getenv("AI_MEMORY_MCP_LOCAL_PAIRED_BIN")
    if not supplied:
        pytest.skip("provide the installed candidate paired wheel bin directory")
    exe = Path(supplied).resolve(strict=True) / "ai-memory"
    fixture = (
        Path(__file__).resolve().parents[1] / "rust-core" / "tests"
        / "fixtures" / "mcp_configured_exact_citation_stdio.py"
    )
    seed = runpy.run_path(str(fixture))["seed"]
    tmp_path.chmod(0o700)
    with closing(seed(exe, tmp_path, "current")) as archive_fixture:
        archive, storage, _ = next(archive_fixture)
        storage.chmod(0o600)
        with closing(sqlite3.connect(archive)) as db, db:
            db.execute("INSERT INTO settings VALUES('storage_path',?)", (json.dumps(str(storage)),))
        launch = _offline_args(exe, "--db", archive, "mcp")
        params = StdioServerParameters(
            command=launch[0], args=launch[1:], env=_clean_env(tmp_path), cwd=tmp_path,
        )
        with (tmp_path / "mcp.stderr").open("w+", encoding="utf-8") as log:
            async with (
                asyncio.timeout(15),
                stdio_client(params, errlog=log) as streams,
                ClientSession(*streams) as session,
            ):
                await session.initialize()
                assert set(tool.name for tool in (await session.list_tools()).tools) == set(TOOLS)
                with closing(sqlite3.connect(archive)) as db, db:
                    db.execute("UPDATE segments SET revision=2")
                result = await session.call_tool("memory_ask", {"question": QUESTION})
                assert result.isError
                assert result.structuredContent["error"]["code"] == "unverified_sources"
                assert set(result.structuredContent) == {"error"}
                assert json.loads(result.content[0].text) == result.structuredContent
