"""Native MCP status over protected WAL files, without any account or provider."""

import asyncio
import json
import os
import shutil
import subprocess
import sys

import pytest
import test_rust_mcp_protocol_replay as protocol
from test_store import conversation

from ai_memory.store import Store

_PRIVATE = "PRIVATE_LIVE_MCP_WAL_MARKER"


@pytest.fixture
def native():
    binary = os.environ.get("AI_MEMORY_RUST_MCP_TEST_BIN")
    if not binary:
        pytest.skip("Set AI_MEMORY_RUST_MCP_TEST_BIN to run native stdio")
    if sys.platform != "linux" or os.geteuid() == 0:
        pytest.skip("Protected live status requires unprivileged Linux")
    return binary


@pytest.fixture
def wal(tmp_path):
    folder = tmp_path / "private"
    folder.mkdir(mode=0o700)
    path = folder / f"{_PRIVATE}.sqlite"
    with Store(path) as owner:
        packet = conversation(title=_PRIVATE, account=_PRIVATE)
        packet["messages"][0]["text"] = _PRIVATE
        owner.ingest(packet)
        files = [
            path,
            path.with_name(path.name + "-wal"),
            path.with_name(path.name + "-shm"),
        ]
        try:
            for file in files:
                file.chmod(0o400)
            folder.chmod(0o500)
            yield owner, path, files
        finally:
            folder.chmod(0o700)
            for file in files:
                file.chmod(0o600)


async def test_protected_live_mcp_uses_committed_wal_snapshot_per_call(native, wal):
    owner, path, files = wal
    expected = owner.status()
    before = {file: (file.stat().st_mode, file.stat().st_ino) for file in files}
    persistent = files[:2]  # SQLite may update in-place SHM read marks, not DB/WAL.
    initial_content = [file.read_bytes() for file in persistent]
    proc = await asyncio.create_subprocess_exec(
        native,
        "--protected-live-status",
        str(path),
        stdin=asyncio.subprocess.PIPE,
        stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.PIPE,
    )

    async def exchange(frame):
        proc.stdin.write((json.dumps(frame) + "\n").encode())
        await proc.stdin.drain()
        if "id" in frame:
            raw = await proc.stdout.readline()
            assert raw, (await proc.stderr.read()).decode()
            assert _PRIVATE.encode() not in raw
            answer = json.loads(raw)
            assert answer["id"] == frame["id"]
            return answer["result"]
        return None

    def status(answer, count):
        result = answer["structuredContent"]
        assert answer["isError"] is False
        assert json.loads(answer["content"][0]["text"]) == result
        assert result["messages"] == count
        assert result["notebook"] == {"configured": False, "connected": False}
        assert result["next_actions"][0] == "Configure the notebook with ai-memory init."
        return result

    try:
        async with asyncio.timeout(15):
            initialize, initialized, tools, call, _ = protocol._call("2025-06-18")
            assert (await exchange(initialize))["protocolVersion"] == "2025-06-18"
            await exchange(initialized)
            listed = (await exchange(tools))["tools"]
            assert [tool["name"] for tool in listed] == [
                "memory_status",
                "memory_ask",
                "memory_ask_all_goals_requirements",
            ]
            first = status(await exchange(call), 1)
            assert {key: first[key] for key in expected} == expected
            assert [file.read_bytes() for file in persistent] == initial_content

            owner.connection.execute("BEGIN IMMEDIATE")
            owner.connection.execute(
                "INSERT INTO messages "
                "(id,conversation_id,native_id,sequence,role,kind,text,content_hash) "
                "SELECT 'second',conversation_id,'second',99,role,kind,?,content_hash "
                "FROM messages LIMIT 1",
                (_PRIVATE,),
            )
            assert status(await exchange({**call, "id": 4}), 1) == first
            owner.connection.commit()
            assert status(await exchange({**call, "id": 5}), 2) != first

            committed = [file.read_bytes() for file in persistent]
            owner.connection.execute(
                "INSERT INTO settings(key,value) VALUES('notebook_id',?)",
                (json.dumps(_PRIVATE),),
            )
            owner.connection.commit()
            unavailable = await exchange({**call, "id": 6})
            assert unavailable["isError"] is True
            assert unavailable["structuredContent"] == {
                "error": {
                    "code": "local_status_unavailable",
                    "message": "Protected local status is unavailable.",
                }
            }
            _, _, _, _, ask = protocol._call("2025-06-18")
            assert (
                await exchange(
                    {
                        **ask,
                        "id": 20,
                        "params": {
                            "name": "memory_ask",
                            "arguments": {"question": _PRIVATE},
                        },
                    }
                )
                == unavailable
            )
            assert (
                await exchange(
                    {
                        **ask,
                        "id": 21,
                        "params": {
                            "name": "memory_ask_all_goals_requirements",
                            "arguments": {"topic": _PRIVATE},
                        },
                    }
                )
                == unavailable
            )

            owner.connection.execute("DELETE FROM settings WHERE key='notebook_id'")
            owner.connection.commit()
            assert status(await exchange({**call, "id": 7}), 2)["messages"] == 2
            assert persistent[0].read_bytes() == committed[0]

            # Rotate in a byte-for-byte equivalent inode. Valid format and
            # permissions alone must not authorize a different archive mid-session.
            previous = path.with_suffix(".kept")
            path.parent.chmod(0o700)
            path.rename(previous)
            try:
                shutil.copyfile(previous, path)
                path.chmod(0o400)
                path.parent.chmod(0o500)
                substituted = await exchange({**call, "id": 8})
                assert substituted == unavailable
            finally:
                path.parent.chmod(0o700)
                previous.replace(path)
                path.parent.chmod(0o500)

            proc.stdin.close()
            tail, diagnostics = await proc.communicate()
            assert proc.returncode == 0
            assert not tail and not diagnostics
    finally:
        if proc.returncode is None:
            proc.kill()
            await proc.wait()
    assert {file: (file.stat().st_mode, file.stat().st_ino) for file in files} == before
    assert not path.with_name(path.name + "-journal").exists()


def test_protected_live_mcp_rejects_writable_files_before_stdio(native, wal):
    _, path, files = wal
    files[1].chmod(0o600)
    proc = subprocess.run(
        [native, "--protected-live-status", str(path)],
        input=b"",
        capture_output=True,
        timeout=5,
        check=False,
    )
    assert proc.returncode == 1
    assert not proc.stdout
    assert proc.stderr == b"local_status_unavailable\n"
