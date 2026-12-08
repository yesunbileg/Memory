"""Installed ELF OpenCode strict append versus a Python-only wheel."""

import argparse
import json
import os
import shutil
import sqlite3
import subprocess
import tempfile
from contextlib import closing
from pathlib import Path

from check_isolated_bound_append import snapshot
from check_wheel_codex_first_collect import AUDITED_CONSOLE

AUDIT = AUDITED_CONSOLE.replace("--private-codex-first", "--private-opencode-json").replace(
    "memory-codex-first-executable", "memory-opencode-json-executable"
)


# Independently distinguish a real Node fallback from a decoder attempt.
AUDIT = AUDIT.replace(
    '    if event == "subprocess.Popen" and "--private-opencode-json"',
    '    if event == "subprocess.Popen" and "--disable-warning=ExperimentalWarning" in args[1]:\n'
    '        events.append("node")\n'
    '    if event == "subprocess.Popen" and "--private-opencode-json"',
)


def collect(command, cwd, source, *, audit=False, no_node=False):
    env = {k: v for k, v in os.environ.items() if k not in {"PYTHONPATH", "AI_MEMORY_DB"}}
    if no_node:
        env["PATH"] = str(cwd / "deliberately-missing")
        assert shutil.which("node", path=env["PATH"]) is None
    args = ["collect", "opencode", source]
    argv = [command.with_name("python"), "-c", AUDIT, command, *args] if audit else [command, *args]
    done = subprocess.run(argv, cwd=cwd, env=env, text=True, capture_output=True, timeout=30)
    assert done.returncode == 0, (done.stdout, done.stderr)
    return json.loads(done.stdout), json.loads(done.stderr) if audit else []


def write(path, value):
    path.write_text(json.dumps(value, ensure_ascii=False), encoding="utf-8")
    path.chmod(0o600)


def turn(storage, name, clock, text):
    msg = f"msg_{name}"
    write(
        storage / "message/ses_source" / f"{msg}.json",
        {"id": msg, "sessionID": "ses_source", "role": "user", "time": {"created": clock}},
    )
    parts = storage / "part" / msg
    parts.mkdir(mode=0o700, exist_ok=True)
    path = parts / "prt_text.json"
    write(path, {"id": "prt_text", "messageID": msg, "type": "text", "text": text})
    return path


def fixture(root):
    storage = root / "Монгол 🦀" / "storage"
    for part in ("session/demo", "message/ses_source", "part"):
        loc = storage / part
        loc.mkdir(mode=0o700, parents=True, exist_ok=True)
        for path in loc.parents:
            if path == root:
                break
            path.chmod(0o700)
    source = storage / "session/demo/ses_source.json"
    data = {
        "id": "ses_source",
        "title": "Synthetic checkpoint Монгол",
        "directory": "/synthetic/project",
        "projectID": "demo",
        "time": {"created": 1000, "updated": 2000},
    }
    write(source, data)
    first = turn(storage, "one", 1000, "Initial synthetic Монгол 🧪\r\n")
    return storage, source, data, first


def sqlite_fixture(root, version):
    root.mkdir(mode=0o700)
    path = root / "opencode.db"
    with closing(sqlite3.connect(path)) as db, db:
        assert db.execute("PRAGMA journal_mode=DELETE").fetchone() == ("delete",)
        db.executescript("""
            CREATE TABLE project(id TEXT, worktree TEXT);
            INSERT INTO project VALUES ('p', '/synthetic/project');
        """)
        if version == 1:
            db.executescript("""
                CREATE TABLE session(id TEXT,project_id TEXT,parent_id TEXT,slug TEXT,
                  directory TEXT,title TEXT,version TEXT,summary_additions INTEGER,
                  summary_deletions INTEGER,summary_files INTEGER,time_created INTEGER,time_updated INTEGER);
                CREATE TABLE message(id TEXT,session_id TEXT,time_created INTEGER,time_updated INTEGER,data TEXT);
                CREATE TABLE part(id TEXT,message_id TEXT,session_id TEXT,time_created INTEGER,time_updated INTEGER,data TEXT);
                INSERT INTO session VALUES ('ses_donor','p',NULL,'','/synthetic/project','SQLite v1','1',NULL,NULL,NULL,1000,2000);
            """)
        else:
            db.executescript("""
                CREATE TABLE session_v2(id TEXT,project_id TEXT,parent_id TEXT,slug TEXT,
                  directory TEXT,title TEXT,version TEXT,summary_additions INTEGER,
                  summary_deletions INTEGER,summary_files INTEGER,cost REAL,tokens_input INTEGER,
                  tokens_output INTEGER,tokens_reasoning INTEGER,model TEXT,agent TEXT,
                  time_created INTEGER,time_updated INTEGER);
                CREATE TABLE session_message(id TEXT,session_id TEXT,type TEXT,seq INTEGER,
                  time_created INTEGER,time_updated INTEGER,data TEXT);
                INSERT INTO session_v2 VALUES ('ses_donor','p',NULL,'','/synthetic/project','SQLite v2',
                  '2',NULL,NULL,NULL,0,0,0,0,NULL,NULL,1000,2000);
            """)
        if version == 2:
            db.execute(
                "UPDATE session_v2 SET model=?",
                [json.dumps({"id": "donor model 🧪", "providerID": "synthetic"})],
            )
        if version == 1:
            db.execute("UPDATE session SET directory=''")
    path.chmod(0o600)
    sqlite_turn(path, version, 1)
    return path


