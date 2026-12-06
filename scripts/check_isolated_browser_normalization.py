"""Synthetic Rust browser normalization/race check for a disposable Linux guest."""

import argparse
import errno
import json
import os
import sqlite3
import stat
import struct
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from pathlib import Path

from check_isolated_writer_dual_uid import (
    CLIENT_UID,
    INSTANCE,
    SERVICE_UID,
    credential,
    provision,
    rows,
)


def packet(adapter, direct_api=False):
    if adapter == "claude-web" and direct_api:
        ident = "663af94a-3cc4-4975-a054-0c6a8a4764c6"
        org = "Synthetic-Verified-Claude-Org"
        return {
            "adapter": adapter,
            "source": adapter,
            "archive_instance_id": INSTANCE,
            "conversations": [
                {
                    "externalId": ident,
                    "title": "Synthetic normal Claude API text",
                    "provider": "anthropic",
                    "createdAt": 1700000000123,
                    "updatedAt": 1700000050456,
                    "model": "header-model",
                    "metadata": {
                        "orgId": org,
                        "capturePrincipal": ["Synthetic-Claude-User", org],
                        "url": f"https://claude.ai/chat/{ident}",
                    },
                    "messages": [
                        {
                            "role": "user",
                            "content": "Visible Claude question",
                            "createdAt": None,
                            "model": None,
                            "metadata": {"id": "claude-stable-user"},
                            "parts": [
                                {"id": "p-1", "type": "text", "text": "Visible "},
                                {"id": "p-2", "type": "text", "text": "Claude question"},
                            ],
                        },
                        {
                            "role": "assistant",
                            "content": "Visible Claude answer 🦀",
                            "createdAt": 1700000000456,
                            "model": "visible-model",
                            "metadata": {"id": "claude-stable-assistant"},
                            "parts": [
                                {"id": "p-3", "type": "text", "text": "Visible Claude "},
                                {"id": "p-4", "type": "text", "text": "answer 🦀"},
                            ],
                        },
                    ],
                }
            ],
        }
    if adapter == "chatgpt-web" and direct_api:
        ident = "025e805a-1453-4382-ada9-61fd10b895c9"
        account = "Synthetic-Verified-Account"
        return {
            "adapter": adapter,
            "source": adapter,
            "archive_instance_id": INSTANCE,
            "conversations": [
                {
                    "externalId": ident,
                    "title": "Synthetic visible captured text",
                    "provider": "openai",
                    "createdAt": 1700000000000,
                    "updatedAt": 1700000050000,
                    "model": "model-a",
                    "metadata": {
                        "accountId": account,
                        "capturePrincipal": ["Synthetic-Principal", account],
                        "url": f"https://chatgpt.com/c/{ident}",
                    },
                    "messages": [
                        {
                            "role": "user",
                            "content": "Visible question",
                            "createdAt": 1700000000000,
                            "model": None,
                            "metadata": {"id": "stable-user"},
                            "parts": [{"id": "p-1", "type": "text", "text": "Visible question"}],
                        },
                        {
                            "role": "assistant",
                            "content": "Visible answer 🦀",
                            "createdAt": 1700000000024,
                            "model": "model-a",
                            "metadata": {"id": "stable-assistant"},
                            "parts": [
                                {"id": "p-2", "type": "text", "text": "Visible answer "},
                                {"id": "p-3", "type": "text", "text": "🦀"},
                            ],
                        },
                    ],
                }
            ],
        }
    if adapter == "dot-web":
        room = "a" * 64 + "~" + "b" * 32
        return {
            "adapter": adapter,
            "source": adapter,
            "archive_instance_id": INSTANCE,
            "conversations": [
                {
                    "provider": "openai",
                    "externalId": "dot:" + room,
                    "metadata": {
                        "accountId": "SyntheticDotAccount",
                        "capturePrincipal": ["SyntheticDotPrincipal", "SyntheticDotAccount"],
                        "url": "https://chatgpt.com/dots/" + room,
                    },
                    "messages": [
                        {
                            "role": "assistant",
                            "content": "Synthetic visible Dot message",
                            "createdAt": 1700000000123,
                            "updatedAt": 1700000000456,
                            "model": None,
                            "metadata": {"id": "synthetic~visible-source-id"},
                        }
                    ],
                }
            ],
        }
    raw_account = "SyntheticAccount"
    account_key = "accountId" if adapter == "chatgpt-web" else "orgId"
    return {
        "adapter": adapter,
        "source": adapter,
        "archive_instance_id": INSTANCE,
        "conversations": [
            {
                "externalId": f"stable-{adapter}",
                "title": "Synthetic Монгол",
                "metadata": {
                    account_key: raw_account,
                    "capturePrincipal": ["SyntheticPrincipal", raw_account],
                    "url": "https://example.test/synthetic",
                },
                "messages": [
                    {
                        "role": "user",
                        "clientId": "browser-stable-1",
                        "content": "not selected when parts present",
                        "createdAt": 1700000000123,
                        "parts": [
                            {"type": "text", "text": "Visible 🦀"},
                            {"type": "thinking", "text": "PRIVATE_IGNORED_A"},
                            {"type": "text", "text": " transcript."},
                        ],
                    },
                    {
                        "role": "assistant",
                        "metadata": {"id": "browser-stable-2"},
                        "parts": [
                            {"type": "thinking", "visibility": "ui", "text": "Visible summary"},
                            {"type": "text", "text": "Visible result"},
                        ],
                    },
                    {
                        "role": "assistant",
                        "metadata": {"channel": "analysis"},
                        "content": "PRIVATE_IGNORED_B",
                    },
                ],
            },
        ],
    }


