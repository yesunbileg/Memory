"""Black-box capture through the installed wheel's real Chromium launcher."""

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


def test_installed_gemini_capture_without_python(tmp_path):
    installed = os.environ.get("AI_MEMORY_PAIRED_WHEEL_BIN")
    if not installed:
        pytest.skip("requires installed paired wheel")
    cli = Path(installed) / "ai-memory"
    assert cli.read_bytes()[:4] == b"\x7fELF"
    db = tmp_path / "gemini.sqlite"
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
    assert "--ordinary-native-stdio" in launcher.read_text()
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

    def message(turn, role, text, part):
        return {
            "role": role,
            "content": text,
            "createdAt": None,
            "model": None,
            "parts": [{"id": f"p-{part}", "type": "text", "text": text}],
            "metadata": {"id": f"{turn}:{role}"},
        }

    def packet(account, *, appended=False):
        messages = [
            message("r_initial", "user", "Сайн уу?", 1),
            message("r_initial", "assistant", "Synthetic answer.", 2),
        ]
        if appended:
            messages += [message("r_suffix", "user", "Exact suffix", 3)]
        return {
            "adapter": "gemini",
            "source": "gemini-web",
            "archive_instance_id": archive,
            "conversations": [{
                "externalId": "synthetic-conversation",
                "title": "Synthetic Gemini",
                "createdAt": None,
                "updatedAt": 1700000100000 if appended else 1700000000000,
                "model": None,
                "provider": "google",
                "messages": messages,
                "metadata": {
                    "url": "https://gemini.google.com/app/synthetic-conversation",
                    "accountId": account,
                },
            }],
        }

    session = "gemini-session-" + "1" * 64
    account = "gemini-account-" + "2" * 64
    first, suffix, other = packet(session), packet(session, appended=True), packet(account)
    oracle_path = tmp_path / "oracle.sqlite"

    def snapshot(path):
        with closing(sqlite3.connect(path)) as conn:
            return tuple(conn.execute(sql).fetchall() for sql in (
                "SELECT * FROM conversations ORDER BY id",
                "SELECT * FROM messages ORDER BY conversation_id,sequence",
                "SELECT * FROM checkpoints ORDER BY key",
            ))

    with closing(sqlite3.connect(db)) as conn:
        assert conn.execute("PRAGMA journal_mode").fetchone() == ("wal",)
    with Store(oracle_path) as oracle:
        oracle.set_setting("archive_instance_id", archive)
        for payload, expected in [
            (first, {"created": 1, "updated": 0, "unchanged": 0}),
            (first, {"created": 0, "updated": 0, "unchanged": 1}),
            (suffix, {"created": 0, "updated": 1, "unchanged": 0}),
            (other, {"created": 1, "updated": 0, "unchanged": 0}),
        ]:
            receipt = {"conversations": 1, **expected}
            assert capture(payload) == receipt
            assert save_packet(oracle, payload) == receipt
            assert snapshot(db) == snapshot(oracle_path)

    baseline = snapshot(db)
    assert len(baseline[0]) == 2 and len(baseline[1]) == 5
    with closing(sqlite3.connect(db)) as conn:
        accounts = conn.execute("SELECT platform, account FROM conversations ORDER BY account").fetchall()
    assert accounts == [("gemini", account), ("gemini", session)]
    assert capture({**first, "archive_instance_id": "0" * 32}) == {"error": "archive_changed"}
    assert capture(first, expected_origin=f"chrome-extension://{'b' * 32}/") == {"error": "unauthorized"}
    assert snapshot(db) == baseline

    # Positional IDs stay on the established writer. In this synthetic run it
    # is deliberately poisoned: once invoked, the launcher must not retry or
    # publish an acknowledgement for the unknown outcome.
    positional = packet(session)
    positional["conversations"][0]["externalId"] = "synthetic-positional"
    positional["conversations"][0]["metadata"]["url"] = "https://gemini.google.com/app/synthetic-positional"
    positional["conversations"][0]["messages"][0]["metadata"]["id"] = "record:1:user"
    # Mixed turn identity remains portable on first sight.
    data = json.dumps(positional).encode()
    declined = invoke(
        [launcher, origin], environment=poisoned,
        request=struct.pack("=I", len(data)) + data,
    )
    assert (declined.returncode, declined.stdout, declined.stderr) == (75, b"", b"")
    assert marker.read_text() == "Python started"
    assert snapshot(db) == baseline

    marker.unlink()
    # First import of this positional transcript intentionally remains portable.
    with Store(db) as portable, Store(oracle_path) as oracle:
        assert save_packet(portable, deepcopy(positional)) == save_packet(oracle, deepcopy(positional))
        assert save_packet(oracle, deepcopy(positional)) == {
            "conversations": 1, "created": 0, "updated": 0, "unchanged": 1
        }
    exact = snapshot(db)
    assert exact == snapshot(oracle_path)
    assert capture(positional) == {"conversations": 1, "created": 0, "updated": 0, "unchanged": 1}
    assert snapshot(db) == exact

    changed = deepcopy(positional)
    first_message = changed["conversations"][0]["messages"][0]
    first_message["content"] = first_message["parts"][0]["text"] = "Shifted positional turn"
    appended = deepcopy(positional)
    appended["conversations"][0]["messages"].append(message("r_new", "user", "new turn", 3))
    crossed = deepcopy(positional)
    crossed["conversations"][0]["metadata"]["accountId"] = "gemini-account-" + "3" * 64
    reordered = deepcopy(positional)
    reordered["conversations"][0]["messages"].reverse()
    advanced = deepcopy(positional)
    advanced["conversations"][0]["updatedAt"] += 1
    mixed = deepcopy(positional)
    stable_new = deepcopy(first["conversations"][0])
    stable_new["externalId"] = "synthetic-unseen-sibling"
    stable_new["metadata"]["url"] = "https://gemini.google.com/app/synthetic-unseen-sibling"
    mixed["conversations"].insert(0, stable_new)
    for not_exact in (changed, appended, crossed, reordered, advanced, mixed):
        data = json.dumps(not_exact).encode()
        declined = invoke(
            [launcher, origin], environment=poisoned,
            request=struct.pack("=I", len(data)) + data,
        )
        assert (declined.returncode, declined.stdout, declined.stderr) == (75, b"", b"")
        assert marker.read_text() == "Python started"
        marker.unlink()
        assert snapshot(db) == exact

    fully_positional = deepcopy(positional)
    thread = fully_positional["conversations"][0]
    thread["externalId"] = "synthetic-positional-first"
    thread["metadata"]["url"] = "https://gemini.google.com/app/synthetic-positional-first"
    thread["messages"][1]["metadata"]["id"] = "record:1:assistant"
    assert capture({**fully_positional, "archive_instance_id": "0" * 32}) == {"error": "archive_changed"}
    assert capture(fully_positional, expected_origin=f"chrome-extension://{'b' * 32}/") == {"error": "unauthorized"}
    assert snapshot(db) == exact
    first_write = {"conversations": 1, "created": 1, "updated": 0, "unchanged": 0}
    assert capture(fully_positional) == first_write
    with Store(oracle_path) as oracle:
        assert save_packet(oracle, deepcopy(fully_positional)) == first_write
    first_rows = snapshot(db)
    assert first_rows == snapshot(oracle_path)
    assert capture(fully_positional) == {"conversations": 1, "created": 0, "updated": 0, "unchanged": 1}
    assert snapshot(db) == first_rows

    edited_pair = deepcopy(fully_positional)
    item = edited_pair["conversations"][0]["messages"][0]
    item["content"] = item["parts"][0]["text"] = "Different turn"
    full_append = deepcopy(fully_positional)
    full_append["conversations"][0]["messages"].extend([
        message("record:2", "user", "Next", 3),
        message("record:2", "assistant", "Reply", 4),
    ])
    malformed = deepcopy(fully_positional)
    malformed["conversations"][0]["messages"][0]["metadata"]["id"] = "record:01:user"
    for candidate in (edited_pair, full_append, malformed):
        data = json.dumps(candidate).encode()
        declined = invoke(
            [launcher, origin], environment=poisoned,
            request=struct.pack("=I", len(data)) + data,
        )
        assert (declined.returncode, declined.stdout, declined.stderr) == (75, b"", b"")
        assert marker.read_text() == "Python started"
        marker.unlink()
        assert snapshot(db) == first_rows

    def positional_thread(name):
        record = deepcopy(fully_positional["conversations"][0])
        record["externalId"] = name
        record["metadata"]["url"] = f"https://gemini.google.com/app/{name}"
        return record

    batch = {
        **fully_positional,
        "conversations": [
            positional_thread("synthetic-batch-a"),
            positional_thread("synthetic-batch-b"),
        ],
    }
    mixed_presence = {
        **batch,
        "conversations": [
            positional_thread("synthetic-batch-c"),
            positional_thread("synthetic-batch-a"),
        ],
    }
    with Store(oracle_path) as oracle:
        for payload, created, unchanged in ((batch, 2, 0), (batch, 0, 2), (mixed_presence, 1, 1)):
            receipt = {"conversations": 2, "created": created, "updated": 0, "unchanged": unchanged}
            assert capture(payload) == receipt
            assert save_packet(oracle, deepcopy(payload)) == receipt
            assert snapshot(db) == snapshot(oracle_path)

    batch_baseline = snapshot(db)
    assert capture({**batch, "archive_instance_id": "0" * 32}) == {"error": "archive_changed"}
    assert capture(batch, expected_origin=f"chrome-extension://{'b' * 32}/") == {"error": "unauthorized"}
    # An earlier insert must roll back if a later sibling differs from the
    # archive. The poisoned compatibility worker cannot mask a partial write.
    rejected_sibling = deepcopy(batch["conversations"][1])
    altered = rejected_sibling["messages"][1]
    altered["content"] = altered["parts"][0]["text"] = "Shifted existing turn"
    rejected_batch = {
        **batch,
        "conversations": [
            positional_thread("synthetic-batch-rollback"),
            rejected_sibling,
        ],
    }
    duplicate = {**batch, "conversations": [batch["conversations"][0]] * 2}
    for candidate in (rejected_batch, duplicate):
        data = json.dumps(candidate).encode()
        declined = invoke(
            [launcher, origin], environment=poisoned,
            request=struct.pack("=I", len(data)) + data,
        )
        assert (declined.returncode, declined.stdout, declined.stderr) == (75, b"", b"")
        assert marker.read_text() == "Python started"
        marker.unlink()
        assert snapshot(db) == batch_baseline

    # Explicitly disabled NotebookLM bindings may still import locally.
    for target in (db, oracle_path):
        with Store(target, existing=True) as owner:
            owner.set_setting("notebook_id", "synthetic-binding")
            owner.set_setting("tui_auto_sync", False)

    def binding_state(path):
        with closing(sqlite3.connect(path)) as owner:
            return (
                owner.execute("SELECT key,value FROM settings ORDER BY key").fetchall(),
                owner.execute(
                    "SELECT (SELECT count(*) FROM segments),"
                    "(SELECT count(*) FROM source_map),"
                    "(SELECT count(*) FROM sync_jobs),"
                    "(SELECT count(*) FROM registered_sources),"
                    "(SELECT count(*) FROM source_receipts)"
                ).fetchone(),
            )

    def configured_packet(name, selected_account=account, *, append=False):
        result = packet(selected_account, appended=append)
        thread = result["conversations"][0]
        thread["externalId"] = name
        thread["metadata"]["url"] = f"https://gemini.google.com/app/{name}"
        return result

    def must_remain_portable(payload):
        original_rows, original_binding = snapshot(db), binding_state(db)
        body = json.dumps(payload).encode()
        result = invoke(
            [launcher, origin], environment=poisoned,
            request=struct.pack("=I", len(body)) + body,
        )
        assert (result.returncode, result.stdout, result.stderr) == (75, b"", b"")
        assert marker.read_text() == "Python started"
        marker.unlink()
        assert snapshot(db) == original_rows
        assert binding_state(db) == original_binding

    original = binding_state(db)
    assert original[1] == (0, 0, 0, 0, 0)
    selected = configured_packet("synthetic-selected")
    assert capture(selected, expected_origin=f"chrome-extension://{'b' * 32}/") == {"error": "unauthorized"}
    assert capture({**selected, "archive_instance_id": "0" * 32}) == {"error": "archive_changed"}
    assert snapshot(db) == batch_baseline
    for payload, expected in (
        (selected, {"created": 1, "updated": 0, "unchanged": 0}),
        (selected, {"created": 0, "updated": 0, "unchanged": 1}),
        (configured_packet("synthetic-selected", append=True), {"created": 0, "updated": 1, "unchanged": 0}),
    ):
        receipt = {"conversations": 1, **expected}
        assert capture(payload) == receipt
        with Store(oracle_path, existing=True) as oracle:
            assert save_packet(oracle, deepcopy(payload)) == receipt
        assert snapshot(db) == snapshot(oracle_path)
        assert binding_state(db) == original

    must_remain_portable(configured_packet("synthetic-session-only", session))
    positional_selected = configured_packet("synthetic-selected-positional")
    for item in positional_selected["conversations"][0]["messages"]:
        item["metadata"]["id"] = "record:1:" + item["role"]
    must_remain_portable(positional_selected)
    selected_batch = deepcopy(batch)
    for item in selected_batch["conversations"]:
        item["metadata"]["accountId"] = account
    must_remain_portable(selected_batch)
    multi = configured_packet("synthetic-first-selected")
    multi["conversations"].extend(configured_packet("synthetic-second-selected")["conversations"])
    must_remain_portable(multi)

    with Store(db, existing=True) as owner:
        owner.set_setting("tui_auto_sync", True)
    must_remain_portable(configured_packet("synthetic-active"))
    with Store(db, existing=True) as owner:
        owner.set_setting("tui_auto_sync", False)
        with owner.connection:
            owner.connection.execute("INSERT INTO registered_sources VALUES ('synthetic-history')")
    must_remain_portable(configured_packet("synthetic-historical"))
