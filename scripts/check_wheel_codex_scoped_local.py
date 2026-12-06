"""Ordinary wheel Codex import/replay/append with an unrelated local archive."""

import argparse
import copy
import json
import shutil
import tempfile
from pathlib import Path

from check_isolated_bound_append import snapshot
from check_private_codex_first_rollout import (
    MARKER,
    ORIGINAL,
    await_staged,
    complete,
    launch,
    packet_for,
    reset_signals,
)
from check_wheel_codex_first_collect import run
from check_wheel_opencode_configured_local import audited


def write(path, rows):
    path.write_text(
        "".join(json.dumps(row, ensure_ascii=False) + "\n" for row in rows), encoding="utf-8"
    )
    path.chmod(0o600)


def source(directory, name):
    payload = copy.deepcopy(ORIGINAL)
    payload[0]["payload"]["id"] = f"local-{name}"
    payload[1]["payload"]["content"][0]["text"] = f"Synthetic {name} Монгол 🦀"
    path = directory / f"{name}.jsonl"
    write(path, payload)
    return path, payload


def seed(directory, cli, a_source, b_source, *, configured=False):
    from ai_memory.store import Store

    database = directory / "data/conversations.sqlite"
    with Store(database):
        pass
    for rollout in (a_source, b_source):
        result, _ = run(cli, directory, "collect", "codex", rollout, audited=False)
        assert result["imported_conversations"] == 1
    with Store(database, existing=True) as store:
        store.ingest(
            {
                "external_id": "foreign-profile",
                "platform": "codex",
                "account": "separate-local-profile",
                "title": "unrelated profile",
                "messages": [
                    {
                        "native_id": "other-native",
                        "sequence": 1,
                        "role": "assistant",
                        "text": "unrelated profile text",
                    }
                ],
            }
        )
        store.connection.executescript("""
            INSERT INTO segments(id,state,revision,created_at,content_hash,word_count) VALUES
              ('SEG-OPEN','open',1,'2026-01-01','alpha cache',111),
              ('SEG-IMMUTABLE','sealed',2,'2026-01-01','beta cache',222);
            INSERT INTO segment_messages
              SELECT CASE c.external_id WHEN 'local-alpha' THEN 'SEG-OPEN' ELSE 'SEG-IMMUTABLE' END,
                m.id, m.sequence FROM messages m JOIN conversations c ON c.id=m.conversation_id
                WHERE c.external_id IN ('local-alpha','local-beta');
            INSERT INTO segment_metadata
              SELECT CASE external_id WHEN 'local-alpha' THEN 'SEG-OPEN' ELSE 'SEG-IMMUTABLE' END,
                id,'{"synthetic":"immutable marker"}' FROM conversations
                WHERE external_id IN ('local-alpha','local-beta');
            INSERT INTO segment_parents VALUES ('SEG-OPEN','SEG-IMMUTABLE');
        """)
        if configured:
            store.connection.executescript("""
                DELETE FROM segment_parents;
                DELETE FROM segment_metadata;
                DELETE FROM segment_messages;
                DELETE FROM segments;
            """)
            store.archive_instance_id()
            store.set_setting("notebook_id", "synthetic-configured-never-published")
            store.set_setting("tui_auto_sync", False)
    return database


