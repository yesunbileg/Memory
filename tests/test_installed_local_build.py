"""The installed native command privately exports clean, nonempty originals."""
import fcntl
import json
import os
import shutil
import sqlite3
import subprocess
from pathlib import Path

import pytest

from ai_memory.archive_files import export_segments
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from test_store import conversation


@pytest.mark.parametrize("warm", [False, True])
def test_default_local_build_exports_exact_v1_and_never_masks_or_mutates(tmp_path, warm):
    supplied = os.getenv("AI_MEMORY_PAIRED_WHEEL_BIN")
    if not supplied or os.geteuid() == 0:
        pytest.skip("requires the ordinary paired installed CLI")
    cli = Path(supplied) / "ai-memory"
    owned = tmp_path / "owner"
    owned.mkdir(mode=0o700)
    probe = tmp_path / "bin"
    probe.mkdir(mode=0o700)
    native = probe / "ai-memory"
    shutil.copy2(cli, native)
    assert native.read_bytes()[:4] == b"\x7fELF"
    shim = probe / "ai-memory-python"
    shim.write_text("#!/bin/sh\n: > fallback\nexit 77\n")
    shim.chmod(0o700)
    marker = owned / "fallback"
    db, oracle = owned / "archive.sqlite", owned / "reference.sqlite"

    with Store(db) as archive:
        first = conversation(external_id="first", title="Түүх \"quoted\"")
        first["account"] = "local-account-fixture"
        first["models"] = ["one", "two"]
        first["source_url"] = "https://example.invalid/local-source"
        first["messages"][0]["text"] = "text Ω\nsecond line"
        first["messages"].append({**first["messages"][0], "native_id": "backfilled",
                                   "sequence": 2, "role": "assistant", "kind": "thinking_summary",
                                   "text": "answer — хадгалагдсан"})
        second = conversation(external_id="dot:synthetic-room", platform="chatgpt")
        second["messages"][0]["text"] = "historical local-only Dot"
        archive.ingest(first)
        archive.ingest(second)
        assert SegmentBuilder(archive).build()
        connection = archive.connection
        segment, sid = connection.execute(
            "SELECT s.id, m.id FROM segments s JOIN segment_messages sm ON sm.segment_id=s.id "
            "JOIN messages m ON m.id=sm.message_id WHERE m.sequence=2"
        ).fetchone()
        dot_id = connection.execute(
            "SELECT m.id FROM messages m JOIN conversations c ON c.id=m.conversation_id "
            "WHERE c.external_id='dot:synthetic-room'"
        ).fetchone()[0]
        # Retain already-present historical Dot membership and swap first
        # conversation's arrival slots. Sequence remains canonical within it.
        connection.execute("UPDATE segment_messages SET position=2 WHERE segment_id=? AND position=0",
                           (segment,))
        connection.execute("UPDATE segment_messages SET position=0 WHERE message_id=?", (sid,))
        connection.execute("INSERT INTO segment_messages VALUES(?,?,1)", (segment, dot_id))
        connection.commit()
        exports = archive.workspace / "exports"
        if warm:
            exports.mkdir(mode=0o700, parents=True)
        with sqlite3.connect(oracle) as copy:
            connection.backup(copy)

    def dump(path):
        with sqlite3.connect(path) as connection:
            return tuple(connection.iterdump())

    initial = dump(db)
    with Store(oracle, existing=True) as reference:
        assert not SegmentBuilder(reference).build()
        expected = export_segments(reference, SegmentBuilder(reference))

    def run(*args):
        return subprocess.run([native, "--db", db, "build", *args], cwd=owned,
                              capture_output=True, timeout=15)

    conn = sqlite3.connect(db) if warm else None
    try:
        if conn is not None:
            conn.execute("SELECT id FROM segments").fetchall()
        result = run()
        assert result.returncode == 0, (result.stdout, result.stderr)
        assert not marker.exists()
        report = json.loads(result.stdout)
        assert report["segments"] == expected["segments"]
        actual = Path(report["output"])
        assert actual.parent == exports and actual.name.startswith("export-")
        assert actual.stat().st_mode & 0o777 == 0o700
        for name in report["segments"]:
            p = actual / f"{name}.md"
            assert p.stat().st_mode & 0o777 == 0o600
            assert p.read_bytes() == (Path(expected["output"]) / p.name).read_bytes()
            assert b"local-account-fixture" in p.read_bytes()
            assert b"historical local-only Dot" in p.read_bytes()
            assert b"archive_receipt:" not in p.read_bytes()
        assert dump(db) == initial
        assert sorted(exports.iterdir()) == [actual]

        # Both ordinary spellings publish an exact private export in the
        # selected parent without ever running the Python compatibility CLI.
        explicit = owned / "explicit exports"
        explicit.mkdir(mode=0o700)
        for name, options in [
            ("Гаралт", ("--output", str(explicit / "Гаралт"))),
            ("next=second", ("--output=explicit exports/next=second",)),
        ]:
            selected = explicit / name
            chosen = run(*options)
            assert chosen.returncode == 0, (chosen.stdout, chosen.stderr)
            assert not marker.exists()
            assert json.loads(chosen.stdout) == {
                "segments": expected["segments"], "output": str(selected)
            }
            assert selected.stat().st_mode & 0o777 == 0o700
            for key in expected["segments"]:
                path = selected / f"{key}.md"
                assert path.stat().st_mode & 0o777 == 0o600
                assert path.read_bytes() == (actual / path.name).read_bytes()
        nested = owned / "not-yet-created" / "second parent" / "output"
        chosen = run("--output", str(nested))
        assert chosen.returncode == 0, (chosen.stdout, chosen.stderr)
        assert not marker.exists()
        assert json.loads(chosen.stdout) == {
            "segments": expected["segments"], "output": str(nested)
        }
        for directory in (nested, nested.parent, nested.parent.parent):
            assert directory.stat().st_mode & 0o777 == 0o700
        for key in expected["segments"]:
            path = nested / f"{key}.md"
            assert path.stat().st_mode & 0o777 == 0o600
            assert path.read_bytes() == (actual / path.name).read_bytes()
        assert dump(db) == initial

        # The unsupported destinations reach the old owner before any native
        # effects. In particular a pre-existing empty directory is not taken
        # over; the real Python route has separate replacement semantics.
        occupied = explicit / "existing"
        occupied.mkdir(mode=0o700)
        initial_inode = occupied.stat().st_ino
        symlink = explicit / "symlink"
        symlink.symlink_to(occupied, target_is_directory=True)
        unsafe_parent = owned / "not-private"
        unsafe_parent.mkdir(mode=0o755)
        unsafe_parent.chmod(0o755)
        for unsupported in (
            occupied, explicit / "Гаралт", symlink,
            unsafe_parent / "missing" / "output",
        ):
            assert run("--output", str(unsupported)).returncode == 77
            assert marker.exists()
            marker.unlink()
        assert occupied.stat().st_ino == initial_inode and list(occupied.iterdir()) == []
        assert symlink.is_symlink()
        assert not (unsafe_parent / "missing").exists()
        assert sorted(p.name for p in explicit.iterdir()) == sorted(
            ["Гаралт", "next=second", "existing", "symlink"]
        )
        assert dump(db) == initial

        # A dirty archive outside the native refresh contract stays with the
        # incumbent owner even for an otherwise supported destination.
        with sqlite3.connect(db) as writer:
            writer.execute("UPDATE segments SET content_hash='' WHERE id=?", (segment,))
        assert run().returncode == 77 and marker.exists()
        marker.unlink()
        assert run("--output", str(explicit / "dirty")).returncode == 77
        assert marker.exists() and not (explicit / "dirty").exists()
        marker.unlink()
        dirty_tree = owned / "dirty-parent"
        assert run("--output", str(dirty_tree / "output")).returncode == 77
        assert marker.exists() and not dirty_tree.exists()
        assert sorted(exports.iterdir()) == [actual]
    finally:
        if conn is not None:
            conn.close()


