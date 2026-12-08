"""Synthetic command-level Python reference receipts for migration lane 03.

No installed launcher ownership or Rust parity is established by this test.
The portable Python source is the oracle; provider operations are faked.
"""

import base64
import hashlib
import json
import os
import shutil
import sqlite3
import stat
import subprocess
import sys
from contextlib import closing
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[1]
DB = "archive.sqlite"
FIXTURE = ROOT / "tests" / "fixtures" / "codex-visible.jsonl"

# Directly call the Python CLI, not the Rust-first installed entrypoint.
# Guard Python's Internet socket/DNS operations as defense in depth.
PYTHON_REFERENCE = """
import os
import socket
import sys
from pathlib import Path

def offline(event, args):
    if event in {"socket.getaddrinfo", "socket.gethostbyname", "socket.gethostbyaddr"}:
        raise AssertionError("unexpected DNS")
    if event == "socket.connect" and args[0].family in {socket.AF_INET, socket.AF_INET6}:
        raise AssertionError("unexpected Internet connection")

sys.addaudithook(offline)
from ai_memory import gateway, notebook
from ai_memory.cli import main

def event(name):
    with Path("provider-events.jsonl").open("a", encoding="utf-8") as stream:
        stream.write(name + "\\n")

class FakeNotebook:
    def __init__(self, notebook_id, storage_path):
        event("open")
        assert notebook_id == "synthetic-notebook"
        assert os.environ["BASELINE_PROVIDER_MODE"] in {"success", "auth_required"}

    async def list_sources(self):
        event("list_sources")
        if os.environ["BASELINE_PROVIDER_MODE"] == "auth_required":
            raise notebook.NotebookLMError("Safe failure message", "auth_required")
        return []

    async def close(self):
        event("close")

gateway.NotebookLMAdapter = FakeNotebook
notebook.NotebookLMAdapter = FakeNotebook
raise SystemExit(main())
"""


def digest(data):
    return hashlib.sha256(data).hexdigest()


def encoded(value):
    if isinstance(value, bytes):
        return {"blob_sha256": digest(value), "bytes": len(value)}
    return value


def logical_rows(path):
    # The subprocess must have closed its database. Immutable reads must
    # never silently ignore a nonempty WAL or hot rollback journal.
    for suffix in ("-wal", "-journal"):
        sidecar = Path(str(path) + suffix)
        assert not sidecar.exists() or sidecar.stat().st_size == 0
    with closing(sqlite3.connect(path.as_uri() + "?mode=ro&immutable=1", uri=True)) as db:
        assert db.execute("PRAGMA quick_check").fetchall() == [("ok",)]
        tables = {}
        for (name,) in db.execute(
            "SELECT name FROM sqlite_schema WHERE type='table' ORDER BY name"
        ):
            cursor = db.execute('SELECT * FROM "' + name.replace('"', '""') + '"')
            rows = []
            for row in cursor:
                # Do not persist even the generated synthetic receipt key.
                if name == "settings" and row[0] == "receipt_key":
                    row = (row[0], {"sha256": digest(row[1].encode())})
                rows.append([encoded(value) for value in row])
            tables[name] = {
                "columns": [column[0] for column in cursor.description],
                "rows": sorted(rows, key=lambda row: json.dumps(row, sort_keys=True)),
            }
        return {
            "user_version": db.execute("PRAGMA user_version").fetchone()[0],
            "tables": tables,
        }


def snapshot(root):
    files = {}
    for path in sorted(root.rglob("*")):
        assert not path.is_symlink()
        mode = stat.S_IMODE(path.stat().st_mode)
        if path.is_file():
            data = path.read_bytes()
            files[path.relative_to(root).as_posix()] = {
                "mode": mode,
                "bytes": len(data),
                "sha256": digest(data),
            }
        elif path.is_dir():
            files[path.relative_to(root).as_posix()] = {"mode": mode, "directory": True}
        else:
            pytest.fail("Unexpected non-regular synthetic filesystem entry")
    database = root / DB
    return {
        "files": files,
        "logical": logical_rows(database) if database.exists() else None,
    }


