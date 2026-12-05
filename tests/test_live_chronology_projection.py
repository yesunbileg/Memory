from ai_memory.archive_lock import archive_lock
from ai_memory.store import Store
from ai_memory.sync_activity import sync_activity
from mem_backend import Backend


def fixture(store):
    rows = (
        ("CG-Z", "chatgpt", "raw \n title", "2026-02-18T10:00:00Z", None),
        ("CG-A", "other \n provider", "   ", "2026-02-18T16:00:00+06:00", None),
        ("CG-C", "chatgpt", "", "wrong", "2026-01-02T03:00:00"),
        ("CG-D", "chatgpt", None, "", "invalid"),
        ("CG-E", "chatgpt", "retired", "1970-01-01T00:00:00Z", "1969-12-31T23:59:00Z"),
        ("CG-F", "chatgpt", "partial", "0001-01-01T00:00:00Z", None),
    )
    db = store.connection
    for cid, platform, title, updated, created in rows:
        db.execute(
            "INSERT INTO conversations(id,external_id,platform,account,models,title,project,updated_at,created_at) "
            "VALUES (?,?,?,'  acct\n','[]',?,'\nproj\t',?,?)",
            (cid, cid, platform, title, updated, created),
        )
        if cid != "CG-D":
            for seq in (1, 2):
                db.execute(
                    "INSERT INTO messages(id,conversation_id,native_id,sequence,role,kind,text,content_hash) "
                    "VALUES (?,?,?,?,'user','text','text','hash')",
                    (f"{cid}/{seq}", cid, str(seq), seq),
                )
    for sid, status in (("SEG-001", "open"), ("OTHER", "sealed"), ("OLD", "retired")):
        db.execute(
            "INSERT INTO segments(id,state,revision,created_at) VALUES (?,?,2,'')", (sid, status)
        )
    for sid, mids in {
        "SEG-001": ("CG-A/1", "CG-A/2", "CG-Z/1"),
        "OTHER": ("CG-C/1", "CG-C/2"),
        "OLD": ("CG-E/1",),
    }.items():
        db.executemany(
            "INSERT INTO segment_messages VALUES (?,?,?)",
            [(sid, mid, i) for i, mid in enumerate(mids)],
        )
    db.execute(
        "INSERT INTO sync_jobs(segment_id,revision,title,stage,error) VALUES ('OTHER',2,'','pending','private text')"
    )
    db.execute(
        "INSERT INTO sync_jobs(segment_id,revision,title,stage,error) VALUES ('OLD',2,'','missing','private text')"
    )
    db.commit()


def test_projection_has_set_based_active_lookup_and_full_status_date_parity(tmp_path):
    with Store(tmp_path / "archive.sqlite") as store:
        fixture(store)
        queries = []
        store.connection.set_trace_callback(queries.append)
        rows = Backend._chats(store.connection, {"CG-A": 2, "CG-Z": 2, "CG-F": 1}, "SEG-001")
        [statement] = [s for s in queries if s.lstrip().startswith("WITH message_totals AS")]
        # The active join must not require one subquery execution per conversation.
        plan = [row[3] for row in store.connection.execute("EXPLAIN QUERY PLAN " + statement)]
        assert not any("CORRELATED" in step for step in plan), plan
        assert [r["id"] for r in rows] == ["CG-A", "CG-Z", "CG-C", "CG-D", "CG-E", "CG-F"]
        assert [r["nb"] for r in rows] == [
            "running",
            "running",
            "failed",
            "pending",
            "pending",
            "partial",
        ]
        assert rows[0]["title"] == "CG-A" and rows[0]["ai"] == "other provider"
        assert (
            rows[1]["title"] == "raw title"
            and rows[1]["account"] == "acct"
            and rows[1]["project"] == "proj"
        )
        assert rows[2]["error"] == "operation_failed"
        assert rows[3]["ts"] == 0
        assert rows[5]["parts"] == (1, 2) and rows[5]["prog"] == 0.5

        queries.clear()
        idle = Backend._chats(store.connection, {"CG-A": 2, "CG-Z": 2, "CG-F": 1})
        [idle_statement] = [s for s in queries if s.lstrip().startswith("WITH message_totals AS")]
        assert "active_chats" not in idle_statement
        assert [row["nb"] for row in idle[:2]] == ["done", "done"]


def test_real_read_only_backend_snapshot_retains_full_rows(tmp_path):
    path = tmp_path / "archive.sqlite"
    with Store(path) as store:
        fixture(store)
    # Same entry point used by the TUI archive worker. Avoid external app checks.
    backend = Backend.__new__(Backend)
    backend.db = path
    backend._coverage_cache = {}
    backend._connection = lambda _instance: {"state": "synthetic"}
    first = backend.snapshot()
    with backend._archive() as (conn, _version):
        assert first["chats"] == Backend._chats(conn, {})
    assert len(first["chats"]) == first["status"]["conversations"] == 6
    assert sum(row["message_count"] for row in first["chats"]) == first["status"]["messages"] == 10

    with archive_lock(path), sync_activity(path) as publish:
        publish({"phase": "upload", "segment_id": "SEG-001"})
        active = backend.snapshot()
        assert active["sync_activity"]["segment_id"] == "SEG-001"
        assert [row["id"] for row in active["chats"] if row["nb"] == "running"] == [
            "CG-A",
            "CG-Z",
        ]
        assert active["status"]["messages"] == first["status"]["messages"]


def test_active_sql_uses_set_membership_and_retains_each_chat_once(tmp_path):
    with Store(tmp_path / "archive.sqlite") as store:
        db = store.connection
        fixture(store)

        def trace_query(segment_id):
            traces = []
            db.set_trace_callback(traces.append)
            try:
                rows = Backend._chats(db, {"CG-A": 2, "CG-Z": 2}, segment_id)
            finally:
                db.set_trace_callback(None)
            (query,) = (item for item in traces if item.lstrip().startswith("WITH message_totals"))
            return rows, query

        active, query = trace_query("SEG-001")
        assert len(active) == len({r["id"] for r in active}) == 6
        assert [r["id"] for r in active if r["nb"] == "running"] == ["CG-A", "CG-Z"]
        assert "IN (SELECT conversation_id FROM active_chats)" in query
        plan = [r[3] for r in db.execute("EXPLAIN QUERY PLAN " + query)]
        assert not any("active_chats LEFT-JOIN" in step for step in plan)
        idle, idle_query = trace_query(None)
        assert "active_chats" not in idle_query
        for segment_id in ("missing", "OLD"):
            assert trace_query(segment_id)[0] == idle
        assert [r["id"] for r in active] == [r["id"] for r in idle]