def smoke(native, pure, audit, parent, *, configured=False):
    with tempfile.TemporaryDirectory(prefix="memory-codex-scoped-", dir=parent) as folder:
        root = Path(folder)
        inputs = root / "input"
        inputs.mkdir(mode=0o700)
        alpha, rows = source(inputs, "alpha")
        beta, _ = source(inputs, "beta")
        gamma, _ = source(inputs, "gamma")
        floor = seed(root / "seed", pure, alpha, beta, configured=configured)
        path = Path("data/conversations.sqlite")
        initial = snapshot(floor)

        def clone(label):
            dst = root / label
            (dst / "data").mkdir(mode=0o700, parents=True)
            shutil.copyfile(floor, dst / path)
            (dst / path).chmod(0o600)
            return dst

        a, b = clone("native"), clone("python")
        c, d = clone("native-audit"), clone("python-audit")
        for phase in ("disjoint", "known-replay", "scoped-append", "stable-replay"):
            if phase == "scoped-append":
                tail = copy.deepcopy(rows[-1])
                tail["timestamp"] = "2026-01-01T12:00:03.123Z"
                tail["payload"]["id"] = "strict-suffix"
                rows.append(tail)
                write(alpha, rows)
            selected = gamma if phase == "disjoint" else alpha
            for cli, actual, expected, trace in ((native, a, b, False), (audit, c, d, True)):
                observed = run(
                    cli,
                    actual,
                    "collect",
                    "codex",
                    selected,
                    audited=trace,
                    no_node=True,
                    inspect_decoder=True,
                )
                expected_result = run(pure, expected, "collect", "codex", selected, audited=False)
                assert observed == (
                    expected_result[0],
                    ["sealed-native-decode", "sealed-native-exec"] if trace else [],
                )
                assert observed[0]["unchanged"] is (phase.endswith("replay"))
                rows_now = snapshot(actual / path)
                assert rows_now == snapshot(expected / path), phase
                if configured:
                    assert not rows_now[2]["segments"]
                else:
                    assert rows_now[2]["segments"][1] == initial[2]["segments"][1]
                    changed_segment = rows_now[2]["segments"][0]
                    assert changed_segment[5] == (
                        "" if phase in {"scoped-append", "stable-replay"} else "alpha cache"
                    )
                for immutable in (
                    "segment_messages",
                    "segment_metadata",
                    "segment_parents",
                    "settings",
                ):
                    assert rows_now[2][immutable] == initial[2][immutable], (phase, immutable)
                for name in ("conversations", "messages"):
                    # No row id, value or ordering for the foreign profile or
                    # unrelated beta conversation is modified by any phase.
                    targets = [r[1] for r in initial[2]["conversations"] if r[2] != "local-alpha"]
                    offset = 1 if name == "conversations" else 2
                    assert [r for r in rows_now[2][name] if r[offset] in targets] == [
                        r for r in initial[2][name] if r[offset] in targets
                    ]

        duplicate = alpha.with_name("duplicate.jsonl")
        write(duplicate, rows)
        x = run(audit, c, "collect", "codex", duplicate, inspect_decoder=True)
        y = run(pure, d, "collect", "codex", duplicate, audited=False)
        assert x == (
            y[0],
            ["sealed-native-decode", "node"],
        )  # no scoped write of competing provenance
        assert snapshot(c / path) == snapshot(d / path)
        from ai_memory.store import Store

        for state in ("alias-history", "untyped-receipt", "pending-provider-work"):
            blocked, old_path = (clone(f"{state}-{side}") for side in ("native", "python"))
            for location in (blocked, old_path):
                with Store(location / path, existing=True) as archive:
                    if state == "alias-history":
                        archive.connection.execute(
                            "INSERT INTO checkpoints VALUES ('message-alias:unknown','untouched')"
                        )
                    elif state == "untyped-receipt":
                        archive.connection.execute(
                            "INSERT INTO checkpoints VALUES (?,?)",
                            ("codex:local:/synthetic/old-rollout.jsonl", "a" * 64),
                        )
                    else:
                        archive.set_setting("notebook_id", "synthetic-do-not-use")
                        if configured:
                            archive.connection.execute(
                                "INSERT INTO segments(id,state,revision,created_at) "
                                "VALUES('SEG-IMMUTABLE','sealed',2,'2026-01-01')"
                            )
                        archive.connection.execute(
                            "INSERT INTO sync_jobs(id,segment_id,revision,title,stage) "
                            "VALUES(1,'SEG-IMMUTABLE',2,'Synthetic pending','pending')"
                        )
                    archive.connection.commit()
            x = run(audit, blocked, "collect", "codex", gamma, inspect_decoder=True)
            y = run(pure, old_path, "collect", "codex", gamma, audited=False)
            expected_events = ["node"]
            if configured and state in {"alias-history", "untyped-receipt"}:
                expected_events.insert(0, "sealed-native-decode")
            assert x == (y[0], expected_events)
            assert snapshot(blocked / path) == snapshot(old_path / path)
        if configured:
            for case in ("rebind-before-native", "post-commit-enable"):
                actual, expected = clone(case + "-native"), clone(case + "-oracle")
                refused = case == "rebind-before-native"
                x, events = audited(audit, actual, gamma, case, "codex", code=int(refused))
                expected_events = ["sealed-native-read", "sealed-native-write"]
                if refused:
                    assert "no fallback was attempted" in x["error"]["message"]
                else:
                    expected_result, _ = run(
                        pure, expected, "collect", "codex", gamma, audited=False
                    )
                    assert x == expected_result
                    expected_events.append("auto-enabled-after-native-commit")
                assert events == expected_events
                with Store(expected / path, existing=True) as store:
                    if refused:
                        store.set_setting("notebook_id", "different-synthetic-provider")
                    else:
                        store.set_setting("tui_auto_sync", True)
                assert snapshot(actual / path) == snapshot(expected / path)
        print(
            "WHEEL_CODEX_CONFIGURED_SCOPED_ARCHIVE_PASS"
            if configured
            else "WHEEL_CODEX_SCOPED_LOCAL_ARCHIVE_PASS",
            flush=True,
        )