def sqlite_turn(path, version, ordinal):
    mid = f"msg_native_{ordinal}"
    now = ordinal * 1000
    text = f"Synthetic SQLite {version} message {ordinal} Монгол 🧪\r\n"
    role = "user" if ordinal == 1 else "assistant"
    with closing(sqlite3.connect(path)) as db, db:
        if version == 1:
            data = {
                "role": role,
                "modelID": "donor model 🧪",
                "id": mid,
                "sessionID": "ses_donor",
                # Embedded projection timestamps may disagree with SQL order.
                "time": {"created": now if ordinal == 1 else 900, "updated": now + 22},
            }
            db.execute(
                "INSERT INTO message VALUES (?,?,?,?,?)",
                (mid, "ses_donor", now, now, json.dumps(data)),
            )
            for suffix, content in (("b", " e\u0301\x00"), ("a", text)):
                pid = f"prt_{ordinal}_{suffix}"
                db.execute(
                    "INSERT INTO part VALUES (?,?,?,?,?,?)",
                    (
                        pid,
                        mid,
                        "ses_donor",
                        now,
                        now + 30,
                        json.dumps(
                            {
                                "type": "text",
                                "text": content,
                                "id": pid,
                                "messageID": mid,
                                "time": {"updated": now + 42},
                            }
                        ),
                    ),
                )
            db.execute("UPDATE session SET time_updated=?", (now + 1000,))
        else:
            data = (
                {"text": text}
                if role == "user"
                else {
                    "content": [
                        {"type": "text", "text": text, "time_updated": now + 42},
                        {"type": "text", "text": " e\u0301\x00", "time": {"updated": now + 30}},
                    ],
                    "model": {"id": "donor model 🧪", "providerID": "synthetic"},
                    "time": {"created": 400, "updated": now + 21},
                }
            )
            db.execute(
                "INSERT INTO session_message VALUES (?,?,?,?,?,?,?)",
                (
                    mid,
                    "ses_donor",
                    role,
                    ordinal,
                    now if ordinal == 1 else 500,
                    now,
                    json.dumps(data),
                ),
            )
            db.execute("UPDATE session_v2 SET time_updated=?", (now + 1000,))