@pytest.mark.parametrize(("schema", "mixed"), [(1, False), (2, False), (1, True), (2, True)])
def test_default_local_build_refreshes_sealed_history(tmp_path, schema, mixed):
    supplied = os.getenv("AI_MEMORY_PAIRED_WHEEL_BIN")
    if not supplied or os.geteuid() == 0:
        pytest.skip("requires the ordinary paired installed CLI")
    owner, probe = tmp_path / "owner", tmp_path / "bin"
    owner.mkdir(mode=0o700)
    probe.mkdir(mode=0o700)
    native = probe / "ai-memory"
    shutil.copy2(Path(supplied) / "ai-memory", native)
    assert native.read_bytes()[:4] == b"\x7fELF"
    fallback = probe / "ai-memory-python"
    fallback.write_text("#!/bin/sh\n: > fallback\nexit 77\n")
    fallback.chmod(0o700)
    source, oracle = owner / "archive.sqlite", owner / "reference.sqlite"
    sid = "SEG-000001"
    with Store(source) as archive:
        data = conversation(external_id="dot:historical-room", platform="chatgpt",
                            title='Монгол "одоогийн"')
        data["models"] = ["Uno", "Хоёр"]
        data["messages"][0]["text"] = "uno\x1cхоёр\x1dthree\x1efour\x1ffive\u00a0six"
        archive.ingest(data)
        db = archive.connection
        db.execute("INSERT INTO segments VALUES(?,?,?,?,?,?)",
                   (sid, "sealed", 3, "2025-01-01T00:00:00Z", "", 0))
        db.execute("INSERT INTO segment_messages SELECT ?,id,0 FROM messages", (sid,))
        db.execute("INSERT INTO segment_metadata SELECT ?,id,'{}' FROM conversations", (sid,))
        if mixed:
            regular = conversation(external_id="ordinary-local", platform="chatgpt",
                                   title="Conventional conversation")
            regular["messages"][0]["text"] = "password = 'fake-synthetic-q9rT53'"
            archive.ingest(regular)
            db.execute("INSERT INTO segment_messages SELECT ?,m.id,1 FROM messages m "
                       "JOIN conversations c ON c.id=m.conversation_id WHERE c.external_id=?",
                       (sid, "ordinary-local"))
            clean = conversation(external_id="clean-local", platform="chatgpt",
                                 title="Clean companion")
            archive.ingest(clean)
            db.execute("INSERT INTO segments VALUES(?,?,?,?,?,?)",
                       ("SEG-000002", "open", 1, "2025-01-01T00:00:00Z", "retained", 1))
            db.execute("INSERT INTO segment_messages SELECT ?,m.id,0 FROM messages m "
                       "JOIN conversations c ON c.id=m.conversation_id WHERE c.external_id=?",
                       ("SEG-000002", "clean-local"))
        db.execute("INSERT INTO sync_jobs(segment_id,revision,title,stage) VALUES(?,2,'old','docs_web_uncertain'),(?,3,'current','pending')",
                   (sid, sid))
        archive.save_outbound(sid, 3, f"---\nschema: {schema}\n---\n\nhistorical immutable bytes\n")
        db.commit()
        with sqlite3.connect(oracle) as copy:
            db.backup(copy)
    def dump(path):
        with sqlite3.connect(path) as c:
            return tuple(c.iterdump())

    with Store(oracle, existing=True) as reference:
        builder = SegmentBuilder(reference)
        result = builder.build()
        assert [(r["revision"], r["word_count"]) for r in result] == [(4, 9 if mixed else 6)]
        expected = export_segments(reference, builder)
    def run():
        return subprocess.run(
            [native, "--db", source, "build"], cwd=owner, capture_output=True, timeout=15
        )

    prior = dump(source)
    lock = source.with_name(source.name + ".sync.lock")
    lock.touch(mode=0o600)
    with lock.open("rb") as held:
        fcntl.flock(held, fcntl.LOCK_EX | fcntl.LOCK_NB)
        refused = run()
        assert refused.returncode == 1, (refused.stdout, refused.stderr)
        assert "error" in json.loads(refused.stdout)
        assert not (owner / "fallback").exists()
        assert dump(source) == prior

    result = run()
    assert result.returncode == 0, (result.stdout, result.stderr)
    assert not (owner / "fallback").exists()
    report = json.loads(result.stdout)
    assert report["segments"] == expected["segments"] == (
        [sid, "SEG-000002"] if mixed else [sid]
    )
    for key in report["segments"]:
        assert (Path(report["output"]) / f"{key}.md").read_bytes() == (
            Path(expected["output"]) / f"{key}.md").read_bytes()
    assert dump(source) == dump(oracle)

    # A large body might pass the real word budget, but lies outside the local
    # worst-case proof. Refuse before effects, rather than using it as an
    # outbound authorization. The still-eligible Dot case rejects pending work.
    with sqlite3.connect(source) as c:
        if mixed:
            c.execute("UPDATE messages SET text=? WHERE conversation_id IN "
                      "(SELECT id FROM conversations WHERE external_id='ordinary-local')",
                      ("x" * 550_000,))
        else:
            c.execute("DELETE FROM segment_messages")
            c.execute("UPDATE conversations SET external_id='unassigned-non-dot'")
        c.execute("UPDATE segments SET content_hash='' WHERE id=?", (sid,))
    dirty = dump(source)
    assert run().returncode == 77
    assert (owner / "fallback").exists()
    assert dump(source) == dirty


