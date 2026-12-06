"""Installed ordinary Codex CLI plus audited native execution and full SQL parity."""

import argparse
import base64
import csv
import hashlib
import json
import os
import shutil
import subprocess
import tempfile
from pathlib import Path

from check_isolated_bound_append import snapshot
from check_private_codex_first_rollout import canonical_source
from check_reviewed_codex_first_collect import PINS

AUDITED_CONSOLE = """
import json, runpy, sys
from pathlib import Path

events = []

def audit(event, args):
    if event == "subprocess.Popen" and "--private-codex-first" in args[1]:
        executable = args[0]
        assert executable.startswith("/proc/self/fd/")
        assert Path(executable).readlink().name == "memfd:memory-codex-first-executable (deleted)"
        events.append("sealed-native-exec")

sys.addaudithook(audit)
sys.argv = sys.argv[1:]
try:
    runpy.run_path(sys.argv[0], run_name="__main__")
finally:
    print(json.dumps(events), file=sys.stderr)
"""


CODEX_DECODE_AUDIT = AUDITED_CONSOLE.replace(
    '    if event == "subprocess.Popen" and "--private-codex-first"',
    '    if event == "subprocess.Popen" and "--private-codex-decode" in args[1]:\n'
    '        assert Path(args[0]).readlink().name == "memfd:memory-codex-first-executable (deleted)"\n'
    '        events.append("sealed-native-decode")\n'
    '    if event == "subprocess.Popen" and "--disable-warning=ExperimentalWarning" in args[1]:\n'
    '        events.append("node")\n'
    '    if event == "subprocess.Popen" and "--private-codex-first"',
)


def run(command, cwd, *args, audited=True, expected_exit=0, no_node=False, inspect_decoder=False):
    env = {k: v for k, v in os.environ.items() if k not in {"PYTHONPATH", "AI_MEMORY_DB", *PINS}}
    # Existing Python alias checkpoints use set iteration for insertion order.
    env["PYTHONHASHSEED"] = "0"
    if no_node:
        env["PATH"] = str(cwd / "deliberately-not-installed")
        assert shutil.which("node", path=env["PATH"]) is None
    hook = CODEX_DECODE_AUDIT if inspect_decoder else AUDITED_CONSOLE
    cmd = [command.with_name("python"), "-c", hook, command, *args] if audited else [command, *args]
    child = subprocess.run(
        cmd, cwd=cwd, env=env, capture_output=True, check=False, text=True, timeout=40
    )
    assert child.returncode == expected_exit, (child.stdout, child.stderr)
    return json.loads(child.stdout), json.loads(child.stderr) if audited else []


def verify_decoder(native, legacy, audit, root, pair):
    source = root / "input/rollout-native-decoder.jsonl"
    records = [
        {
            "timestamp": "2026-01-01T12:00:00Z",
            "type": "session_meta",
            "payload": {
                "id": "native-decoder",
                "timestamp": "2026-01-01T12:00:00.123Z",
                "cwd": "/source/Монгол",
                "originator": "cli",
                "cli_version": "diagnostic-fixture",
            },
        },
        {
            "timestamp": "2026-01-01T12:00:02Z",
            "type": "turn_context",
            "payload": {"model": "synthetic-α"},
        },
        {
            "timestamp": "2026-01-01T12:00:02Z",
            "type": "response_item",
            "payload": {
                "id": "question",
                "type": "message",
                "role": "user",
                "content": [
                    {"type": "input_text", "text": "\ufeff \u0085Question\tМонгол\r\n"},
                    {"type": "input_text", "text": "🦀" * 90 + "\x00e\u0301"},
                ],
            },
        },
        {
            "timestamp": "2026-01-01T12:00:01.725Z",
            "type": "response_item",
            "payload": {
                "id": "answer",
                "type": "message",
                "role": "assistant",
                "channel": "commentary",
                "recipient": "all",
                "visibility": "ui",
                "content": [{"type": "output_text", "text": "Progress \x00"}],
            },
        },
    ]

    def write(path, data):
        path.write_bytes(
            b"".join((json.dumps(row, ensure_ascii=False) + "\r\n").encode() for row in data)
        )
        path.chmod(0o600)

    write(source, records)
    path = Path("data/conversations.sqlite")
    audited_pair = pair("decoder-audited")
    public_pair = pair("decoder-public")
    for phase in ("first", "append", "replay"):
        if phase == "append":
            records.append(
                {
                    "timestamp": "2026-01-01T12:00:03.078Z",
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "assistant",
                        "id": "monotonic-added",
                        "content": [{"type": "output_text", "text": "New answer Монгол 🦀"}],
                    },
                }
            )
            write(source, records)
        for pair_, command, audit_on in ((public_pair, native, False), (audited_pair, audit, True)):
            a, b = pair_
            x = run(
                command,
                a,
                "collect",
                "codex",
                source,
                audited=audit_on,
                no_node=True,
                inspect_decoder=True,
            )
            y = run(legacy, b, "collect", "codex", source, audited=False)
            assert x == (y[0], ["sealed-native-decode", "sealed-native-exec"] if audit_on else [])
            assert x[0]["unchanged"] is (phase == "replay")
            states = snapshot(a / path)
            assert states == snapshot(b / path)
            stored = states[2]["messages"]
            assert any(
                isinstance(field, str) and "Question\tМонгол\r\n" in field
                for row in stored
                for field in row
            )
            assert any("progress" in row for row in stored)

    private = "RAW SYNTHETIC PRIVATE MATERIAL DO NOT IMPORT"
    for reason, payload in (
        (
            "hidden",
            {
                "type": "message",
                "role": "assistant",
                "id": "private",
                "visibility": "hidden",
                "content": [{"type": "output_text", "text": private}],
            },
        ),
        (
            "envelope",
            {
                "type": "message",
                "role": "user",
                "id": "bootstrap",
                "content": [
                    {
                        "type": "input_text",
                        "text": "<environment_context>" + private + "</environment_context>",
                    }
                ],
            },
        ),
        (
            "private-reasoning",
            {
                "type": "reasoning",
                "id": "private-reasoning",
                "summary": [{"type": "summary_text", "text": private}],
            },
        ),
    ):
        other = source.with_name(reason + ".jsonl")
        write(
            other,
            records
            + [{"timestamp": "2026-01-01T12:00:04Z", "type": "response_item", "payload": payload}],
        )
        a, b = pair(f"decoder-{reason}")
        x = run(audit, a, "collect", "codex", other, inspect_decoder=True)
        y = run(legacy, b, "collect", "codex", other, audited=False)
        assert x == (y[0], ["sealed-native-decode", "node", "sealed-native-exec"])
        state = snapshot(a / path)
        assert state == snapshot(b / path) and private not in repr(state)