def crash_scope(test_binary, decode_binary, cli, legacy, parent):
    with tempfile.TemporaryDirectory(prefix="memory-codex-first-", dir=parent) as folder:
        root = Path(folder)
        inputs = root / "input"
        inputs.mkdir(mode=0o700)
        alpha, rows = source(inputs, "alpha")
        fixed = inputs / "rollout-synthetic.jsonl"
        alpha.rename(fixed)
        beta, _ = source(inputs, "beta")
        seed_file = seed(root / "seed", legacy, fixed, beta)
        marker = root / "scoped-codex-test-marker"
        marker.write_text(MARKER)
        marker.chmod(0o600)
        db = root / "data/conversations.sqlite"
        oracle = root / "oracle"
        for path in (db, oracle / "data/conversations.sqlite"):
            path.parent.mkdir(mode=0o700, parents=True)
            shutil.copyfile(seed_file, path)
            path.chmod(0o600)
        old = packet_for(fixed)["fingerprint"]
        tail = copy.deepcopy(rows[-1])
        tail["timestamp"] = "2026-01-01T12:00:03.123Z"
        tail["payload"]["id"] = "strict-crash-suffix"
        write(fixed, rows + [tail])
        before = snapshot(db)

        def attempt(**flags):
            packet = packet_for(fixed, decode_binary=decode_binary, **flags)
            return launch(test_binary, root, packet | {"append_from": old, "scoped_local": True})

        process = attempt(wait=True)
        try:
            await_staged(process, root)
            assert snapshot(db) == before
            with fixed.open("ab") as stream:
                stream.write(b"\n")
            (root / "fixture-resume").touch()
            assert complete(process) == {"refused": True}
            assert snapshot(db) == before
        finally:
            if process.poll() is None:
                process.kill()
                process.wait()
            reset_signals(root)

        process = attempt(wait=True)
        try:
            await_staged(process, root)
            assert snapshot(db) == before
            process.kill()
            process.communicate(timeout=15)
            assert process.returncode == -9 and snapshot(db) == before
        finally:
            if process.poll() is None:
                process.kill()
                process.wait()
            reset_signals(root)

        expected, _ = run(legacy, oracle, "collect", "codex", fixed, audited=False)
        assert expected["imported_conversations"] == 1
        after = snapshot(oracle / "data/conversations.sqlite")
        process = attempt(wait_after_commit=True)
        try:
            await_staged(process, root, marker="fixture-committed")
            assert snapshot(db) == after
            process.kill()
            stdout, _ = process.communicate(timeout=15)
            assert process.returncode == -9 and "CODEX_FIRST_RESULT" not in stdout
        finally:
            if process.poll() is None:
                process.kill()
                process.wait()
        replay, _ = run(cli, root, "collect", "codex", fixed, audited=False, no_node=True)
        assert replay["unchanged"] and snapshot(db) == after
        print("CODEX_SCOPED_LOCAL_CRASH_EXACT_PASS", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("native", type=Path)
    parser.add_argument("pure", type=Path)
    parser.add_argument("--audit-command", type=Path, required=True)
    parser.add_argument("--work-parent", type=Path, default=Path("/tmp"))
    parser.add_argument("--test-executable", type=Path)
    parser.add_argument("--configured", action="store_true")
    parser.add_argument("--decode-binary", type=Path)
    args = parser.parse_args()
    smoke(
        args.native.resolve(),
        args.pure.resolve(),
        args.audit_command.resolve(),
        args.work_parent.resolve(),
        configured=args.configured,
    )
    if args.test_executable is not None:
        if args.decode_binary is None:
            parser.error("--test-executable requires --decode-binary")
        crash_scope(
            args.test_executable.resolve(),
            args.decode_binary.resolve(),
            args.native.resolve(),
            args.pure.resolve(),
            args.work_parent.resolve(),
        )