@pytest.mark.parametrize("split", [False, True])
def test_default_local_build_creates_first_segments_from_arrival_order(tmp_path, monkeypatch, split):
    """The real first build owns assignment, frozen metadata, and the export."""
    from datetime import datetime
    from zoneinfo import ZoneInfo

    from ai_memory import segments

    monkeypatch.delenv("PYTHONTZPATH", raising=False)
    supplied = os.getenv("AI_MEMORY_PAIRED_WHEEL_BIN")
    if not supplied or os.geteuid() == 0:
        pytest.skip("requires the ordinary paired installed CLI")
    owner, probe = tmp_path / "owner", tmp_path / "bin"
    owner.mkdir(mode=0o700)
    probe.mkdir(mode=0o700)
    native = probe / "ai-memory"
    shutil.copy2(Path(supplied) / "ai-memory", native)
    fallback = probe / "ai-memory-python"
    fallback.write_text("#!/bin/sh\nexit 77\n")
    fallback.chmod(0o700)

    source, oracle = owner / "source.sqlite", owner / "oracle.sqlite"
    first = "t " * 80_000 if split else "early\x1clate"
    second = "n " * 80_000 if split else "нэг хоёр"
    with Store(source) as archive:
        for external, body in (("z-first", first),
                               ("dot:internal", "must not be auto assigned"),
                               ("a-second", second)):
            record = conversation(external_id=external, platform="chatgpt",
                                  title=f"Test {external}")
            record["messages"][0]["text"] = body
            archive.ingest(record)
        db = archive.connection
        assert db.execute("SELECT count(*) FROM segments").fetchone()[0] == 0
        with sqlite3.connect(oracle) as copy:
            db.backup(copy)

    def invoke(**overrides):
        return subprocess.run(
            [native, "--db", source, "build"], cwd=owner, capture_output=True, timeout=15,
            env={**os.environ, **overrides},
        )

    # Ignore no explicit Python timezone override, even one pointing at the
    # same directory. The installed native path must not guess its authority.
    assert invoke(PYTHONTZPATH="/usr/share/zoneinfo").returncode == 77
    with sqlite3.connect(source) as c:
        assert not c.execute("SELECT id FROM segments").fetchall()
        c.execute("UPDATE messages SET text=? WHERE text=?", ("a " * 150_001, second))
    with sqlite3.connect(source) as c:
        oversize = tuple(c.iterdump())
    assert invoke().returncode == 77
    with sqlite3.connect(source) as c:
        assert tuple(c.iterdump()) == oversize
        c.execute("UPDATE messages SET text=? WHERE text=?", (second, "a " * 150_001))

    with sqlite3.connect(source) as c:
        c.execute("PRAGMA foreign_keys=OFF")
        c.execute("INSERT INTO sync_jobs (segment_id,revision,title,stage) "
                  "VALUES('SEG-001',1,'orphan','docs_web_uncertain')")
    with sqlite3.connect(source) as c:
        orphaned = tuple(c.iterdump())
    assert invoke().returncode == 77
    with sqlite3.connect(source) as c:
        assert tuple(c.iterdump()) == orphaned
        c.execute("DELETE FROM sync_jobs")

    zone = ZoneInfo("Asia/Ulaanbaatar")
    before = datetime.now(zone)
    result = invoke()
    after = datetime.now(zone)
    assert result.returncode == 0, (result.stdout, result.stderr)
    report = json.loads(result.stdout)
    assert report["segments"] == (["SEG-001", "SEG-002"] if split else ["SEG-001"])

    with sqlite3.connect(source) as c:
        instants = []
        for created, in c.execute("SELECT created_at FROM segments ORDER BY rowid"):
            instant = datetime.fromisoformat(created)
            assert before <= instant <= after
            assert instant.astimezone(zone).isoformat() == created
            instants.append(instant)
        assert c.execute("SELECT state,revision,word_count FROM segments ORDER BY rowid").fetchall() == (
            [("sealed", 1, 80_000), ("open", 1, 80_000)] if split else [("open", 1, 4)]
        )
        assert c.execute(
            "SELECT c.external_id FROM segment_messages sm JOIN messages m ON m.id=sm.message_id "
            "JOIN conversations c ON c.id=m.conversation_id ORDER BY sm.segment_id,sm.position"
        ).fetchall() == [("z-first",), ("a-second",)]
        actual = tuple(c.iterdump())

    timestamps = iter(instants)

    class WitnessClock(datetime):
        @staticmethod
        def now(tz):
            return next(timestamps).astimezone(tz)

    monkeypatch.setattr(segments, "datetime", WitnessClock)
    with Store(oracle, existing=True) as reference:
        builder = SegmentBuilder(reference)
        assert builder.build()
        expected = export_segments(reference, builder)
        assert tuple(reference.connection.iterdump()) == actual
    for sid in report["segments"]:
        assert (Path(report["output"]) / f"{sid}.md").read_bytes() == (
            Path(expected["output"]) / f"{sid}.md"
        ).read_bytes()