def prepare(root):
    root.mkdir(mode=0o700)
    (root / "home").mkdir(mode=0o700)
    (root / "tmp").mkdir(mode=0o700)


def environment(root, provider):
    node = shutil.which("node")
    assert node, "Node.js 24+ is required for the existing synthetic Codex adapter"
    return {
        "HOME": str(root / "home"),
        "XDG_CONFIG_HOME": str(root / "home" / "config"),
        "XDG_DATA_HOME": str(root / "home" / "data"),
        "XDG_CACHE_HOME": str(root / "home" / "cache"),
        "TMPDIR": str(root / "tmp"),
        "PATH": os.pathsep.join((str(Path(node).parent), os.defpath)),
        "PYTHONPATH": str(ROOT / "src"),
        "PYTHONDONTWRITEBYTECODE": "1",
        "PYTHONUTF8": "1",
        "TZ": "UTC",
        "LC_ALL": "C.UTF-8",
        "BASELINE_PROVIDER_MODE": provider,
    }


def validate(receipt, expected_exit, expected_error=None):
    assert receipt["exit"] == expected_exit, f"Unexpected exit: {receipt['case']}"
    stdout = base64.b64decode(receipt["stdout_b64"], validate=True)
    stderr = base64.b64decode(receipt["stderr_b64"], validate=True)
    assert digest(stdout) == receipt["stdout_sha256"]
    assert digest(stderr) == receipt["stderr_sha256"]
    assert not stderr
    payload = json.loads(stdout)
    assert isinstance(payload, dict)
    if expected_error is not None:
        actual_error = payload.get("error") or payload.get("notebook", {}).get("error")
        assert actual_error["code"] == expected_error
    else:
        assert "error" not in payload
    return payload


def record(root, case, args, expected_exit=0, expected_error=None, provider="disabled"):
    before = snapshot(root)
    result = subprocess.run(
        [sys.executable, "-c", PYTHON_REFERENCE, *args],
        cwd=root,
        env=environment(root, provider),
        stdin=subprocess.DEVNULL,
        capture_output=True,
        timeout=150,
        check=False,
    )
    receipt = {
        "case": case,
        "argv": args,
        "exit": result.returncode,
        "stdout_b64": base64.b64encode(result.stdout).decode("ascii"),
        "stderr_b64": base64.b64encode(result.stderr).decode("ascii"),
        "stdout_sha256": digest(result.stdout),
        "stderr_sha256": digest(result.stderr),
        "before": before,
        "after": snapshot(root),
    }
    payload = validate(receipt, expected_exit, expected_error)
    return receipt, payload


def non_database_changes(receipt):
    before, after = (receipt[phase]["files"] for phase in ("before", "after"))
    # SQLite pager/header differences are retained in the raw receipt.
    # Only the closed primary DB's byte hash is exempt from read replay.
    # Its existence, size/mode changes, and all sidecars remain observable.
    changes = {}
    for path in before.keys() | after.keys():
        old, new = before.get(path), after.get(path)
        if path == DB and old is not None and new is not None:
            old = {key: value for key, value in old.items() if key != "sha256"}
            new = {key: value for key, value in new.items() if key != "sha256"}
        if old != new:
            changes[path] = [old, new]
    return changes


def compare_read_replay(specs, reference, replay):
    names = [spec[0] for spec in specs]
    assert len(set(names)) == len(names)
    assert [row["case"] for row in reference] == names
    assert [row["case"] for row in replay] == names
    for spec, expected, actual in zip(specs, reference, replay, strict=True):
        case, args, exit_code, error = spec
        for receipt in (expected, actual):
            assert receipt["case"] == case
            assert receipt["argv"] == args
            validate(receipt, exit_code, error)
            assert receipt["before"]["logical"] == receipt["after"]["logical"]
            assert not non_database_changes(receipt)
        for key in ("exit", "stdout_b64", "stderr_b64"):
            assert actual[key] == expected[key], f"Replay mismatch: {case}/{key}"
        assert actual["before"]["logical"] == expected["before"]["logical"]
        assert actual["after"]["logical"] == expected["after"]["logical"]


