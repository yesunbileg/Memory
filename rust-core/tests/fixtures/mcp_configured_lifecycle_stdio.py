"""Real configured Rust stdio: exact typed cancellation and mid-ask rebind.

Uses E02's synthetic archive and mock private SDK/privacy worker only.
Run as the ordinary unprivileged fixture owner, with CLI and MCP binaries.
"""
import argparse
import json
import os
import select
import socket
import sqlite3
import subprocess
import tempfile
import time
from contextlib import closing
from pathlib import Path

import mcp_configured_exact_citation_stdio as fixture

NUMBER = 1234567890123456789012345678901234567890
ASK = {"name": "memory_ask", "arguments": {"question": "synthetic question"}}


def wait_for(path):
    deadline = time.monotonic() + 15
    while not path.exists():
        assert time.monotonic() < deadline, f"mock did not reach {path.name}"
        time.sleep(0.01)


def exercise(cli, mcp, mode):
    contract = json.loads(fixture.CONTRACT.read_text())
    with tempfile.TemporaryDirectory(prefix="memory-e03-") as directory:
        home = Path(directory).resolve()
        with closing(fixture.seed(cli, home, "current")) as seed:
            archive, storage, mock = next(seed)
            # Gate the real ask exchange, not a sleep-based guess about when
            # the worker started. Cancellation may kill the gated child.
            gate = '''            if not (root / "release").exists():
                (root / "ask-entered").touch()
                import time
                deadline = time.monotonic() + 20
                while not (root / "release").exists():
                    assert time.monotonic() < deadline
                    time.sleep(0.01)
'''
            assert fixture.MOCK.count('            if mode == "stale-during":') == 1
            mock.write_text(fixture.MOCK.replace('            if mode == "stale-during":', gate + '            if mode == "stale-during":'))
            link, peer = socket.socketpair()
            with link, peer:
                link.settimeout(15)
                process = subprocess.Popen([mcp, "--stdio-configured-v1", archive, storage, mock],
                    stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=peer,
                    env=fixture.environment(home), bufsize=0)
                peer.close()

                def send(method, request_id=None, params=None):
                    packet = {"jsonrpc": "2.0", "method": method}
                    if request_id is not None:
                        packet["id"] = request_id
                    if params is not None:
                        packet["params"] = params
                    process.stdin.write(json.dumps(packet).encode() + b"\n")
                    process.stdin.flush()

                def receive():
                    assert select.select([process.stdout], [], [], 15)[0], "public reply timeout"
                    line = process.stdout.readline()
                    assert line, "unexpected EOF"
                    return json.loads(line)

                def ping(request_id):
                    send("ping", request_id)
                    assert receive() == {"jsonrpc": "2.0", "id": request_id, "result": {}}

                try:
                    with link.makefile("rb") as reader:
                        assert reader.readline() == b"memory-mcp-typed-v2\n"
                        link.sendall(json.dumps({"version": 2, "initialize": contract["initialize"],
                                                "tool_list": contract["tools"]}).encode() + b"\n")
                        send("initialize", 1, {"protocolVersion": "2025-11-25", "capabilities": {},
                            "clientInfo": {"name": "synthetic E03", "version": "1"}})
                        assert receive()["id"] == 1
                        send("notifications/initialized")
                        send("tools/call", NUMBER, ASK)
                        wait_for(home / "ask-entered")
                        # Equal decimal spelling is a distinct string ID.
                        send("notifications/cancelled", params={"requestId": str(NUMBER)})
                        ping(str(NUMBER))
                        if mode == "cancel":
                            send("notifications/cancelled", params={"requestId": NUMBER})
                            reply = receive()
                            assert reply == {"jsonrpc": "2.0", "id": NUMBER,
                                "error": {"code": 0, "message": "Request cancelled"}}, reply
                            (home / "release").touch()
                        else:
                            with closing(sqlite3.connect(archive)) as db:
                                with db:
                                    db.execute("UPDATE settings SET value=? WHERE key='notebook_id'", (json.dumps("synthetic-rebound"),))
                                if mode == "rebind-aba":
                                    with db:
                                        db.execute("UPDATE settings SET value=? WHERE key='notebook_id'", (json.dumps("synthetic-e02"),))
                            (home / "release").touch()
                            reply = receive()
                            assert reply["id"] == NUMBER and type(reply["id"]) is int, reply
                            result = reply["result"]
                            assert result["isError"] is True, result
                            data = result["structuredContent"]
                            assert data["error"]["code"] == "unverified_sources", data
                            assert "answer" not in data and "sources" not in data, data
                            assert "synthetic response" not in json.dumps(reply)
                        # No replay of the old request or late duplicate; a
                        # new distinct string ID must remain usable.
                        ping(str(NUMBER))
                        assert not select.select([process.stdout, link], [], [], 0.2)[0], "late public/private frame"
                        calls = (home / "worker-calls").read_text().splitlines()
                        assert calls.count("ask") == 1 and calls.count("open") == 1, calls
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
    args = parser.parse_args()
    assert os.geteuid() not in (0, 65534)
    for mode in ("cancel", "rebind", "rebind-aba"):
        exercise(args.cli.resolve(strict=True), args.mcp.resolve(strict=True), mode)
    print("3/3 configured MCP lifecycle cases passed")


if __name__ == "__main__":
    main()
