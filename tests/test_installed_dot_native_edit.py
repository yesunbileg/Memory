"""Black-box capture of an exact visible Dot edit through the installed Chromium launcher."""

from copy import deepcopy
import json
import os
import sqlite3
import struct
import subprocess
from contextlib import closing
from pathlib import Path

import pytest

from ai_memory.ingest import save_packet
from ai_memory.store import Store


def test_installed_visible_dot_edit_without_python(tmp_path):
    installed = os.environ.get("AI_MEMORY_PAIRED_WHEEL_BIN")
    if not installed:
        pytest.skip("requires installed paired wheel")
    cli = Path(installed) / "ai-memory"
    assert cli.read_bytes()[:4] == b"\x7fELF"
    db = tmp_path / "dot-edit.sqlite"
    profile = tmp_path / "synthetic-profile"
    env = {**os.environ, "HOME": str(tmp_path), "XDG_CONFIG_HOME": str(profile)}
    env.pop("PYTHONPATH", None)

    def invoke(argv, *, request=None, environment=env):
        return subprocess.run(
            list(map(str, argv)), cwd=tmp_path, env=environment,
            input=request, capture_output=True, timeout=15,
        )

    initialized = invoke([cli, "--db", db, "init"])
    assert initialized.returncode == 0, initialized.stderr
    ext = "a" * 32
    connected = invoke([cli, "--db", db, "connect", "--extension-id", ext, "--browser", "chromium"])
    assert connected.returncode == 0, connected.stderr
    descriptor = json.loads(Path(json.loads(connected.stdout)["connection_file"]).read_bytes())
    archive = descriptor["archive_instance_id"]
    manifest_path = profile / "chromium" / "NativeMessagingHosts" / (descriptor["native_host"] + ".json")
    manifest = json.loads(manifest_path.read_bytes())
    launcher = Path(manifest["path"])
    launcher_text = launcher.read_text()
    assert "--ordinary-native-stdio" in launcher_text and str(cli.parent.parent) in launcher_text
    origin = f"chrome-extension://{ext}/"
    assert manifest["allowed_origins"] == [origin]

    sentinel = tmp_path / "sentinel"
    sentinel.mkdir()
    marker = sentinel / "python-entry"
    (sentinel / "sitecustomize.py").write_text(
        "import os\nfrom pathlib import Path\n"
        "Path(os.environ['TEST_PYTHON_ENTRY_MARKER']).write_text('Python started')\n"
        "os._exit(72)\n"
    )
    poisoned = {**env, "PYTHONPATH": str(sentinel), "TEST_PYTHON_ENTRY_MARKER": str(marker)}

    def capture(packet, *, expected_origin=origin):
        data = json.dumps(packet, ensure_ascii=False).encode()
        result = invoke(
            [launcher, expected_origin], environment=poisoned,
            request=struct.pack("=I", len(data)) + data,
        )
        assert not marker.exists(), "installed launcher started the Python compatibility worker"
        assert (result.returncode, result.stderr) == (0, b""), result.stdout
        assert len(result.stdout) >= 4
        assert struct.unpack("=I", result.stdout[:4])[0] == len(result.stdout[4:])
        return json.loads(result.stdout[4:])

    room = "a" * 64 + "~" + "b" * 32
    packet = {
        "source": "dot-web",
        "adapter": "dot-web",
        "archive_instance_id": archive,
        "conversations": [{
            "provider": "openai",
            "externalId": "dot:" + room,
            "title": "Visible synthetic Dot",
            "createdAt": 1700000000000,
            "updatedAt": 1700000010000,
            "model": None,
            "metadata": {
                "accountId": "verified-account",
                "capturePrincipal": ["verified-user", "verified-account"],
                "url": "https://chatgpt.com/dots/" + room,
            },
            "messages": [{
                "role": "assistant",
                "content": "Visible original",
                "createdAt": 1700000000123,
                "updatedAt": 1700000000456,
                "model": None,
                "metadata": {"id": "opaque~stable-id"},
            }],
        }],
    }
    edit = deepcopy(packet)
    message = edit["conversations"][0]["messages"][0]
    message.update(content="Visible amended Монгол", updatedAt=1700000000457)

    def snapshot(path, *, checkpoint_rowids=True):
        with closing(sqlite3.connect(path)) as conn:
            return tuple(conn.execute(sql).fetchall() for sql in (
                "SELECT * FROM conversations ORDER BY id",
                "SELECT * FROM messages ORDER BY id",
                ("SELECT rowid,*" if checkpoint_rowids else "SELECT *")
                + " FROM checkpoints ORDER BY key",
                "SELECT * FROM segments ORDER BY id",
                "SELECT * FROM segment_messages ORDER BY segment_id,position",
                "SELECT * FROM outbound_revisions ORDER BY segment_id,revision",
                "SELECT * FROM source_receipts ORDER BY source_id",
            ))

    with Store(tmp_path / "oracle.sqlite") as oracle:
        oracle.set_setting("archive_instance_id", archive)
        initial = {"conversations": 1, "created": 1, "updated": 0, "unchanged": 0}
        assert capture(packet) == save_packet(oracle, packet) == initial
        assert snapshot(db) == snapshot(oracle.path)
        edited = {"conversations": 1, "created": 0, "updated": 1, "unchanged": 0}
        replayed = {"conversations": 1, "created": 0, "updated": 0, "unchanged": 1}
        assert capture(edit) == save_packet(oracle, edit) == edited
        assert snapshot(db) == snapshot(oracle.path)

        baseline = snapshot(db)
        assert capture(edit) == save_packet(oracle, edit) == replayed
        assert snapshot(db) == baseline
        # The pre-existing native replay is read-only, whereas Python
        # REPLACEs an identical checkpoint and allocates another rowid.
        assert snapshot(db, checkpoint_rowids=False) == snapshot(
            oracle.path, checkpoint_rowids=False,
        )
        assert capture(edit, expected_origin="chrome-extension://" + "b" * 32 + "/") == {
            "error": "unauthorized",
        }
        assert capture({**edit, "archive_instance_id": "0" * 32}) == {"error": "archive_changed"}
        tie = deepcopy(edit)
        tie["conversations"][0]["messages"][0]["content"] = "different at equal clock"
        data = json.dumps(tie, ensure_ascii=False).encode()
        selected = invoke(
            [launcher, origin], environment=poisoned,
            request=struct.pack("=I", len(data)) + data,
        )
        assert (selected.returncode, selected.stdout, selected.stderr) == (75, b"", b"")
        assert marker.read_text() == "Python started"
        assert snapshot(db) == baseline
