"""Offline wire regression for configured native logging refusal.

Run as an unprivileged user with the built memory-rust-cli and memory-rust-mcp
paths. The private bootstrap/classifier is synthetic; the public JSON-RPC
client talks to the actual Rust subprocess. No SDK or provider is contacted.
"""

import argparse
import json
import os
import select
import shutil
import socket
import subprocess
import sys
import tempfile
from pathlib import Path

CONTRACT = Path(__file__).resolve().parents[2] / "src/mcp_ordinary_local_contract.json"
TOOLS = ["memory_status", "memory_ask", "memory_ask_all_goals_requirements"]


def env(home):
    return {
        "HOME": str(home),
        "XDG_CONFIG_HOME": str(home / "config"),
        "XDG_DATA_HOME": str(home / "data"),
        "XDG_CACHE_HOME": str(home / "cache"),
        "PATH": "/usr/bin:/bin",
        "LC_ALL": "C.UTF-8",
    }


def exercise(binary, archive, *, certified, capability, params, native, valid):
    contract = json.loads(CONTRACT.read_text())
    if capability:
        contract["initialize"]["capabilities"]["logging"] = {}
    home = archive.parent
    link, peer = socket.socketpair()
    with link, peer:
        link.settimeout(5)
        process = subprocess.Popen(
            [binary, "--stdio-configured-v1", archive,
             home / "absent-storage.json", sys.executable],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=peer,
            env=env(home),
        )
        peer.close()
        reader = link.makefile("rb")

        def send(method, id_=None, params=None):
            request = {"jsonrpc": "2.0", "method": method}
            if id_ is not None:
                request["id"] = id_
            if params is not None:
                request["params"] = params
            process.stdin.write(json.dumps(request).encode() + b"\n")
            process.stdin.flush()

        def reply():
            assert select.select([process.stdout], [], [], 5)[0], "public reply timeout"
            return json.loads(process.stdout.readline())

        try:
            assert reader.readline() == b"memory-mcp-typed-v2\n"
            boot = {"version": 2, "initialize": contract["initialize"],
                    "tool_list": contract["tools"], "native_logging_set_level": certified}
            link.sendall(json.dumps(boot).encode() + b"\n")
            send("initialize", 1, {"protocolVersion": "2025-11-25", "capabilities": {},
                                   "clientInfo": {"name": "synthetic E01", "version": "1"}})
            assert reply()["result"]["serverInfo"]["name"] == "AI Memory"
            send("notifications/initialized")
            send("tools/list", 2, {})
            assert [tool["name"] for tool in reply()["result"]["tools"]] == TOOLS
            send("logging/setLevel", 3, params)
            ready = select.select([link, process.stdout], [], [], 5)[0]
            assert ready, "no route response"
            if native:
                assert link not in ready, "certified request leaked to compatibility classifier"
            else:
                assert link in ready, "uncertified shape bypassed compatibility classifier"
                packet = json.loads(reader.readline())
                assert packet == {"op": "classify", "token": packet["token"],
                                  "method": "logging/setLevel", "params": params}
                link.sendall(json.dumps({"token": packet["token"],
                                         "valid_request": valid}).encode() + b"\n")
            response = reply()
            assert response["id"] == 3 and response["jsonrpc"] == "2.0"
            assert response["error"]["code"] == (-32601 if valid else -32602)
            if valid:
                assert response["error"] == {"code": -32601, "message": "Method not found"}
            # Invalid application input must stay Rust-owned and preserve the
            # normal CallToolResult, without starting any provider process.
            send("tools/call", 4, {"name": "memory_ask", "arguments": {"question": []}})
            result = reply()["result"]
            assert result["isError"] is True
            assert result["structuredContent"]["error"]["code"] == "invalid_question"
            assert result["content"][0]["type"] == "text"
            assert json.loads(result["content"][0]["text"]) == result["structuredContent"]
            assert not select.select([link], [], [], 0)[0], "unexpected private frame"
            process.stdin.close()
            link.shutdown(socket.SHUT_WR)
            assert process.wait(timeout=5) == 0
        finally:
            if process.poll() is None:
                process.kill()
                process.wait()
            reader.close()
            process.stdout.close()
            process.stdin.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("cli", type=Path)
    parser.add_argument("mcp", type=Path)
    args = parser.parse_args()
    assert os.geteuid() != 0, "run under an unprivileged synthetic fixture owner"
    binary = args.mcp.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="memory-e01-") as temp:
        home = Path(temp).resolve()
        launcher = home / "ai-memory"
        shutil.copy2(args.cli.resolve(strict=True), launcher)
        archive = home / "archive.sqlite"
        subprocess.run([launcher, "--db", archive, "init", "--notebook-id", "synthetic-e01"],
                       env=env(home), check=True, capture_output=True, timeout=5)
        cases = [
            (True, False, {"level": "warning"}, True, True),
            (False, False, {"level": "warning"}, False, True),
            (True, True, {"level": "warning"}, False, True),
            (True, False, {"level": 7}, False, False),
        ]
        for certified, capability, params, native, valid in cases:
            exercise(binary, archive, certified=certified, capability=capability,
                     params=params, native=native, valid=valid)
        print(f"{len(cases)}/{len(cases)} configured stdio cases passed")


if __name__ == "__main__":
    main()
