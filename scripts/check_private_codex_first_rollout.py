"""Real Node collector + Rust WAL first-intake prerequisite on disposable default archives."""

import argparse
import copy
import hashlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

from check_isolated_bound_append import snapshot

HELPER = "import_writer::codex_first_rollout::smoke_codex_first_rollout_helper"
MARKER = "memory-codex-first-test-only"
ORIGINAL = [
    {
        "timestamp": "2026-01-01T12:00:00Z",
        "type": "session_meta",
        "payload": {"id": "closed-private-codex", "cwd": "/synthetic/project", "model": "model-v3"},
    },
    {
        "timestamp": "2026-01-01T12:00:01Z",
        "type": "response_item",
        "payload": {
            "type": "message",
            "role": "user",
            "id": "question",
            "content": [{"type": "input_text", "text": "Synthetic question Монгол 🦀 \x00"}],
        },
    },
    {
        "timestamp": "2026-01-01T12:00:02Z",
        "type": "response_item",
        "payload": {
            "type": "message",
            "role": "assistant",
            "id": "answer",
            "content": [{"type": "output_text", "text": 'Synthetic answer\nquoted: "value"'}],
        },
    },
]


def launch_env():
    return {**os.environ, "PYTHONPATH": str(Path(__file__).resolve().parent.parent / "src")}


def packet_for(file, *, normalized=True, wait=False, wait_after_commit=False, decode_binary=None):
    from ai_memory.collectors import collect
    from ai_memory.importer import _fingerprint

    def witness():
        return _fingerprint("codex", file, file, file.name, False), hashlib.sha256(
            file.read_bytes(),
        ).hexdigest()

    fingerprint, content = witness()
    records = collect("codex", file, account="local", _index={}) if normalized else None
    if normalized and decode_binary is not None:
        from ai_memory.rust_codex_first import _native_codex_records
        from ai_memory.rust_sync_finish_cleanup import _seal_packet

        executable = _seal_packet(decode_binary.read_bytes(), "test-codex-decode")
        try:
            os.fchmod(executable, 0o500)
            native = _native_codex_records(executable, file, fingerprint, content)
            assert native == records, "Native decoded transcript differs from the Node projection"
            records = native
        finally:
            os.close(executable)
    assert witness() == (fingerprint, content), "collector source changed"
    return {
        "fingerprint": fingerprint,
        "content_sha256": content,
        "normalized": records,
        "wait_after_writes": wait,
        "wait_after_commit": wait_after_commit,
    }


def response(text):
    prefix = "CODEX_FIRST_RESULT "
    lines = [line for line in text.splitlines() if prefix in line]
    assert len(lines) == 1, text
    return json.loads(lines[0].split(prefix, 1)[1])


def launch(executable, cwd, body):
    process = subprocess.Popen(
        [executable, "--ignored", "--exact", HELPER, "--nocapture"],
        cwd=cwd,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        env=launch_env(),
    )
    process.stdin.write(json.dumps(body, ensure_ascii=False))
    process.stdin.close()
    process.stdin = None
    return process


def complete(process):
    stdout, stderr = process.communicate(timeout=20)
    assert process.returncode == 0, stdout + stderr
    return response(stdout)


def oracle_collect(cwd, source):
    env = launch_env()
    env.pop("AI_MEMORY_DB", None)
    completed = subprocess.run(
        [sys.executable, "-m", "ai_memory", "collect", "codex", source],
        env=env,
        cwd=cwd,
        check=True,
        capture_output=True,
        text=True,
        timeout=30,
    )
    return json.loads(completed.stdout)


def await_staged(process, cwd, marker="fixture-writes-staged"):
    deadline = time.monotonic() + 15
    while not (cwd / marker).exists():
        if process.poll() is not None:
            stdout, stderr = process.communicate()
            raise AssertionError(f"candidate exited before staged writes: {stdout}\n{stderr}")
        assert time.monotonic() < deadline, "timed out before staged writes"
        time.sleep(0.01)


