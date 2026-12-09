"""Installed-layout native exact-heading verifier, real stdio SDK, fake provider."""

import json
import os
import shutil
import subprocess
import sys
from pathlib import Path

import pytest
from test_rust_mcp_gateway import rust_bin

import ai_memory

pytestmark = pytest.mark.skipif(
    sys.platform != "linux" or os.uname().machine != "x86_64",
    reason="bundled MCP requires Linux x86-64",
)
_ORACLE = (
    Path(__file__).resolve().parents[1]
    / "rust-core"
    / "tests"
    / "fixtures"
    / "mcp_citation_python_oracle.py"
)


@pytest.mark.parametrize("mode", ["ordinary", "bad_reply", "bad_unreferenced_receipt"])
def test_bundled_native_headings_replay_official_stdio_and_privacy(tmp_path, mode):
    binary = rust_bin()
    stage = tmp_path / "staged"
    pkg = shutil.copytree(
        Path(ai_memory.__file__).parent,
        stage / "ai_memory",
        ignore=shutil.ignore_patterns("__pycache__", "memory-rust-mcp"),
    )
    log = tmp_path / "digest-packets.jsonl"
    marker = tmp_path / "native-replies.jsonl"
    instrument = pkg / "memory-rust-mcp"
    instrument.write_text(
        f"#!{sys.executable}\n"
        "import json, subprocess, sys\n"
        "if sys.argv[1:] != ['--project-heading-citations-v2']:\n"
        "    sys.exit(79)\n"
        "packet = sys.stdin.buffer.read()\n"
        f"with open({str(log)!r}, 'ab') as file: file.write(packet + b'\\n')\n"
        + (
            # Corrupt a second, unreferenced selected receipt. Rust still
            # checks the entire frozen scope before any native attribution.
            "packet=json.loads(packet);packet['scope'].append(['a'*64,'b'*64,'c'*64,'c'*64,False]);"
            "packet=json.dumps(packet).encode()\n"
            if mode == "bad_unreferenced_receipt"
            else ""
        )
        + f"reply = subprocess.run([{binary!r}, *sys.argv[1:]], input=packet, capture_output=True)\n"
        f"with open({str(marker)!r}, 'ab') as file: file.write(reply.stdout)\n"
        + (
            # Choose an unsupported scope identity: the gateway must reject the
            # entire native result, then emit the exact original attribution.
            'print(\'{"version":1,"groups":[[["foreign",["bogus"]]]]}\')\n'
            if mode == "bad_reply"
            else "sys.stdout.buffer.write(reply.stdout)\n"
        )
        + "sys.stderr.buffer.write(reply.stderr)\nsys.exit(reply.returncode)\n",
        encoding="utf-8",
    )
    instrument.chmod(0o700)
    run = subprocess.run(
        [sys.executable, str(_ORACLE), "--stdio-parity"],
        env={**os.environ, "PYTHONPATH": str(stage)},
        capture_output=True,
        timeout=45,
        check=True,
        text=True,
    )
    results = json.loads(run.stdout)
    oracle = {
        case["name"]: case["expected"]
        for case in json.loads(_ORACLE.with_suffix(".json").read_text())
    }
    assert {case["name"]: case["expected"] for case in results} == {
        case["name"]: oracle[case["name"]] for case in results
    }
    native_calls = log.read_bytes().splitlines()
    assert len(native_calls) == 1  # group case only; all unsupported or invalid cases stay Python
    packet = json.loads(native_calls[0])
    assert packet.keys() == {"version", "scope", "segments", "references"}
    assert packet["version"] == 2
    [[old, current, old_segment, current_segment, stale]] = packet["scope"]
    [[proof, _rows]] = packet["segments"]
    assert len(old) == 64 and old == current
    assert len(proof) == 64 and proof == old_segment == current_segment and stale is False
    [[slot, digests]] = packet["references"]
    assert (slot, len(digests)) == (0, 4)
    assert all(len(digest) == 64 for digest in digests)
    if mode == "bad_unreferenced_receipt":
        assert marker.read_bytes() == b""
    else:
        assert [json.loads(reply)["groups"] for reply in marker.read_bytes().splitlines()] == [
            [
                [
                    [source["conversation_id"], source["message_ids"]]
                    for source in oracle["grouped_exact_order_and_crlf"]["sources"]
                ]
            ]
        ]
    for forbidden in (
        "Generated test input?",
        "Synthetic provider result",
        "Generated words",
        "Artificial",
        "fixture-source",
        "SEG-001",
        "### ",
        "fixture-only",
        "DB_PASSWORD",
    ):
        assert forbidden.encode() not in native_calls[0]
        assert forbidden not in run.stderr