def capture_child(socket, home, db, adapters, direct_providers):
    from ai_memory.native import register_isolated

    assert os.geteuid() == CLIENT_UID
    for flags in (os.O_RDONLY, os.O_RDWR):
        try:
            fd = os.open(db, flags)
        except OSError as error:
            assert error.errno in (errno.EACCES, errno.EPERM)
        else:
            os.close(fd)
            raise AssertionError("isolated browser client could open archive")
    os.environ.update(HOME=str(home), XDG_CONFIG_HOME=str(home / ".config"))
    real_python = sys.executable
    trace = home / "mode.log"
    witness_python = home / "capture-child"
    witness_python.write_text(
        "#!" + real_python + "\n"
        "import os,sys\n"
        "assert sys.argv[1:3] == ['-m','ai_memory.native']\n"
        "assert sys.argv[3] == '--isolated-capture-normalized'\n"
        f"with open({str(trace)!r}, 'ab', buffering=0) as out:\n"
        "    out.write(b'normalized\\n')\n"
        f"os.execv({real_python!r}, [{real_python!r}, *sys.argv[1:]])\n"
    )
    witness_python.chmod(0o700)
    try:
        sys.executable = str(witness_python)
        install = register_isolated(
            INSTANCE, "a" * 32, "chromium", socket, SERVICE_UID, reviewed=True
        )
    finally:
        sys.executable = real_python
    assert install["native_host_stdio"] == "rust"
    descriptor = json.loads(Path(install["connection_file"]).read_bytes())
    manifest_dir = home / ".config/chromium/NativeMessagingHosts"
    manifests = [
        json.loads((manifest_dir / (name + ".json")).read_bytes())
        for name in ("org.ai_memory.connect_" + "a" * 32, descriptor["native_host"])
    ]
    assert all("--isolated-native-stdio" in Path(m["path"]).read_text() for m in manifests)

    def exchange(manifest, payload):
        body = json.dumps(payload, ensure_ascii=False).encode()
        result = subprocess.run(
            [manifest["path"], manifest["allowed_origins"][0]],
            input=struct.pack("=I", len(body)) + body,
            capture_output=True,
            check=True,
            timeout=50,
        )
        assert not result.stderr and len(result.stdout) > 4
        assert struct.unpack("=I", result.stdout[:4]) == (len(result.stdout) - 4,)
        return json.loads(result.stdout[4:])

    assert exchange(manifests[0], {"op": "discover"})["archive_instance_id"] == INSTANCE
    assert (
        exchange(manifests[1], {"op": "check", "archive_instance_id": INSTANCE})[
            "archive_instance_id"
        ]
        == INSTANCE
    )
    assert not trace.exists()
    for adapter in adapters:
        with ThreadPoolExecutor(max_workers=2) as executor:
            jobs = [
                executor.submit(
                    exchange, manifests[1], packet(adapter, adapter in direct_providers)
                )
                for _ in range(2)
            ]
            receipts = [job.result() for job in jobs]
        assert sorted(receipt.get("created") for receipt in receipts) == [0, 1], receipts
        assert sorted(receipt.get("unchanged") for receipt in receipts) == [0, 1], receipts
        assert all(
            receipt.get("updated") == 0 and receipt.get("conversations") == 1
            for receipt in receipts
        )
        print(
            f"ISOLATED_BROWSER_NORMALIZATION_RACE_PASS {adapter}: one create, one exact replay",
            flush=True,
        )
    for adapter in ("chatgpt-web", "claude-web"):
        if adapter in direct_providers and adapter in adapters:
            stale = packet(adapter, True)
            stale["conversations"][0]["updatedAt"] -= 500
            message = stale["conversations"][0]["messages"][1]
            message["content"] = "STALE EDIT MUST NOT WIN"
            message["parts"] = [
                {"id": message["parts"][0]["id"], "type": "text", "text": message["content"]}
            ]
            assert exchange(manifests[1], stale) == {"error": "requires_reconciliation"}
            assert exchange(manifests[1], packet(adapter, True)) == {
                "conversations": 1,
                "created": 0,
                "updated": 0,
                "unchanged": 1,
            }
            print(
                f"ISOLATED_BROWSER_DIRECT_STALE_PASS {adapter}: stale edit rejected, original exact replay",
                flush=True,
            )
    expected_calls = sum(0 if adapter in direct_providers else 2 for adapter in adapters)
    observed_calls = trace.read_text().splitlines() if trace.exists() else []
    assert observed_calls == ["normalized"] * expected_calls
    for adapter in adapters:
        if adapter in direct_providers:
            print(
                f"ISOLATED_BROWSER_DIRECT_PASS {adapter}: writes completed without Python child",
                flush=True,
            )