def reset_signals(cwd):
    (cwd / "fixture-writes-staged").unlink(missing_ok=True)
    (cwd / "fixture-resume").unlink(missing_ok=True)


def refuse_after_source_change(
    executable, cwd, source, db, baseline, *, append_from=None, decode_binary=None
):
    request = packet_for(source, wait=True, decode_binary=decode_binary)
    if append_from is not None:
        request["append_from"] = append_from
    process = launch(executable, cwd, request)
    try:
        await_staged(process, cwd)
        assert snapshot(db) == baseline
        with source.open("ab") as stream:
            stream.write(b"\n")
        (cwd / "fixture-resume").touch()
        assert complete(process) == {"refused": True}
        assert snapshot(db) == baseline
    finally:
        if process.poll() is None:
            process.kill()
            process.wait()
        reset_signals(cwd)


def kill_before_commit(
    executable, cwd, source, db, baseline, *, append_from=None, decode_binary=None
):
    request = packet_for(source, wait=True, decode_binary=decode_binary)
    if append_from is not None:
        request["append_from"] = append_from
    process = launch(executable, cwd, request)
    try:
        await_staged(process, cwd)
        assert snapshot(db) == baseline
        process.kill()
        process.communicate(timeout=15)
        assert process.returncode == -9
        assert snapshot(db) == baseline
    finally:
        if process.poll() is None:
            process.kill()
            process.wait()
        reset_signals(cwd)


def private_archives(root):
    from ai_memory.store import Store

    (root / "data").mkdir(mode=0o700)
    (root / "input").mkdir(mode=0o700)
    db = root / "data/conversations.sqlite"
    with Store(db) as store:
        store.connection.execute(
            "INSERT INTO settings VALUES ('codex_first_test_marker',?)",
            [json.dumps(MARKER)],
        )
        store.connection.commit()
    db.chmod(0o600)
    oracle = root / "python-oracle"
    (oracle / "data").mkdir(mode=0o700, parents=True)
    oracle_db = oracle / "data/conversations.sqlite"
    shutil.copyfile(db, oracle_db)
    oracle_db.chmod(0o600)
    return db, oracle, oracle_db


def canonical_source(root):
    source = root / "input/rollout-synthetic.jsonl"
    source.write_text(
        "".join(json.dumps(row, ensure_ascii=False) + "\n" for row in ORIGINAL),
        encoding="utf-8",
    )
    source.chmod(0o600)
    return source


def lose_ack_after_commit(executable, parent, decode_binary=None):
    with tempfile.TemporaryDirectory(prefix="memory-codex-first-", dir=parent) as temp:
        root = Path(temp)
        db, oracle, oracle_db = private_archives(root)
        source = canonical_source(root)
        assert oracle_collect(oracle, source)["imported_conversations"] == 1
        child = launch(
            executable,
            root,
            packet_for(source, wait_after_commit=True, decode_binary=decode_binary),
        )
        try:
            await_staged(child, root, marker="fixture-committed")
            assert snapshot(db) == snapshot(oracle_db)
            child.kill()
            stdout, _ = child.communicate(timeout=15)
            assert child.returncode == -9 and "CODEX_FIRST_RESULT" not in stdout
        finally:
            if child.poll() is None:
                child.kill()
                child.wait()
        committed = snapshot(db)
        assert committed == snapshot(oracle_db)
        receipt = complete(launch(executable, root, packet_for(source, normalized=False)))
        assert receipt == oracle_collect(oracle, source) and receipt["unchanged"]
        assert snapshot(db) == committed == snapshot(oracle_db)


