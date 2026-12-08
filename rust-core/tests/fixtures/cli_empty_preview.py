"""Check a paired-wheel ai-memory ELF against the portable preview oracle.

Run as the archive's non-root owner with a private TMPDIR and pass the path to
the installed ai-memory executable. The synthetic test does not use services.
"""
import json
import tempfile
import os
import shlex
import shutil
import sqlite3
import subprocess
import sys
from pathlib import Path

from ai_memory.store import SCHEMA, Store
from ai_memory.revisions import _REVISION_SCHEMA

venv = Path(sys.executable).parent / "python"
scratch = tempfile.TemporaryDirectory(prefix="preview-native-")
directory = Path(scratch.name)
bin_dir = directory / "bin"
bin_dir.mkdir(mode=0o700)
binary = bin_dir / "ai-memory"
shutil.copy2(sys.argv[1], binary)
marker = directory / "fallback"
shim = bin_dir / "ai-memory-python"
shim.write_text(
    "#!/bin/sh\nprintf called >> " + shlex.quote(str(marker))
    + "\nexec " + shlex.quote(str(venv)) + ' -m ai_memory "$@"\n'
)
shim.chmod(0o700)
env = {"PATH": "/usr/bin:/bin", "HOME": str(directory), "LC_ALL": "C.UTF-8"}
archive = directory / "canonical.sqlite"
empty, dot, other = "synthetic-empty", "synthetic-dot", "synthetic-other"
with Store(archive) as store:
    store.connection.executemany(
        "INSERT INTO conversations (id,platform,external_id,account,models) VALUES (?,?,?,?,?)",
        [(empty, "codex", "empty", "local", "[]"),
         (dot, "chatgpt", "dot:synthetic", "local", "[]"),
         (other, "codex", "other", "local", "[]")],
    )
    store.connection.execute(
        "INSERT INTO messages (id,conversation_id,native_id,sequence,role,kind,text,content_hash)"
        " VALUES ('m', ?, 'turn', 1, 'user', 'text', 'synthetic', 'example')",
        (dot,),
    )
    store.connection.commit()

def run(executable, db, id_):
    p = subprocess.run([*executable, "--db", str(db), "preview", id_], env=env,
                       cwd=directory, capture_output=True, timeout=15)
    return p.returncode, p.stdout, p.stderr

def verify(db, id_, fallback, expected_exit=None):
    assert not marker.exists()
    portable = run([str(venv), "-m", "ai_memory"], db, id_)
    native = run([str(binary)], db, id_)
    assert native == portable, (id_, native, portable)
    if expected_exit is not None:
        assert native[0] == expected_exit, native
    if fallback:
        assert marker.read_text() == "called"
        marker.unlink()
    else:
        assert not marker.exists()
    return json.loads(native[1])

assert verify(archive, dot, False, 0)["segments"] == []
assert verify(archive, empty, False, 0)["segments"] == []
assert verify(archive, "missing", False, 1)["error"]["code"] == "invalid_configuration"
assert verify(directory / "absent.sqlite", "missing", False, 1)["error"]["code"] == "archive_not_found"

with sqlite3.connect(archive) as db:
    db.execute("UPDATE messages SET conversation_id=? WHERE id='m'", (other,))
assert len(verify(archive, other, True, 0)["segments"]) == 1
assert verify(archive, empty, True, 0)["segments"] == []

noncanonical = directory / "noncanonical.sqlite"
schema = SCHEMA.replace("UNIQUE(conversation_id,sequence)\n);", "UNIQUE(conversation_id,sequence)\n) WITHOUT ROWID;")
assert schema != SCHEMA
db = sqlite3.connect(noncanonical)
with db:
    db.execute("PRAGMA journal_mode=WAL")
    db.executescript(schema + _REVISION_SCHEMA + "PRAGMA user_version=3;")
    db.execute(
        "INSERT INTO conversations(id,platform,external_id,account,models) VALUES (?, 'chatgpt', 'dot:synthetic', 'local', '[]')",
        (dot,),
    )
db.close()
noncanonical.chmod(0o600)
assert verify(noncanonical, dot, True, 1)["error"]
print("7 checks passed: two empty, missing ID, missing DB, nonempty, unrelated pending, WITHOUT ROWID.")