def test_default_local_build_appends_only_to_clean_open_segment(tmp_path):
    supplied = os.getenv("AI_MEMORY_PAIRED_WHEEL_BIN")
    if not supplied or os.geteuid() == 0:
        pytest.skip("requires the ordinary paired installed CLI")
    owner, bin_dir = tmp_path / "owner", tmp_path / "bin"
    owner.mkdir(mode=0o700)
    bin_dir.mkdir(mode=0o700)
    native = bin_dir / "ai-memory"
    shutil.copy2(Path(supplied) / "ai-memory", native)
    shim = bin_dir / "ai-memory-python"
    shim.write_text("#!/bin/sh\nexit 77\n")
    shim.chmod(0o700)
    db, oracle = owner / "archive.sqlite", owner / "reference.sqlite"

    with Store(db) as source:
        source.ingest(conversation(external_id="original", platform="chatgpt"))
        assert SegmentBuilder(source).build()
        current = source.connection
        sid, created = current.execute("SELECT id,created_at FROM segments").fetchone()
        assert sid == "SEG-001"
        source.save_outbound(sid, 1, "---\nschema: 1\n---\n\nold retained payload\n")
        current.execute("INSERT INTO sync_jobs(segment_id,revision,title,stage) "
                        "VALUES(?,1,'known uncertain','docs_web_uncertain')", (sid,))
        current.commit()
        for external in ("z-new", "dot:unassigned", "a-new"):
            record = conversation(external_id=external, platform="chatgpt", title=external)
            record["messages"][0]["text"] = "нэг\x1fхоёр"
            source.ingest(record)
        with sqlite3.connect(oracle) as copy:
            current.backup(copy)

    def invoke():
        return subprocess.run([native, "--db", db, "build"], cwd=owner,
                              capture_output=True, timeout=15)

    def dump(path):
        with sqlite3.connect(path) as c:
            return tuple(c.iterdump())

    # Refuse holes instead of assigning positions over an inconsistent archive.
    with sqlite3.connect(db) as c:
        c.execute("UPDATE segment_messages SET position=4")
    invalid = dump(db)
    assert invoke().returncode == 77
    assert dump(db) == invalid
    with sqlite3.connect(db) as c:
        c.execute("UPDATE segment_messages SET position=0")
        c.execute("UPDATE messages SET text=? WHERE conversation_id IN "
                  "(SELECT id FROM conversations WHERE external_id='z-new')",
                  ("a " * 150_001,))
    over = dump(db)
    assert invoke().returncode == 77
    assert dump(db) == over
    with sqlite3.connect(db) as c:
        c.execute("UPDATE messages SET text=? WHERE conversation_id IN "
                  "(SELECT id FROM conversations WHERE external_id='z-new')", ("нэг\x1fхоёр",))

    with Store(oracle, existing=True) as reference:
        builder = SegmentBuilder(reference)
        assert builder.build()
        expected = export_segments(reference, builder)
    result = invoke()
    assert result.returncode == 0, (result.stdout, result.stderr)
    report = json.loads(result.stdout)
    assert report["segments"] == expected["segments"] == [sid]
    assert (Path(report["output"]) / f"{sid}.md").read_bytes() == (
        Path(expected["output"]) / f"{sid}.md"
    ).read_bytes()
    with sqlite3.connect(db) as c:
        assert c.execute("SELECT id,revision,created_at FROM segments").fetchall() == [
            (sid, 2, created)
        ]
        assert c.execute(
            "SELECT c.external_id FROM segment_messages sm JOIN messages m ON m.id=sm.message_id "
            "JOIN conversations c ON c.id=m.conversation_id ORDER BY sm.position"
        ).fetchall() == [("original",), ("z-new",), ("a-new",)]
    assert dump(db) == dump(oracle)