def run(executable, parent, decode_binary=None):
    repo = Path(__file__).resolve().parent.parent
    parent = parent.resolve()
    with tempfile.TemporaryDirectory(prefix="memory-codex-first-", dir=parent) as temp:
        root = Path(temp)
        db, oracle, oracle_db = private_archives(root)
        baseline = snapshot(db)
        source = root / "input/rollout-synthetic.jsonl"
        shutil.copyfile(repo / "tests/fixtures/codex-visible.jsonl", source)
        source.chmod(0o600)
        aliased = packet_for(source)
        assert any(m.get("native_aliases") for c in aliased["normalized"] for m in c["messages"])
        assert complete(launch(executable, root, aliased)) == {"refused": True}
        assert snapshot(db) == baseline

        canonical_source(root)
        fixture = packet_for(source, decode_binary=decode_binary)
        assert len(fixture["normalized"]) == 1
        assert all(not m.get("native_aliases") for m in fixture["normalized"][0]["messages"])
        refuse_after_source_change(
            executable, root, source, db, baseline, decode_binary=decode_binary
        )
        kill_before_commit(executable, root, source, db, baseline, decode_binary=decode_binary)

        before_contents = source.read_bytes()
        python = oracle_collect(oracle, source)
        rust = complete(launch(executable, root, packet_for(source, decode_binary=decode_binary)))
        assert rust == python and rust["imported_conversations"] == 1
        committed = snapshot(db)
        expected = snapshot(oracle_db)
        assert committed == expected, [
            k for k in committed[2] if committed[2][k] != expected[2].get(k)
        ]
        assert source.read_bytes() == before_contents
        replay = complete(launch(executable, root, packet_for(source, normalized=False)))
        assert replay == oracle_collect(oracle, source) and replay["unchanged"]
        assert snapshot(db) == committed == snapshot(oracle_db)

        append_from = packet_for(source)["fingerprint"]
        new_record = copy.deepcopy(ORIGINAL[-1])
        new_record["payload"]["id"] = "third"
        new_record["timestamp"] = "2026-01-01T12:00:03.078Z"
        with source.open("a") as stream:
            stream.write(json.dumps(new_record) + "\n")
        assert complete(launch(executable, root, packet_for(source, normalized=False))) == {
            "refused": True,
        }
        assert snapshot(db) == committed

        refuse_after_source_change(
            executable,
            root,
            source,
            db,
            committed,
            append_from=append_from,
            decode_binary=decode_binary,
        )
        kill_before_commit(
            executable,
            root,
            source,
            db,
            committed,
            append_from=append_from,
            decode_binary=decode_binary,
        )
        appended = oracle_collect(oracle, source)
        request = packet_for(source, wait_after_commit=True, decode_binary=decode_binary) | {
            "append_from": append_from
        }
        child = launch(executable, root, request)
        try:
            await_staged(child, root, marker="fixture-committed")
            assert snapshot(db) == snapshot(oracle_db)
            child.kill()
            stdout, _ = child.communicate(timeout=15)
            assert child.returncode == -9 and "CODEX_FIRST_RESULT" not in stdout
        finally:
            if child.poll() is None:
                child.kill()
                child.wait()
        assert appended["imported_conversations"] == 1
        receipt = complete(
            launch(
                executable,
                root,
                packet_for(source, decode_binary=decode_binary) | {"replay_only": True},
            )
        )
        assert receipt == oracle_collect(oracle, source) and receipt["unchanged"]
        assert snapshot(db) == snapshot(oracle_db)
    lose_ack_after_commit(executable, parent, decode_binary)
    print(
        "PRIVATE_CODEX_FIRST_ROLLOUT_PASS: real Node + ordinary default Python collect parity; fingerprint/SHA, both SIGKILL boundaries, exact advancing-clock append and parse-less replay",
        flush=True,
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--test-executable", type=Path, required=True)
    parser.add_argument("--work-parent", type=Path, required=True)
    parser.add_argument("--decode-binary", type=Path)
    args = parser.parse_args()
    run(
        args.test_executable.resolve(),
        args.work_parent,
        args.decode_binary.resolve() if args.decode_binary else None,
    )


if __name__ == "__main__":
    main()
