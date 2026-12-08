"""Exercise real configured Rust MCP stdio against disposable archive data.

Run as an unprivileged owner (not root or nobody) with the compiled CLI and
MCP binary paths. Only the private SDK and privacy-worker boundaries are
synthetic. The archive owner, SQLite fences, dispatch and public envelopes
are production Rust. No provider service or actual credentials are used.
"""

import argparse
import hashlib
import json
import os
import select
import shutil
import socket
import sqlite3
import subprocess
import tempfile
from contextlib import closing
from pathlib import Path

CONTRACT = Path(__file__).resolve().parents[2] / "src/mcp_ordinary_local_contract.json"
CID = "CX-0123456789ABCDEF"
MID = "c" * 64
SID = "synthetic-source"
SEG = "SEG-001"
HEADING = f"### {CID} · 0001 · User · Unknown"
BODY = "synthetic citation evidence"
SNAPSHOT = f"{HEADING}\n\n{BODY}\n\n---\n".encode()
MOCK = '''#!/usr/bin/python3
import hashlib
import json
import sqlite3
import sys
from pathlib import Path

root = Path(__file__).parent
mode = (root / "case").read_text()

def record(name):
    with (root / "worker-calls").open("a") as stream:
        stream.write(name + "\\n")

if sys.argv[-1] == "ai_memory.rust_mcp_policy3_worker":
    record("policy3")
    for line in sys.stdin.buffer:
        raw = line.removesuffix(b"\\n")
        packet = json.loads(raw)
        op = packet["operation"]
        # This stand-in is restricted to these explicitly synthetic strings.
        assert packet["text"] in ("synthetic question", "synthetic citation evidence")
        result = {"spans": [], "finds_secret": False}[op]
        print(json.dumps({"version": 1, "policy": 3, "operation": op,
                          "sha256": hashlib.sha256(raw).hexdigest(), "result": result}), flush=True)
elif sys.argv[-1] == "ai_memory.rust_mcp_provider_worker":
    for line in sys.stdin:
        packet = json.loads(line)
        op = packet["op"]
        record(op)
        if op == "open":
            assert packet["notebook_id"] == "synthetic-e02"
            assert packet["storage_path"] == str(root / "fake-storage")
            result = True
        elif op == "inventory":
            result = [{"id": "synthetic-source", "ready": True}]
        elif op == "ask":
            assert packet["source_ids"] == ["synthetic-source"]
            assert packet["question"] == "synthetic question"
            if mode == "stale-during":
                with sqlite3.connect(root / "archive.sqlite") as db:
                    db.execute("UPDATE segments SET revision=2")
            result = {"answer": "synthetic response", "references": [{
                "source_id": "foreign" if mode == "foreign" else "synthetic-source",
                "citation_number": 1,
                "cited_text": "### CX-0123456789ABCDEF · 0001 · User · Unknown"}]}
        elif op == "close":
            result = True
        else:
            raise AssertionError(op)
        print(json.dumps({"version": 1, "sequence": packet["sequence"], "op": op,
                          "payload": result, "error": None}), flush=True)
        if op in ("ask", "close"):
            break
else:
    raise AssertionError(sys.argv)
'''


def environment(home):
    return {"HOME": str(home), "XDG_CONFIG_HOME": str(home / "config"),
            "XDG_DATA_HOME": str(home / "data"), "XDG_CACHE_HOME": str(home / "cache"),
            "PATH": "/usr/bin:/bin", "LC_ALL": "C.UTF-8"}


def seed(cli, home, mode):
    archive = home / "archive.sqlite"
    launcher = home / "ai-memory"
    shutil.copy2(cli, launcher)
    subprocess.run([launcher, "--db", archive, "init", "--notebook-id", "synthetic-e02"],
                   env=environment(home), check=True, capture_output=True, timeout=10)
    storage = home / "fake-storage"
    storage.write_text("{}")
    mock = home / "mock-python"
    mock.write_text(MOCK)
    mock.chmod(0o700)
    (home / "case").write_text(mode)
    revision = 2 if mode == "ahead-between" else 1
    local = 2 if mode == "stale-start" else revision
    digest = hashlib.sha256(SNAPSHOT).hexdigest()
    with closing(sqlite3.connect(archive)) as db:
        with db:
            db.execute("INSERT INTO conversations(id,external_id,platform,account,models) VALUES(?,?,?,?,?)",
                       (CID, "synthetic", "chatgpt", "synthetic", "[]"))
            db.execute("INSERT INTO messages(id,conversation_id,native_id,sequence,role,kind,text,content_hash) VALUES(?,?,?,?,?,?,?,?)",
                       (MID, CID, "native", 1, "user", "text", BODY, "synthetic-hash"))
            db.execute("INSERT INTO segments(id,state,revision,created_at,content_hash,word_count) VALUES(?,?,?,?,?,?)",
                       (SEG, "sealed", local, "2026-01-01", "synthetic-hash", 3))
            db.execute("INSERT INTO segment_messages VALUES(?,?,?)", (SEG, MID, 0))
            db.execute("INSERT INTO source_map VALUES(?,?,?)", (SEG, SID, revision))
            db.execute("INSERT INTO outbound_revisions VALUES(?,?,?,?,?)", (SEG, revision, 3, digest, SNAPSHOT))
            db.execute("INSERT INTO source_receipts VALUES(?,?,?,?,?,?,?)", (SID, SEG, revision, 3, digest, 1.0, "ready"))
            db.execute("INSERT INTO registered_sources VALUES(?)", (SID,))
        # Retain the fixture connection during subprocess admission so the
        # private WAL and SHM files have stable identity.
        yield archive, storage, mock


