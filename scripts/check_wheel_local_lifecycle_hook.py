"""Paired installed local lifecycle hooks; explicit synthetic sources only."""

import argparse
import json
import os
import shutil
import subprocess
import tempfile
from pathlib import Path

from check_isolated_bound_append import snapshot
from check_private_codex_first_rollout import ORIGINAL, canonical_source
from check_wheel_opencode_collect import sqlite_fixture, sqlite_turn

DB = Path("data/conversations.sqlite")
PRIVATE = "NEVER_ECHO_SYNTHETIC_HOOK_EVENT"
ERROR = b"AI Memory capture failed. Check the archive, event and source.\n"


def smoke(native, portable):
    from ai_memory.store import Store

    with tempfile.TemporaryDirectory(prefix="memory-hook-wheel-") as work:
        root = Path(work)
        (root / "input").mkdir(mode=0o700)
        codex = canonical_source(root)
        opencode = {v: sqlite_fixture(root / f"donor-v{v}", v) for v in (1, 2)}
        trap = root / "trap"
        trap.mkdir()
        marker = root / "python-child"
        (trap / "sitecustomize.py").write_text(
            f"import os, pathlib\npathlib.Path({str(marker)!r}).touch()\nos._exit(77)\n"
        )
        normal_env = {
            k: v for k, v in os.environ.items() if k not in {"AI_MEMORY_DB", "PYTHONPATH"}
        }
        python_unavailable = {
            **normal_env,
            "PYTHONPATH": str(trap),
            "PATH": str(root / "no-node"),
        }

        def invoke(command, location, args, body, *, native_only=False):
            return subprocess.run(
                [command, "hook", *args],
                env=python_unavailable if native_only else normal_env,
                cwd=location,
                input=body,
                capture_output=True,
                timeout=20,
            )

        def seed(label, configured):
            actual, expected = root / f"{label}-rust", root / f"{label}-python"
            for location in (actual, expected):
                (location / "data").mkdir(mode=0o700, parents=True)
            with Store(actual / DB) as store:
                if configured:
                    store.archive_instance_id()
                    store.set_setting("notebook_id", "synthetic-local-only")
                    store.set_setting("tui_auto_sync", False)
            shutil.copyfile(actual / DB, expected / DB)
            (expected / DB).chmod(0o600)
            return actual, expected

        def reception(result):
            return result.returncode, result.stdout, result.stderr

        stop = {
            "hook_event_name": "Stop",
            "transcript_path": str(codex),
            "session_id": ORIGINAL[0]["payload"]["id"],
            "last_assistant_message": PRIVATE,
        }
        cases = [("codex", ["codex"], stop)]
        cases += [
            (
                f"opencode-v{v}",
                ["opencode", "--source", source, "--account", "local"],
                {"event": "session.idle", "session_id": "ses_donor", "private": PRIVATE},
            )
            for v, source in sorted(opencode.items())
        ]
        cases += [("ephemeral", ["codex"], {**stop, "transcript_path": None})]
        for label, args, packet in cases:
            body = json.dumps(packet, ensure_ascii=False).encode()
            for configured in (False, True):
                a, b = seed(f"{label}-{configured}", configured)
                assert reception(invoke(native, a, args, body, native_only=True)) == (0, b"", b"")
                assert not marker.exists(), "native case spawned its Python compatibility shim"
                assert reception(invoke(portable, b, args, body)) == (0, b"", b"")
                exact = snapshot(a / DB)
                assert exact == snapshot(b / DB), (label, "first")
                assert PRIVATE not in repr(exact)
                assert len(exact[2]["conversations"]) == int(label != "ephemeral")
                assert not exact[2]["sync_jobs"]
                settings = {row[1]: row[2] for row in exact[2]["settings"]}
                assert "import_failures" not in settings, "hook must not imitate collect receipts"
                if label != "ephemeral":
                    # Exact replay must pass without Python/Node and reproduce
                    # the old checkpoint replacement rowids as well as content.
                    assert reception(invoke(native, a, args, body, native_only=True)) == (
                        0,
                        b"",
                        b"",
                    )
                    assert not marker.exists()
                    assert reception(invoke(portable, b, args, body)) == (0, b"", b"")
                    assert snapshot(a / DB) == snapshot(b / DB), (label, "native replay")

        malformed = {
            "wrong-session": json.dumps({**stop, "session_id": PRIVATE}).encode(),
            "session-end": json.dumps({**stop, "hook_event_name": "SessionEnd"}).encode(),
            "utf-16": json.dumps(stop).encode("utf-16"),
            "overlong": b" " * (16 * 1024 * 1024 + 1),
        }
        for label, body in malformed.items():
            a, b = seed(label, True)
            x = reception(invoke(native, a, ["codex"], body))
            y = reception(invoke(portable, b, ["codex"], body))
            assert x == y == ((0, b"", b"") if label == "utf-16" else (1, b"", ERROR))
            assert PRIVATE.encode() not in x[2] and snapshot(a / DB) == snapshot(b / DB)

        a, b = seed("exact-stdin-limit", True)
        ephemeral = json.dumps({**stop, "transcript_path": None}).encode()
        exact_limit = ephemeral.ljust(16 * 1024 * 1024, b" ")
        assert reception(invoke(native, a, ["codex"], exact_limit, native_only=True)) == (
            0,
            b"",
            b"",
        )
        assert not marker.exists()
        assert reception(invoke(portable, b, ["codex"], exact_limit)) == (0, b"", b"")
        assert snapshot(a / DB) == snapshot(b / DB)

        for v, source in sorted(opencode.items()):
            a, b = seed(f"unknown-opencode-session-v{v}", True)
            missing = json.dumps({"event": "session.idle", "session_id": PRIVATE}).encode()
            args = ["opencode", "--source", source]
            x = reception(invoke(native, a, args, missing))
            y = reception(invoke(portable, b, args, missing))
            assert x == y and x[1] == b"" and PRIVATE.encode() not in x[2]
            assert snapshot(a / DB) == snapshot(b / DB)

        for label, args, data in cases[:3]:
            for case in ("lineage", "suffix"):
                a, b = seed(f"{label}-{case}", True)
                initial = json.dumps(data).encode()
                assert reception(invoke(native, a, args, initial, native_only=True)) == (
                    0,
                    b"",
                    b"",
                )
                assert reception(invoke(portable, b, args, initial)) == (0, b"", b"")
                changed, changed_args = initial, args
                if case == "lineage":
                    for location in (a, b):
                        with Store(location / DB, existing=True) as store, store.connection:
                            clock = "2098-01-01T01:02:03.004Z"
                            rewritten = store.connection.execute(
                                "UPDATE checkpoints SET value=? WHERE key GLOB 'message-version:*'",
                                (clock,),
                            ).rowcount
                            if not rewritten:
                                store.connection.execute(
                                    """INSERT INTO checkpoints
                                       SELECT 'message-version:'||id,? FROM messages LIMIT 1""",
                                    (clock,),
                                )
                elif label == "codex":
                    alternate = codex.with_name("later-copy.jsonl")
                    extra = json.loads(codex.read_bytes().splitlines()[-1])
                    extra["timestamp"] = "2026-01-01T12:00:03.123Z"
                    extra["payload"]["id"] = "synthetic-suffix"
                    alternate.write_bytes(codex.read_bytes() + json.dumps(extra).encode() + b"\n")
                    alternate.chmod(0o600)
                    changed = json.dumps({**data, "transcript_path": str(alternate)}).encode()
                else:
                    v = int(label[-1])
                    alternate = sqlite_fixture(root / f"{label}-{case}-copy", v)
                    sqlite_turn(alternate, v, 2)
                    changed_args = ["opencode", "--source", alternate]
                before = snapshot(a / DB)
                assert before == snapshot(b / DB)
                blocked = reception(invoke(native, a, changed_args, changed, native_only=True))
                assert blocked == (77, b"", b""), (label, case, blocked)
                assert marker.exists() and snapshot(a / DB) == before
                marker.unlink()
                assert reception(invoke(native, a, changed_args, changed)) == (0, b"", b"")
                assert reception(invoke(portable, b, changed_args, changed)) == (0, b"", b"")
                assert snapshot(a / DB) == snapshot(b / DB)

        # A bound pending/local queue isn't eligible. No synthetic fixture
        # enables automatic publication, and the active provider isn't called.
        a, b = seed("queue", True)
        for location in (a, b):
            with Store(location / DB, existing=True) as store:
                store.connection.executescript("""
                    INSERT INTO segments(id,state,revision,created_at) VALUES('fixture','sealed',1,'2026-01-01');
                    INSERT INTO sync_jobs(id,segment_id,revision,title,stage)
                    VALUES(1,'fixture',1,'synthetic','pending');
                """)
        body = json.dumps(stop).encode()
        assert reception(invoke(native, a, ["codex"], body, native_only=True)) == (77, b"", b"")
        assert marker.exists()
        assert reception(invoke(native, a, ["codex"], body)) == (0, b"", b"")
        assert reception(invoke(portable, b, ["codex"], body)) == (0, b"", b"")
        assert snapshot(a / DB) == snapshot(b / DB)
        print("WHEEL_LOCAL_LIFECYCLE_HOOK_PASS", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("native", type=Path)
    parser.add_argument("portable", type=Path)
    args = parser.parse_args()
    smoke(args.native.resolve(strict=True), args.portable.resolve(strict=True))