def main(native, legacy, parent, audit_command=None):
    from ai_memory.store import Store

    with tempfile.TemporaryDirectory(prefix="memory-wheel-codex-", dir=parent) as work:
        root = Path(work)
        (root / "input").mkdir(mode=0o700)
        source = canonical_source(root)
        data = Path("data/conversations.sqlite")

        def pair(label, *, bound=False):
            a, b = root / f"{label}-native", root / f"{label}-legacy"
            for path in (a, b):
                (path / "data").mkdir(mode=0o700, parents=True)
            with Store(a / data) as archive:
                if bound:
                    archive.set_setting("notebook_id", "synthetic-provider-only")
            shutil.copyfile(a / data, b / data)
            (b / data).chmod(0o600)
            return a, b

        audit = audit_command or native

        def compare(label, source, events=(), *, bound=False, public=False):
            a, b = pair(label, bound=bound)
            x = run(native if public else audit, a, "collect", "codex", source, audited=not public)
            y = run(legacy, b, "collect", "codex", source, audited=False)
            assert x == (y[0], list(events)), (x, y)
            assert snapshot(a / data) == snapshot(b / data)
            return a, b

        if audit_command is not None:
            pub_a, pub_b = compare("actual-public-fresh", source, public=True)
            x = run(native, pub_a, "collect", "codex", source, audited=False)
            y = run(legacy, pub_b, "collect", "codex", source, audited=False)
            assert x == y and x[0]["unchanged"]
            assert snapshot(pub_a / data) == snapshot(pub_b / data)
        a, b = compare("fresh", source, ["sealed-native-exec"])
        x = run(audit, a, "collect", "codex", source)
        y = run(legacy, b, "collect", "codex", source, audited=False)
        assert x == (y[0], ["sealed-native-exec"]) and x[0]["unchanged"]
        assert snapshot(a / data) == snapshot(b / data)
        suffix = {
            "timestamp": "2026-01-01T12:00:02Z",
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "assistant",
                "id": "same-clock-suffix",
                "content": [{"type": "output_text", "text": "synthetic same-clock suffix"}],
            },
        }
        with source.open("a") as stream:
            stream.write(json.dumps(suffix) + "\n")
        if audit_command is not None:
            x = run(native, pub_a, "collect", "codex", source, audited=False)
            y = run(legacy, pub_b, "collect", "codex", source, audited=False)
            assert x == y and not x[0]["unchanged"]
            assert snapshot(pub_a / data) == snapshot(pub_b / data)
        x = run(audit, a, "collect", "codex", source)
        y = run(legacy, b, "collect", "codex", source, audited=False)
        assert x == (y[0], ["sealed-native-exec"]) and not x[0]["unchanged"], (x, y)
        assert snapshot(a / data) == snapshot(b / data)
        x = run(audit, a, "collect", "codex", source)
        assert x[1] == ["sealed-native-exec"] and x[0]["unchanged"]
        assert snapshot(a / data) == snapshot(b / data)
        # Normalized canonical later clocks, including offset source wall time.
        suffix["timestamp"] = "2026-01-01T20:00:03.078+08:00"
        suffix["payload"]["id"] = "later-clock-suffix"
        with source.open("a") as stream:
            stream.write(json.dumps(suffix) + "\n")
        if audit_command is not None:
            x = run(native, pub_a, "collect", "codex", source, audited=False)
            y = run(legacy, pub_b, "collect", "codex", source, audited=False)
            assert x == y and not x[0]["unchanged"]
            assert snapshot(pub_a / data) == snapshot(pub_b / data)
        x = run(audit, a, "collect", "codex", source)
        y = run(legacy, b, "collect", "codex", source, audited=False)
        assert x == (y[0], ["sealed-native-exec"]) and not x[0]["unchanged"], (x, y)
        assert snapshot(a / data) == snapshot(b / data)
        x = run(audit, a, "collect", "codex", source)
        assert x[1] == ["sealed-native-exec"] and x[0]["unchanged"]

        # Increasing conversation clock with a backwards timestamp inside the
        # new suffix requires legacy semantics, as do non-append changes.
        with source.open("a") as stream:
            for serial, timestamp in enumerate(("2026-01-01T12:00:05Z", "2026-01-01T12:00:04Z")):
                suffix["timestamp"] = timestamp
                suffix["payload"]["id"] = f"unordered-clock-{serial}"
                stream.write(json.dumps(suffix) + "\n")
        x = run(audit, a, "collect", "codex", source)
        y = run(legacy, b, "collect", "codex", source, audited=False)
        assert x == y and not x[0]["unchanged"], (x, y)
        assert snapshot(a / data) == snapshot(b / data)
        with Store(a / data, existing=True) as archive:
            archive.connection.execute(
                "UPDATE checkpoints SET value='damaged' WHERE key GLOB 'codex-meta-rank:*'"
            )
            archive.connection.commit()
        before = snapshot(a / data)
        result, events = run(audit, a, "collect", "codex", source, expected_exit=1)
        assert events == ["sealed-native-exec"]
        assert "no fallback" in result["error"]["message"]
        assert snapshot(a / data) == before
        compare("provider-bound", source, bound=True)
        alias = source.with_name("aliased.jsonl")
        shutil.copyfile(
            Path(__file__).resolve().parent.parent / "tests/fixtures/codex-visible.jsonl", alias
        )
        alias.chmod(0o600)
        compare("alias", alias)
        compare("directory", source.parent)
        helper = next(
            native.parent.parent.glob("lib/python*/site-packages/ai_memory/memory-rust-codex-first")
        )
        record = next(helper.parent.parent.glob("ai_memory_archive-*.dist-info/RECORD"))
        # The harness needs a disposable copy installation of the wheel.
        assert helper.stat().st_nlink == record.stat().st_nlink == 1
        original_record = record.read_bytes()
        try:
            with record.open() as stream:
                rows = list(csv.reader(stream))
            for row in rows:
                if row[0] == "ai_memory/memory-rust-codex-first":
                    row[2] = str(int(row[2]) + 1)
            with record.open("w") as stream:
                csv.writer(stream).writerows(rows)
            compare("wrong-receipt-size", source)
            # Matrix fault injection: a fresh temporary installed artifact with a
            # matching RECORD accepts dispatch but fails without a typed receipt.
            # The Python legacy writer must not be called on this error.
            original = helper.read_bytes()
            try:
                failed = Path("/bin/false").read_bytes()
                helper.write_bytes(failed)
                for row in rows:
                    if row[0] == "ai_memory/memory-rust-codex-first":
                        digest = base64.urlsafe_b64encode(hashlib.sha256(failed).digest())
                        row[1] = "sha256=" + digest.decode().rstrip("=")
                        row[2] = str(len(failed))
                with record.open("w") as stream:
                    csv.writer(stream).writerows(rows)
                a, _ = pair("dispatched-failure")
                before = snapshot(a / data)
                result, events = run(audit, a, "collect", "codex", source, expected_exit=1)
                assert events == ["sealed-native-exec"]
                assert "could not be confirmed" in result["error"]["message"]
                assert snapshot(a / data) == before
            finally:
                helper.write_bytes(original)
        finally:
            record.write_bytes(original_record)
        verify_decoder(native, legacy, audit, root, pair)
        print("WHEEL_ORDINARY_CODEX_FIRST_PASS")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("native", type=Path)
    parser.add_argument("legacy", type=Path)
    parser.add_argument("--work-parent", type=Path, default=Path("/tmp"))
    parser.add_argument(
        "--audit-command",
        type=Path,
        help="installed ai-memory-python sibling for audit when the public ai-memory is native ELF",
    )
    args = parser.parse_args()
    main(
        args.native.resolve(),
        args.legacy.resolve(),
        args.work_parent.resolve(),
        args.audit_command.resolve() if args.audit_command else None,
    )