def test_native_reply_cannot_promote_an_existing_but_uncited_message():
    from ai_memory.rust_mcp_citations import _response

    known = "a" * 64
    quoted = "b" * 64
    actual_quote = "c" * 64
    scope = [{known: ("CG-0000000000000000", 0, actual_quote)}]
    reply = {"version": 1, "groups": [[["CG-0000000000000000", [known]]]]}
    assert _response(reply, [(0, [quoted])], scope, [{"cited_text": "fixture"}]) is None


def test_bounded_body_passage_real_sdk_replay_keeps_all_text_out_of_child(tmp_path):
    binary = rust_bin()
    stage = tmp_path / "staged"
    pkg = shutil.copytree(
        Path(ai_memory.__file__).parent,
        stage / "ai_memory",
        ignore=shutil.ignore_patterns("__pycache__", "memory-rust-mcp"),
    )
    log = tmp_path / "passage-witnesses.jsonl"
    marker = tmp_path / "passage-replies.jsonl"
    instrument = pkg / "memory-rust-mcp"
    instrument.write_text(
        f"#!{sys.executable}\n"
        "import subprocess, sys\n"
        "if sys.argv[1:] != ['--project-heading-citations-v3']:\n"
        "    sys.exit(79)\n"
        "packet = sys.stdin.buffer.read()\n"
        f"with open({str(log)!r}, 'ab') as file: file.write(packet + b'\\n')\n"
        f"reply = subprocess.run([{binary!r}, *sys.argv[1:]], input=packet, capture_output=True)\n"
        f"with open({str(marker)!r}, 'ab') as file: file.write(reply.stdout)\n"
        "sys.stdout.buffer.write(reply.stdout)\n"
        "sys.stderr.buffer.write(reply.stderr)\nsys.exit(reply.returncode)\n",
        encoding="utf-8",
    )
    instrument.chmod(0o700)

    def replay(mode):
        run = subprocess.run(
            [sys.executable, str(_ORACLE), mode],
            env={**os.environ, "PYTHONPATH": str(stage)},
            capture_output=True,
            timeout=75,
            check=True,
            text=True,
        )
        return {case["name"]: case["expected"] for case in json.loads(run.stdout)}

    original = replay("--body-stdio-oracle")
    assert not log.exists()
    candidate = replay("--body-stdio-parity")
    assert candidate == original
    wire = log.read_bytes()
    packets = [json.loads(line) for line in wire.splitlines()]
    replies = [json.loads(line) for line in marker.read_bytes().splitlines()]
    assert len(replies) == len(packets) == 7
    assert all(packet["version"] == 3 for packet in packets)
    assert all(len(packet["scope"][0]) == 7 for packet in packets)
    assert [len(reply["groups"]) for reply in replies].count(2) == 1
    assert sum(bool(groups) for reply in replies for groups in reply["groups"]) == 4
    for forbidden in (
        "Generated test input",
        "Synthetic provider result",
        "Generated words for",
        "Artificial quoted heading",
        "Second artificial message",
        "DB_PASSWORD",
        "archive_receipt",
        "### ",
        "fixture-source",
        "SEG-001",
    ):
        assert forbidden.encode() not in wire


def test_body_proof_rejects_non_current_raw_policy_snapshot_before_projection(tmp_path, monkeypatch):
    import importlib.util

    from ai_memory import gateway, rust_mcp_citations, rust_mcp_passage
    from ai_memory.store import Store

    spec = importlib.util.spec_from_file_location("synthetic_passage_fixture", _ORACLE)
    fixture = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(fixture)
    db = tmp_path / "synthetic.sqlite"
    _, scope = fixture.seed(db, "passage_compact")
    refs = [{"source_id": "fixture-source", "cited_text": fixture.PASSAGE}]
    with Store(db) as archive:
        assert (
            rust_mcp_citations._packet(
                archive, refs, scope, scope, gateway._citation_index, body=True
            )
            is not None
        )
        with monkeypatch.context() as changed:
            changed.setattr(rust_mcp_passage, "OUTBOUND_POLICY", 3)
            assert (
                rust_mcp_citations._packet(
                    archive, refs, scope, scope, gateway._citation_index, body=True
                )
                is None
            )
        archive.connection.execute("UPDATE outbound_revisions SET masking_policy=3")
        archive.connection.commit()
        assert (
            rust_mcp_citations._packet(
                archive, refs, scope, scope, gateway._citation_index, body=True
            )
            is None
        )
