import hashlib
import json
import sys
from pathlib import Path

import pytest
from test_store import conversation

from ai_memory.archive_files import backup_archive
from ai_memory.cli import main
from ai_memory.store import Store


def make_backup(tmp_path):
    source = tmp_path / "synthetic-live.sqlite"
    snapshot = tmp_path / "closed portable #[synthetic].sqlite"
    with Store(source) as store:
        conversation_id = store.ingest(conversation())
        backup_archive(store, snapshot)
    return snapshot, conversation_id


def executable(tmp_path, code):
    binary = tmp_path / "EXPLICIT_PRIVATE_BINARY_NAME"
    binary.write_text(f"#!{sys.executable}\n{code}\n")
    binary.chmod(0o700)
    return binary


def cli(snapshot, binary, *params):
    return main(["rust-catalog", "--snapshot", str(snapshot), "--rust-bin", str(binary), *params])


def test_cli_explicit_bridge_keeps_archive_order_and_does_not_open_default_db(
    tmp_path, capsys, monkeypatch
):
    snapshot, cid = make_backup(tmp_path)
    original = hashlib.sha256(snapshot.read_bytes()).hexdigest()
    unwanted = tmp_path / "should-not-exist.sqlite"
    monkeypatch.setenv("AI_MEMORY_DB", str(unwanted))
    item = {"id": cid, "epoch_seconds": -0.5, "message_count": 1, "revision": 1}
    response = {"schema_version": 3, "page_version": 1, "items": [item], "has_more": False}
    binary = executable(
        tmp_path,
        f"""
import os, sys
assert sys.argv[1:] == {["--snapshot", str(snapshot), "--chronological", "--limit", "1"]!r}
assert not sys.stdin.read()
assert 'AI_MEMORY_DB' not in os.environ
print({json.dumps(response)!r})
""",
    )
    assert cli(snapshot, binary, "--limit", "1") == 0
    captured = capsys.readouterr()
    assert json.loads(captured.out) == response
    assert not captured.err
    assert not unwanted.exists()
    assert hashlib.sha256(snapshot.read_bytes()).hexdigest() == original
    assert not any(Path(str(snapshot) + s).exists() for s in ("-wal", "-shm", "-journal"))


@pytest.mark.parametrize(
    ("child_code", "wanted"),
    [
        (
            "import sys; print('unsupported_timestamp', file=sys.stderr); sys.exit(1)",
            "unsupported_timestamp",
        ),
        (
            "import sys; print('EXPLICIT_PRIVATE_BINARY_NAME', file=sys.stderr); sys.exit(1)",
            "rust_process_failed",
        ),
        ("print('not JSON synthetic private pathname')", "rust_invalid_response"),
        ("print('x' * (128 * 1024))", "rust_output_too_large"),
        ("import sys; sys.stderr.write('x' * (128 * 1024)); sys.exit(1)", "rust_output_too_large"),
        ('print(\'{\\"schema_version\\":3,\\"schema_version\\":3}\')', "rust_invalid_response"),
    ],
)
def test_child_errors_are_bounded_and_do_not_echo_output_or_paths(
    tmp_path, capsys, child_code, wanted
):
    snapshot, _ = make_backup(tmp_path)
    binary = executable(tmp_path, child_code)
    assert cli(snapshot, binary) == 1
    result = capsys.readouterr()
    assert json.loads(result.out)["error"]["code"] == wanted
    assert "EXPLICIT_PRIVATE_BINARY_NAME" not in result.out + result.err
    assert str(snapshot) not in result.out + result.err
    assert "synthetic private pathname" not in result.out + result.err


def test_bridge_rejects_sidecar_before_running_child(tmp_path, capsys):
    snapshot, _ = make_backup(tmp_path)
    Path(str(snapshot) + "-wal").touch()
    marker = tmp_path / "child-was-started"
    binary = executable(tmp_path, f"from pathlib import Path; Path({str(marker)!r}).touch()")
    assert cli(snapshot, binary) == 1
    assert json.loads(capsys.readouterr().out)["error"]["code"] == "snapshot_required"
    assert not marker.exists()


def test_timeout_reaps_child_and_never_reports_partial_success(tmp_path, capsys, monkeypatch):
    import os

    from ai_memory import rust_catalog

    snapshot, _ = make_backup(tmp_path)
    pid_file = tmp_path / "pid"
    binary = executable(
        tmp_path,
        f"""
import os, time
from pathlib import Path
Path({str(pid_file)!r}).write_text(str(os.getpid()))
print('partial output', flush=True)
time.sleep(15)
""",
    )
    monkeypatch.setattr(rust_catalog, "_TIMEOUT", 0.8)
    assert cli(snapshot, binary) == 1
    captured = capsys.readouterr()
    assert json.loads(captured.out)["error"]["code"] == "rust_timeout"
    assert not captured.err
    assert "partial output" not in captured.out
    pid = int(pid_file.read_text())
    with pytest.raises(ProcessLookupError):
        os.kill(pid, 0)


@pytest.mark.parametrize(
    "defect", ["extra", "unordered", "duplicate", "float_counts", "future", "short_more"]
)
def test_malformed_versioned_pages_are_rejected(tmp_path, capsys, defect):
    snapshot, _ = make_backup(tmp_path)
    items = [
        {"id": "CX-0000000000000001", "epoch_seconds": 10.0, "message_count": 0, "revision": 1},
        {"id": "CX-0000000000000002", "epoch_seconds": 9.0, "message_count": 1, "revision": 2},
    ]
    page = {"schema_version": 3, "page_version": 1, "items": items, "has_more": False}
    if defect == "extra":
        items[0]["private"] = "SYNTHETIC_SECRET_FIELD"
    elif defect == "unordered":
        items.reverse()
    elif defect == "duplicate":
        items[1]["id"] = items[0]["id"]
    elif defect == "float_counts":
        items[0]["message_count"] = 0.0
    elif defect == "future":
        page["page_version"] = 2
    elif defect == "short_more":
        page["has_more"] = True
    binary = executable(tmp_path, f"print({json.dumps(page)!r})")
    assert cli(snapshot, binary) == 1
    result = capsys.readouterr()
    assert json.loads(result.out)["error"]["code"] == "rust_invalid_response"
    assert "SYNTHETIC_SECRET_FIELD" not in result.out + result.err
