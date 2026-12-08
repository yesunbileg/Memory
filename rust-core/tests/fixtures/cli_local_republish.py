"""Synthetic installed-layout probe for the ordinary local republish route."""
import fcntl
import json
import os
import shlex
import shutil
import sqlite3
import subprocess
import sys
import tempfile
from contextlib import closing
from pathlib import Path

from ai_memory.store import Store

tmp = tempfile.TemporaryDirectory(prefix="native-republish-")
probe = Path(tmp.name)
binary = probe / "ai-memory"
shutil.copy2(sys.argv[1], binary)
python = str(Path(sys.executable).parent / "python")
marker = probe / "compat"
shim = probe / "ai-memory-python"
shim.write_text(
    "#!/bin/sh\nprintf compat >> " + shlex.quote(str(marker))
    + "\nexec " + shlex.quote(python) + ' -m ai_memory "$@"\n'
)
shim.chmod(0o700)
env = {"PATH": "/usr/bin:/bin", "HOME": str(probe), "LC_ALL": "C.UTF-8"}

def seed(path, *, docs=False, retired=False):
    with Store(path) as store:
        store.set_setting("notebook_id", "synthetic-notebook")
        if docs:
            store.set_setting("docs_web_session", True)
        db = store.connection
        db.executemany(
            "INSERT INTO segments(id,state,created_at,revision) VALUES (?,?,?,?)",
            [
                ("SEG-001", "retired" if retired else "sealed", "synthetic", 2),
                ("SEG-002", "sealed", "synthetic", 4),
            ],
        )
        db.executemany("INSERT INTO source_map VALUES(?,?,?)",
                       [("SEG-001", "source1", 2), ("SEG-002", "source2", 4)])
        db.executemany(
            "INSERT INTO sync_jobs(segment_id,revision,title,stage,new_source_id,next_attempt,error)"
            " VALUES (?, ?, ?, ?, ?, 123, 'synthetic')",
            [
                ("SEG-001", 1, "synthetic", "done", "receipt1"),
                ("SEG-001", 2, "synthetic", "missing", "receipt2"),
                ("SEG-002", 4, "synthetic", "missing", "receipt3"),
            ],
        )
        db.executemany(
            "INSERT INTO checkpoints VALUES(?,'synthetic')",
            [("remote-absence:SEG-001:2",), ("remote-absence:SEG-001:3",),
             ("remote-absence:SEG-002:4",), ("unrelated",)],
        )
        db.commit()

def result(argv, db):
    p = subprocess.run([*argv, "--db", str(db), "republish", "SEG-001"],
                       env=env, cwd=probe, capture_output=True, timeout=20)
    return p.returncode, p.stdout, p.stderr

def rows(path):
    with closing(sqlite3.connect(path)) as db:
        return [
            db.execute(sql).fetchall() for sql in (
                "SELECT * FROM segments ORDER BY id",
                "SELECT * FROM source_map ORDER BY segment_id",
                "SELECT * FROM sync_jobs ORDER BY id",
                "SELECT * FROM checkpoints ORDER BY key",
                "SELECT * FROM source_receipts ORDER BY source_id",
            )
        ]

def compare(db, oracle, exit_code, *, fallback=False):
    assert not marker.exists()
    value = result([str(binary)], db)
    assert value == result([python, "-m", "ai_memory"], oracle), value
    assert value[0] == exit_code
    assert rows(db) == rows(oracle)
    assert marker.exists() == fallback
    marker.unlink(missing_ok=True)
    return json.loads(value[1])

original = probe / "native.sqlite"
oracle = probe / "oracle.sqlite"
seed(original)
seed(oracle)
assert compare(original, oracle, 0)["republish_authorized"] == "SEG-001"
assert compare(original, oracle, 1)["error"]["code"] == "invalid_configuration"

for name, options in {
    "docs": {"docs": True},
    "retired": {"retired": True},
}.items():
    db = probe / (name + ".sqlite")
    copied = probe / (name + "-oracle.sqlite")
    seed(db, **options)
    seed(copied, **options)
    before = rows(db)
    compare(db, copied, 1, fallback=(name == "docs"))
    assert rows(db) == before

locked = probe / "locked.sqlite"
seed(locked)
before = rows(locked)
lock = locked.with_name(locked.name + ".sync.lock")
with lock.open("a") as handle:
    lock.chmod(0o600)
    fcntl.flock(handle.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
    compare(locked, locked, 1)
assert rows(locked) == before
print("5 installed-layout cases passed: authorization, repeated refusal, Docs fallback, retired, locked.")