def run(binary, schema, work_parent, adapters, direct_providers):
    if (
        os.geteuid() != 0
        or sys.platform != "linux"
        or not all(p.is_absolute() for p in (binary, schema, work_parent))
    ):
        raise SystemExit("Only run in a disposable root Linux guest with absolute fixture paths.")
    with tempfile.TemporaryDirectory(prefix="bw-", dir=work_parent) as location:
        root = Path(location)
        root.chmod(0o755)
        archive, runtime, client = [root / item for item in ("archive", "socket", "client")]
        for path, uid, mode in (
            (archive, SERVICE_UID, 0o700),
            (runtime, SERVICE_UID, 0o711),
            (client, CLIENT_UID, 0o700),
        ):
            path.mkdir(mode=mode)
            path.chmod(mode)
            os.chown(path, uid, uid)
        db = archive / "archive.sqlite"
        provision(db, schema)
        os.chown(db, SERVICE_UID, SERVICE_UID)
        endpoint = runtime / "w"
        daemon = subprocess.Popen(
            [binary, "--preprovisioned", archive, endpoint, str(CLIENT_UID)],
            **credential(SERVICE_UID),
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
        )
        try:
            limit = time.monotonic() + 15
            while not endpoint.exists() or stat.S_IMODE(endpoint.stat().st_mode) != 0o666:
                assert daemon.poll() is None and time.monotonic() < limit
                time.sleep(0.02)
            subprocess.run(
                [
                    sys.executable,
                    __file__,
                    "--child",
                    endpoint,
                    client,
                    db,
                    ",".join(sorted(direct_providers)),
                    *adapters,
                ],
                **credential(CLIENT_UID),
                check=True,
                timeout=190,
            )
        finally:
            daemon.terminate()
            try:
                daemon.wait(timeout=5)
            except subprocess.TimeoutExpired:
                daemon.kill()
                daemon.wait()
        from ai_memory.ingest import save_packet
        from ai_memory.store import Store

        reference = root / "reference.sqlite"
        provision(reference, schema)
        with Store(reference, existing=True) as owner:
            for adapter in adapters:
                save_packet(owner, packet(adapter, adapter in direct_providers))
                save_packet(owner, packet(adapter, adapter in direct_providers))
        assert rows(db) == rows(reference)
        with closing(sqlite3.connect(db.as_uri() + "?mode=ro", uri=True)) as archive_connection:
            assert archive_connection.execute("PRAGMA quick_check").fetchone() == ("ok",)
            assert archive_connection.execute("SELECT count(*) FROM conversations").fetchone() == (
                len(adapters),
            )
            assert archive_connection.execute("SELECT count(*) FROM messages").fetchone() == (
                sum(
                    1 if adapter == "dot-web" else 2 if adapter in direct_providers else 3
                    for adapter in adapters
                ),
            )
            assert archive_connection.execute(
                "SELECT count(*) FROM messages WHERE text LIKE '%PRIVATE_IGNORED%'"
            ).fetchone() == (0,)
        print(
            f"ISOLATED_BROWSER_NORMALIZATION_PASS: exact Python rows, {len(adapters) * 2} Rust-normalized captures, no duplicate/hidden rows",
            flush=True,
        )


def main():
    if len(sys.argv) > 6 and sys.argv[1] == "--child":
        capture_child(
            *(Path(arg) for arg in sys.argv[2:5]), sys.argv[6:], set(sys.argv[5].split(","))
        )
        return
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--schema", type=Path, required=True)
    parser.add_argument("--work-parent", type=Path, required=True)
    parser.add_argument("--disposable-guest", action="store_true", required=True)
    parser.add_argument(
        "--provider", choices=("chatgpt-web", "claude-web", "dot-web"), action="append"
    )
    parser.add_argument("--expect-direct-dot", action="store_true")
    parser.add_argument("--expect-direct-chatgpt", action="store_true")
    parser.add_argument("--expect-direct-claude", action="store_true")
    args = parser.parse_args()
    if not __debug__:
        raise SystemExit("Run with assertions enabled")
    run(
        args.binary,
        args.schema,
        args.work_parent,
        tuple(dict.fromkeys(args.provider or ["chatgpt-web", "claude-web"])),
        {
            adapter
            for adapter, included in (
                ("dot-web", args.expect_direct_dot),
                ("chatgpt-web", args.expect_direct_chatgpt),
                ("claude-web", args.expect_direct_claude),
            )
            if included
        },
    )


if __name__ == "__main__":
    main()
