"""Unflagged installed closed SQLite directory append; never run compatibility."""
import hashlib
import json
import os
from pathlib import Path
import shutil
import sqlite3
import subprocess
from contextlib import closing

import pytest


@pytest.mark.skipif(not os.environ.get("AI_MEMORY_C02_CLI_ELF"), reason="requires exact CLI ELF")
@pytest.mark.parametrize("version", [1, 2])
def test_single_closed_directory_append(tmp_path, version):
    binary = Path(os.environ["AI_MEMORY_C02_CLI_ELF"])
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir(mode=0o700)
    command = bin_dir / "ai-memory"
    shutil.copy2(binary, command)
    sentinel = bin_dir / "ai-memory-python"
    sentinel.write_text("#!/bin/sh\nprintf 'compatibility invoked\\n' >&2\nexit 72\n")
    sentinel.chmod(0o700)
    home = tmp_path / "home"
    home.mkdir(mode=0o700)
    env = {"HOME": str(home), "XDG_CONFIG_HOME": str(home), "XDG_DATA_HOME": str(home), "PATH": str(bin_dir)}
    def run(*args):
        return subprocess.run([command, *args], cwd=tmp_path, env=env, capture_output=True, timeout=12)
    assert run("init").returncode == 0
    root = tmp_path / "donor"
    root.mkdir(mode=0o700)
    donor = root / "opencode.db"
    with closing(sqlite3.connect(donor)) as db, db:
        db.execute("CREATE TABLE project(id TEXT,worktree TEXT)")
        if version == 1:
            db.executescript("""CREATE TABLE session(id TEXT,project_id TEXT,parent_id TEXT,slug TEXT,directory TEXT,
            title TEXT,version TEXT,summary_additions INTEGER,summary_deletions INTEGER,
            summary_files INTEGER,time_created INTEGER,time_updated INTEGER);
          CREATE TABLE message(id TEXT,session_id TEXT,time_created INTEGER,time_updated INTEGER,data TEXT);
          CREATE TABLE part(id TEXT,message_id TEXT,session_id TEXT,time_updated INTEGER,data TEXT);
          INSERT INTO session(id,title,directory,time_created,time_updated)
          VALUES ('ses_synthetic','synthetic','/synthetic',1000,2000);""")
        else:
            db.executescript("""CREATE TABLE session_v2(id TEXT,project_id TEXT,parent_id TEXT,slug TEXT,
              directory TEXT,title TEXT,version TEXT,summary_additions INTEGER,summary_deletions INTEGER,
              summary_files INTEGER,cost REAL,tokens_input INTEGER,tokens_output INTEGER,tokens_reasoning INTEGER,
              model TEXT,agent TEXT,time_created INTEGER,time_updated INTEGER);
              CREATE TABLE session_message(id TEXT,session_id TEXT,type TEXT,seq INTEGER,
                time_created INTEGER,time_updated INTEGER,data TEXT);
              INSERT INTO session_v2(id,title,directory,time_created,time_updated)
              VALUES ('ses_synthetic','synthetic','/synthetic',1000,2000);""")
    donor.chmod(0o600)
    def append(n):
        with closing(sqlite3.connect(donor)) as db, db:
            mid, clock = f"msg_{n:03}", 1000 + n * 1000
            role = "user" if n == 1 else "assistant"
            text = f"synthetic turn {n}"
            if version == 1:
                db.execute("UPDATE session SET time_updated=?", [clock])
                db.execute("INSERT INTO message VALUES (?,?,?,?,?)", (mid, "ses_synthetic", clock, None,
                    json.dumps({"role": role})))
                db.execute("INSERT INTO part VALUES (?,?,?,?,?)", (f"prt_{n:03}", mid, "ses_synthetic", None,
                    json.dumps({"type": "text", "text": text})))
            else:
                db.execute("UPDATE session_v2 SET time_updated=?", [clock])
                db.execute("INSERT INTO session_message VALUES (?,?,?,?,?,?,?)",
                    (mid, "ses_synthetic", role, n, clock, None,
                     json.dumps({"text": text} if role == "user" else {"content": [{"type": "text", "text": text}]})))
    archive = tmp_path / "data/conversations.sqlite"
    def rows():
        with closing(sqlite3.connect(archive)) as db:
            return [db.execute(f"SELECT * FROM {t} ORDER BY {key}").fetchall() for t, key in
                    [("conversations", "id"), ("messages", "conversation_id,sequence"),
                     ("checkpoints", "key"), ("settings", "key")]]
    def receipt():
        st = donor.stat()
        return hashlib.sha256(json.dumps([[str(donor), st.st_ino, st.st_size, st.st_mtime_ns, st.st_ctime_ns]]).encode()).hexdigest()
    def check_receipt():
        with closing(sqlite3.connect(archive)) as db:
            assert db.execute("SELECT key,value FROM checkpoints WHERE key NOT GLOB 'message-version:*'").fetchall() == [(f"opencode:local:{root}", receipt())]
    def collect(unchanged):
        got = run("collect", "opencode", root.name)
        assert got.returncode == 0 and not got.stderr, (got.returncode, got.stdout, got.stderr)
        result = json.loads(got.stdout)
        assert result["unchanged"] is unchanged
        assert result["imported_conversations"] == int(not unchanged)
        return result
    append(1)
    initial = collect(False)
    check_receipt()
    before = rows()
    collect(True)
    assert rows() == before
    append(2)
    assert collect(False) == initial
    check_receipt()
    after = rows()
    assert len(after[1]) == 2 and after[1][0] == before[1][0]
    with closing(sqlite3.connect(archive)) as db:
        assert db.execute("SELECT native_id,sequence FROM messages ORDER BY sequence").fetchall() == [("msg_001",1),("msg_002",2)]
    collect(True)
    assert rows() == after
    # A mixed directory has no authority to enter this single-donor writer.
    append(3)
    mixed = root / "storage"
    mixed.mkdir(mode=0o700)
    refused = run("collect", "opencode", root.name)
    assert refused.returncode == 72 and b"compatibility invoked" in refused.stderr
    assert rows() == after
    mixed.rmdir()
    # A former multi-session ownership ledger is not a singleton append even
    # if today's donor decodes to one session. Preserve the pre-mutation fallback.
    with closing(sqlite3.connect(archive)) as db, db:
        db.execute("INSERT INTO conversations(id, external_id, platform, account, models) "
                   "VALUES('synthetic-other', 'other', 'opencode', 'local', '[]')")
    before_unowned = rows()
    refused = run("collect", "opencode", root.name)
    assert refused.returncode == 72 and b"compatibility invoked" in refused.stderr
    assert rows() == before_unowned
    with closing(sqlite3.connect(archive)) as db, db:
        db.execute("DELETE FROM conversations WHERE id='synthetic-other'")
    assert rows() == after
    # A changed historical message must not be appended or silently retried.
    with closing(sqlite3.connect(donor)) as db, db:
        if version == 1:
            db.execute("UPDATE part SET data=? WHERE id='prt_001'", [json.dumps({"type": "text", "text": "edited prefix"})])
        else:
            db.execute("UPDATE session_message SET data=? WHERE id='msg_001'", [json.dumps({"text": "edited prefix"})])
    refused = run("collect", "opencode", root.name)
    assert refused.returncode == 1 and b"compatibility invoked" not in refused.stderr
    assert json.loads(refused.stdout)["error"]["code"] == "opencode_scope_refused"
    assert rows() == after