def run(native, legacy, root, audit_command=None):
    from ai_memory.store import Store

    with tempfile.TemporaryDirectory(prefix="memory-wheel-opencode-", dir=root) as temp:
        tmp = Path(temp)
        storage, source, info, first = fixture(tmp)
        relative_db = Path("data/conversations.sqlite")

        def pair(label, *, bound=False, restored=False):
            a, b = tmp / f"{label}-native", tmp / f"{label}-legacy"
            for location in (a, b):
                (location / "data").mkdir(mode=0o700, parents=True)
            with Store(a / relative_db) as store:
                if bound:
                    store.set_setting("notebook_id", "synthetic-bound-only")
                if restored:
                    store.set_setting("restored_from", {"archive_instance_id": "a" * 32})
                    store.set_setting("archive_instance_id", "b" * 32)
            shutil.copyfile(a / relative_db, b / relative_db)
            (b / relative_db).chmod(0o600)
            return a, b

        audit = audit_command or native
        observed = pair("audited")
        public = pair("public") if audit_command else None
        bound = pair("bound", bound=True)

        def compare(
            pair,
            native_command,
            *,
            rust=False,
            inspect=False,
            unchanged=False,
            no_node=False,
            native_no_node=False,
            used_node=False,
        ):
            a, b = pair
            x = collect(native_command, a, source, audit=inspect, no_node=no_node or native_no_node)
            y = collect(legacy, b, source, no_node=no_node)
            events = (["node"] if used_node else []) + (["sealed-native-exec"] if rust else [])
            assert x == (y[0], events if inspect else []), (x, y)
            assert x[0]["unchanged"] is unchanged, x
            assert snapshot(a / relative_db) == snapshot(b / relative_db)

        # A valid multipart message with a Unicode title, emoji, raw CRLF
        # and a distinct earliest lexical filename vs chronological order.
        original = json.loads(first.read_bytes())
        first.unlink()
        first = first.with_name("prt_01.json")
        original["id"] = "prt_01"
        original["time"] = {"updated": 1555}
        write(first, original)
        write(
            first.with_name("prt_02.json"),
            {
                "id": "prt_02",
                "messageID": "msg_one",
                "type": "text",
                "text": "\t🦀 combining e\u0301\x00",
                "updatedAt": 1567,
            },
        )

        for state in ("first", "append", "replay", "content-edit"):
            if state == "append":
                info["time"]["updated"] = 4000
                write(source, info)
                turn(storage, "a_two", 3000, "Native append Монгол 🦀")
            if state == "content-edit":
                payload = json.loads(first.read_bytes())
                payload["text"] = "Python-only content edit"
                write(first, payload)
            if public:
                compare(
                    public,
                    native,
                    unchanged=state == "replay",
                    no_node=state == "replay",
                    native_no_node=state in {"first", "append"},
                )
            compare(
                observed,
                audit,
                inspect=True,
                rust=state in {"first", "append"},
                unchanged=state == "replay",
                no_node=state == "replay",
                native_no_node=state in {"first", "append"},
                used_node=state == "content-edit",
            )
        compare(bound, audit, inspect=True, used_node=True)
        compare(pair("restored", restored=True), audit, inspect=True, used_node=True)
        for reason in ("locale-sort", "clock-tie", "hidden-part", "duplicate-key"):
            selection = tmp / reason
            selection.mkdir(mode=0o700)
            project, source, _, part = fixture(selection)
            if reason == "locale-sort":
                write(
                    part.with_name("prt_A.json"), {"id": "prt_A", "type": "text", "text": "Order "}
                )
            elif reason == "clock-tie":
                turn(project, "two", 1000, "Tied sort clock")
            elif reason == "hidden-part":
                write(
                    part.with_name("prt_hidden.json"),
                    {
                        "id": "prt_hidden",
                        "type": "text",
                        "text": "DO NOT IMPORT",
                        "visibility": "hidden",
                    },
                )
            else:
                text = part.read_text()
                part.write_text(text[:-1] + ', "text": "Node duplicate scalar"}')
            compare(pair(reason), audit, inspect=True, rust=True, used_node=True)
        for version in (1, 2):
            source = sqlite_fixture(tmp / f"SQLite donor 🧪 v{version}", version)
            observed = pair(f"sqlite-v{version}-audited")
            public = pair(f"sqlite-v{version}-public") if audit_command else None
            for state in ("first", "append", "replay"):
                if state == "append":
                    sqlite_turn(source, version, 2)
                if public:
                    compare(
                        public,
                        native,
                        unchanged=state == "replay",
                        no_node=state == "replay",
                        native_no_node=state in {"first", "append"},
                    )
                compare(
                    observed,
                    audit,
                    inspect=True,
                    rust=True,
                    unchanged=state == "replay",
                    no_node=state == "replay",
                    native_no_node=state in {"first", "append"},
                )
            if version == 1:
                for location in observed:
                    with Store(location / relative_db, existing=True) as store:
                        store.connection.execute(
                            "INSERT INTO checkpoints VALUES ('message-alias:synthetic','private')"
                        )
                        store.connection.commit()
                compare(observed, audit, inspect=True, unchanged=True, no_node=True)
                compare(pair("sqlite-bound", bound=True), audit, inspect=True, used_node=True)
                with closing(sqlite3.connect(source)) as donor:
                    assert donor.execute("PRAGMA journal_mode=WAL").fetchone() == ("wal",)
                assert not source.with_name("opencode.db-wal").exists()
                # A header-only WAL-mode image is ineligible even without
                # companions. The legacy Node reader may create empty ones.
                a, _ = pair("sqlite-wal-closed")
                result, events = collect(audit, a, source, audit=True)
                assert events == ["node"] and result["imported_conversations"] == 1
                # Pin an open read snapshot so both legacy paths see the
                # identical WAL inode in their existing stat receipts.
                with closing(sqlite3.connect(source)) as donor:
                    donor.execute("BEGIN")
                    assert donor.execute("SELECT count(*) FROM session").fetchone() == (1,)
                    assert source.with_name("opencode.db-wal").is_file()
                    compare(pair("sqlite-wal-active"), audit, inspect=True, used_node=True)
        for version in (1, 2):
            source = sqlite_fixture(tmp / f"sqlite-private-unknown-{version}", version)
            sqlite_turn(source, version, 2)
            with closing(sqlite3.connect(source)) as donor, donor:
                table = "message" if version == 1 else "session_message"
                row = donor.execute(f"SELECT data FROM {table} WHERE id='msg_native_2'").fetchone()
                data = json.loads(row[0])
                data["visibility"] = "hidden"
                donor.execute(
                    f"UPDATE {table} SET data=? WHERE id='msg_native_2'", [json.dumps(data)]
                )
            owner_pair = pair(f"sqlite-private-hidden-{version}")
            compare(owner_pair, audit, inspect=True, rust=True, used_node=True)
            assert "message 2" not in repr(snapshot(owner_pair[0] / relative_db))
        print("WHEEL_ORDINARY_OPENCODE_APPEND_PASS", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("native", type=Path)
    parser.add_argument("legacy", type=Path)
    parser.add_argument("--audit-command", type=Path)
    parser.add_argument("--work-parent", type=Path, default=Path("/tmp"))
    args = parser.parse_args()
    run(
        args.native.resolve(),
        args.legacy.resolve(),
        args.work_parent.resolve(),
        args.audit_command.resolve() if args.audit_command else None,
    )