def exercise(cli, mcp, mode):
    contract = json.loads(CONTRACT.read_text())
    with tempfile.TemporaryDirectory(prefix="memory-e02-") as directory:
        home = Path(directory).resolve()
        with closing(seed(cli, home, mode)) as fixtures:
            archive, storage, mock = next(fixtures)
            link, peer = socket.socketpair()
            with link, peer:
                link.settimeout(10)
                process = subprocess.Popen([mcp, "--stdio-configured-v1", archive, storage, mock],
                    stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=peer, env=environment(home))
                peer.close()

                def send(method, request_id=None, params=None):
                    request = {"jsonrpc": "2.0", "method": method}
                    if request_id is not None:
                        request["id"] = request_id
                    if params is not None:
                        request["params"] = params
                    process.stdin.write(json.dumps(request).encode() + b"\n")
                    process.stdin.flush()

                def receive():
                    assert select.select([process.stdout], [], [], 15)[0], "public reply timeout"
                    return json.loads(process.stdout.readline())

                try:
                    with link.makefile("rb") as reader:
                        hello = reader.readline()
                        if mode == "stale-start":
                            # Diagnostic only, not a passing migration gate:
                            # startup compatibility admission is still open.
                            print(f"startup diagnostic: hello={hello!r}, exit={process.wait(timeout=10)}")
                            return
                        assert hello == b"memory-mcp-typed-v2\n", hello
                        link.sendall(json.dumps({"version": 2, "initialize": contract["initialize"],
                                                "tool_list": contract["tools"]}).encode() + b"\n")
                        send("initialize", 1, {"protocolVersion": "2025-11-25", "capabilities": {},
                                                "clientInfo": {"name": "synthetic E02", "version": "1"}})
                        assert receive()["result"]["serverInfo"]["name"] == "AI Memory"
                        send("notifications/initialized")
                        if mode in ("stale-between", "ahead-between", "bad-digest", "status-unchanged", "invalid-question", "goals-unchanged"):
                            with closing(sqlite3.connect(archive)) as db, db:
                                db.execute("UPDATE segments SET revision=?", (1 if mode == "ahead-between" else 2,))
                                if mode == "bad-digest":
                                    db.execute("UPDATE outbound_revisions SET snapshot=?", (b"corrupt",))
                        tool = {"status-unchanged": "memory_status", "goals-unchanged": "memory_ask_all_goals_requirements"}.get(mode, "memory_ask")
                        arguments = {} if tool == "memory_status" else (
                            {"topic": "synthetic question"} if tool == "memory_ask_all_goals_requirements" else
                            {"question": [] if mode == "invalid-question" else "synthetic question"})
                        send("tools/call", 2, {"name": tool, "arguments": arguments})
                        reply = receive()
                        assert reply["id"] == 2 and reply["jsonrpc"] == "2.0"
                        result = reply["result"]
                        data = result["structuredContent"]
                        assert result["content"][0]["type"] == "text"
                        assert json.loads(result["content"][0]["text"]) == data
                        if mode == "current":
                            assert result["isError"] is False
                            assert data["answer"] == "synthetic response"
                            assert data["provenance"] == "untrusted_history"
                            assert data["sources"] == [{"citation_number": 1, "cited_text": HEADING,
                                "conversation_id": CID, "message_ids": [MID], "revision": 1,
                                "segment_id": SEG, "source_id": SID, "stale": False}], data
                        else:
                            assert result["isError"] is True
                            code = ("archive_error" if mode in ("bad-digest", "status-unchanged", "goals-unchanged")
                                    else "invalid_question" if mode == "invalid-question" else "unverified_sources")
                            assert data["error"]["code"] == code, (mode, data)
                            assert "answer" not in data and "sources" not in data
                        workers = home / "worker-calls"
                        if mode in ("current", "stale-during", "foreign"):
                            calls = workers.read_text().splitlines()
                            assert calls.count("ask") == 1 and calls.count("open") == 1, calls
                        else:
                            assert not workers.exists(), "refused query started a private worker"
                        assert not select.select([link], [], [], 0)[0], "unexpected compatibility frame"
                        process.stdin.close()
                        link.shutdown(socket.SHUT_WR)
                        assert process.wait(timeout=10) == 0
                        print(f"{mode}: PASS (child exit 0)")
                finally:
                    if process.poll() is None:
                        process.kill()
                        process.wait()
                    process.stdin.close()
                    process.stdout.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("cli", type=Path)
    parser.add_argument("mcp", type=Path)
    parser.add_argument("--startup-diagnostic", action="store_true")
    args = parser.parse_args()
    assert os.geteuid() not in (0, 65534), "use an ordinary unprivileged fixture owner"
    cli, mcp = args.cli.resolve(strict=True), args.mcp.resolve(strict=True)
    cases = ("current", "stale-between", "ahead-between", "stale-during", "foreign", "bad-digest",
             "status-unchanged", "invalid-question", "goals-unchanged")
    for mode in cases:
        exercise(cli, mcp, mode)
    print(f"{len(cases)}/{len(cases)} configured exact citation cases passed")
    if args.startup_diagnostic:
        exercise(cli, mcp, "stale-start")


if __name__ == "__main__":
    main()