def write_receipts(path, receipts):
    path.write_text(json.dumps(receipts, ensure_ascii=False, indent=2), encoding="utf-8")
    path.chmod(0o600)


def test_reference_record_and_read_replay(tmp_path):
    root = tmp_path / "reference"
    prepare(root)
    shutil.copyfile(FIXTURE, root / "rollout.jsonl")
    args = ["--db", DB]
    records = []

    def run(case, *command):
        receipt, payload = record(root, case, [*args, *command])
        records.append(receipt)
        return payload

    assert run("init", "init")["conversations"] == 0
    imported = run("collect", "collect", "codex", "rollout.jsonl")
    assert imported["imported_conversations"] == 1
    chat_id = imported["conversation_ids"][0]
    repeated = run("collect-repeat", "collect", "codex", "rollout.jsonl")
    assert repeated["unchanged"] is True
    for receipt in records[1:]:
        tables = receipt["after"]["logical"]["tables"]
        assert len(tables["conversations"]["rows"]) == 1
        assert len(tables["messages"]["rows"]) == 5
        assert "DO NOT IMPORT" not in json.dumps(tables["messages"])
    built = run("build", "build", "--output", "segments")
    assert built["segments"]
    for segment_id in built["segments"]:
        assert (root / "segments" / f"{segment_id}.md").is_file()

    # Replay against an identical seed, not a fresh independently randomized DB.
    other = tmp_path / "replay"
    shutil.copytree(root, other)
    specs = [
        ("status", [*args, "status"], 0, None),
        ("show", [*args, "show", chat_id], 0, None),
        ("auto-status", [*args, "auto", "status"], 0, None),
        ("missing-status", ["--db", "missing.sqlite", "status"], 1, "archive_not_found"),
        ("unbound-ask", [*args, "ask", "Synthetic question"], 1, "not_configured"),
    ]

    def read_suite(directory):
        return [
            record(directory, case, command, exit_code, error)[0]
            for case, command, exit_code, error in specs
        ]

    reference = read_suite(root)
    replay = read_suite(other)
    write_receipts(tmp_path / "reference.json", records + reference)
    write_receipts(tmp_path / "replay.json", replay)
    compare_read_replay(specs, reference, replay)
    assert not (root / "provider-events.jsonl").exists()
    assert not (other / "provider-events.jsonl").exists()


def test_fake_provider_reference_records_real_local_effects(tmp_path):
    root = tmp_path / "provider"
    prepare(root)
    args = ["--db", DB]
    init, _ = record(root, "bind", [*args, "init", "--notebook-id", "synthetic-notebook"])
    success, payload = record(root, "check-success", [*args, "check"], provider="success")
    assert payload["notebook"]["connected"] is True
    failed, payload = record(
        root, "check-auth", [*args, "check"], 1, "auth_required", provider="auth_required"
    )
    assert payload["notebook"]["connected"] is False
    assert (root / "provider-events.jsonl").read_text().splitlines() == [
        "open",
        "list_sources",
        "close",
        "open",
        "list_sources",
        "close",
    ]
    assert not (root / "home" / ".config" / "BraveSoftware").exists()
    write_receipts(tmp_path / "fake-provider.json", [init, success, failed])


def test_replay_rejects_missed_cases_and_same_unexpected_failure():
    specs = [("must-succeed", ["status"], 0, None)]
    failure = {
        "case": "must-succeed",
        "argv": ["status"],
        "exit": 127,
    }
    with pytest.raises(AssertionError):
        compare_read_replay(specs, [failure], [failure])
    with pytest.raises(AssertionError):
        compare_read_replay(specs, [], [])
