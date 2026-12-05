from ai_memory.store import Store


def test_status_does_not_walk_local_only_history_to_count_sync_work(tmp_path):
    with Store(tmp_path / "archive.sqlite") as store:
        db = store.connection
        db.executescript("""
            INSERT INTO conversations(id,external_id,platform,account,models)
              VALUES('local','dot:synthetic','chatgpt','fixture','[]');
            WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<10000)
            INSERT INTO messages(id,conversation_id,native_id,sequence,role,kind,text,content_hash)
              SELECT 'm'||i,'local','n'||i,i,'user','text','fixture','hash' FROM n;
        """)
        steps = 0

        def progress():
            nonlocal steps
            steps += 100

        db.set_progress_handler(progress, 100)
        try:
            status = store.status()
        finally:
            db.set_progress_handler(None, 0)

        assert status["conversations"] == 1
        assert status["messages"] == 10_000
        assert status["ready_conversations"] == status["pending_conversations"] == 0
        assert status["unassigned_messages"] == 0
        assert status["sync_status"] == "no_sources"
        assert steps < 2_000


def test_status_keeps_dot_scope_exact_and_ignores_empty_conversations(tmp_path):
    with Store(tmp_path / "archive.sqlite") as store:
        db = store.connection
        db.executescript("""
            INSERT INTO conversations(id,external_id,platform,account,models) VALUES
              ('local','dot:synthetic','chatgpt','fixture','[]'),
              ('ordinary','Dot:synthetic','chatgpt','fixture','[]'),
              ('other','dot:synthetic','codex','fixture','[]'),
              ('empty','ordinary','chatgpt','fixture','[]');
            INSERT INTO messages(id,conversation_id,native_id,sequence,role,kind,text,content_hash)
              SELECT 'm-'||id,id,'n',1,'user','text','fixture','hash'
              FROM conversations WHERE id!='empty';
            INSERT INTO segments(id,state,revision,created_at,content_hash)
              VALUES ('retired','retired',1,'2026-01-01','fixture'),
                     ('sealed','sealed',1,'2026-01-01','fixture');
            INSERT INTO segment_messages VALUES
              ('retired','m-other',1),('sealed','m-ordinary',1);
        """)
        status = store.status(sources={}, published={"ordinary": 1})
        assert status["conversations"] == 4
        assert status["messages"] == 3
        assert status["ready_conversations"] == 1
        assert status["pending_conversations"] == 1
        assert status["unassigned_messages"] == 1