@pytest.mark.parametrize(("first_fits", "multiple"), [(False, False), (True, False), (True, True)])
def test_default_local_build_rolls_clean_open(tmp_path, monkeypatch, first_fits, multiple):
    from datetime import datetime
    from zoneinfo import ZoneInfo

    from ai_memory import segments

    supplied = os.getenv("AI_MEMORY_PAIRED_WHEEL_BIN")
    if not supplied or os.geteuid() == 0:
        pytest.skip("requires the ordinary paired installed CLI")
    monkeypatch.delenv("PYTHONTZPATH", raising=False)
    owner, bindir = tmp_path / "owner", tmp_path / "bin"
    owner.mkdir(mode=0o700)
    bindir.mkdir(mode=0o700)
    native = bindir / "ai-memory"
    shutil.copy2(Path(supplied) / "ai-memory", native)
    fallback = bindir / "ai-memory-python"
    fallback.write_text("#!/bin/sh\nexit 77\n")
    fallback.chmod(0o700)
    record = conversation(external_id="old", platform="chatgpt")
    record["messages"][0]["text"] = "a " * 80_000
    db, oracle = owner / "archive.sqlite", owner / "reference.sqlite"
    with Store(db) as source:
        source.ingest(record)
        assert SegmentBuilder(source).build()
        c = source.connection
        old = tuple(c.execute("SELECT * FROM segments WHERE id='SEG-001'").fetchone())
        assert old[1:3] == ("open", 1)
        source.save_outbound("SEG-001", 1, "---\nschema: 1\n---\nold")
        c.execute("INSERT INTO sync_jobs(segment_id,revision,title,stage) "
                  "VALUES('SEG-001',1,'old','docs_web_uncertain')")
        c.execute("INSERT INTO segments(id,state,created_at) VALUES('SEG-002','retired',?)",
                  (old[3],))
        c.commit()
        c.execute("UPDATE conversations SET title='Current metadata not in frozen snapshot' "
                  "WHERE external_id='old'")
        c.commit()
        pending = [("z-first", "early")] if first_fits else []
        last_body = "p " * 80_000 if multiple else "last"
        pending.extend((("y-crossing", "n " * 75_000),
                        ("dot:ignore", "excluded"), ("a-last", last_body)))
        for external, body in pending:
            next_record = conversation(external_id=external, platform="chatgpt")
            next_record["messages"][0]["text"] = body
            source.ingest(next_record)
        with sqlite3.connect(oracle) as copy:
            c.backup(copy)

    def run():
        return subprocess.run([native, "--db", db, "build"], cwd=owner,
                              capture_output=True, timeout=15)

    def dump(path):
        with sqlite3.connect(path) as c:
            return tuple(c.iterdump())

    # Insufficient active slots: the two-spill case has one free slot and
    # would otherwise permit partial assignment. Rust leaves all of it to
    # the portable source-budget/merge path without sealing or assigning.
    with sqlite3.connect(db) as c:
        c.executemany("INSERT INTO segments VALUES(?, 'sealed',1,?, 'fixture',1)",
                     [(f"SEG-{i:03}", old[3]) for i in range(500, 547 if multiple else 548)])
    blocked = dump(db)
    assert run().returncode == 77
    assert dump(db) == blocked
    with sqlite3.connect(db) as c:
        c.execute("DELETE FROM segments WHERE id >= 'SEG-500'")
        collision = "SEG-005" if multiple else "SEG-004"
        c.execute("INSERT INTO segments(id,state,created_at) VALUES(?,'retired',?)",
                  (collision, old[3]))
    collides = dump(db)
    assert run().returncode == 77
    assert dump(db) == collides
    with sqlite3.connect(db) as c:
        c.execute("DELETE FROM segments WHERE id=?", (collision,))

    # Final group's conservative capacity proof fails after prior groups
    # were staged. Its single oversized word must unwind the whole batch.
    field = "x " * 80_000 + "w" * 550_000 if multiple else "w" * 550_000
    with sqlite3.connect(db) as c:
        c.execute("UPDATE messages SET text=? WHERE conversation_id IN "
                  "(SELECT id FROM conversations WHERE external_id='a-last')", (field,))
    rejected = dump(db)
    assert run().returncode == 77
    assert dump(db) == rejected
    with sqlite3.connect(db) as c:
        c.execute("UPDATE messages SET text=? WHERE conversation_id IN "
                  "(SELECT id FROM conversations WHERE external_id='a-last')", (last_body,))

    zone = ZoneInfo("Asia/Ulaanbaatar")
    preceding = datetime.now(zone)
    result = run()
    following = datetime.now(zone)
    assert result.returncode == 0, (result.stdout, result.stderr)
    report = json.loads(result.stdout)
    generated = ["SEG-003", "SEG-004"] if multiple else ["SEG-003"]
    assert report["segments"] == ["SEG-001", *generated]
    with sqlite3.connect(db) as c:
        actual_old = c.execute("SELECT * FROM segments WHERE id='SEG-001'").fetchone()
        if first_fits:
            assert actual_old[:4] == ("SEG-001", "sealed", 2, old[3])
            assert actual_old[4] != old[4] and actual_old[5] == 80_001
        else:
            assert actual_old == ("SEG-001", "sealed", *old[2:])
        assert c.execute(
            "SELECT c.external_id FROM segment_messages sm JOIN messages m ON m.id=sm.message_id "
            "JOIN conversations c ON c.id=m.conversation_id WHERE sm.segment_id='SEG-003' ORDER BY sm.position"
        ).fetchall() == ([("y-crossing",)] if multiple else [("y-crossing",), ("a-last",)])
        if multiple:
            assert c.execute("SELECT state,revision FROM segments WHERE id='SEG-003'").fetchone() == (
                "sealed", 1
            )
            assert c.execute("SELECT state,revision,word_count FROM segments WHERE id='SEG-004'").fetchone() == (
                "open", 1, 80_000
            )
        assert c.execute(
            "SELECT c.external_id FROM segment_messages sm JOIN messages m ON m.id=sm.message_id "
            "JOIN conversations c ON c.id=m.conversation_id WHERE sm.segment_id='SEG-001' ORDER BY sm.position"
        ).fetchall() == ([("old",), ("z-first",)] if first_fits else [("old",)])
        retained = c.execute("SELECT metadata FROM segment_metadata WHERE segment_id='SEG-001'").fetchall()
        assert len(retained) == 1 and "Current metadata" not in retained[0][0]
        instants = [datetime.fromisoformat(c.execute(
            "SELECT created_at FROM segments WHERE id=?", (sid,)
        ).fetchone()[0]) for sid in generated]
    assert all(preceding <= instant <= following for instant in instants)
    owner_clock = iter(instants)

    class WitnessClock(datetime):
        @staticmethod
        def now(tz):
            return next(owner_clock).astimezone(tz)

    monkeypatch.setattr(segments, "datetime", WitnessClock)
    with Store(oracle, existing=True) as reference:
        builder = SegmentBuilder(reference)
        assert builder.build()
        expected = export_segments(reference, builder)
    assert dump(db) == dump(oracle)
    for sid in report["segments"]:
        assert (Path(report["output"]) / f"{sid}.md").read_bytes() == (
            Path(expected["output"]) / f"{sid}.md"
        ).read_bytes()
