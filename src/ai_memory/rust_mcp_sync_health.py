"""Submit only content-free positive pending witnesses from the pinned SDK snapshot."""

import json
import sqlite3

_MIN_ARCHIVE_BYTES = 8 * 1024 * 1024
_MIN_PUBLISHABLE_MESSAGES = 4096
_MAX_CONVERSATIONS = 256
_MAX_SOURCES = 64


def large_archive(store):
    try:
        return store.path.stat().st_size >= _MIN_ARCHIVE_BYTES
    except OSError:
        return False


def pending_witness(store, sources, *, coverage=False, minimum=_MIN_PUBLISHABLE_MESSAGES):
    """Return exact positive work or bounded complete current coverage facts."""
    if not store.connection.in_transaction or not 0 < len(sources) <= _MAX_SOURCES:
        return None
    if any(
        type(mapping["segment_id"]) is not str
        or type(mapping["source_revision"]) is not int
        or type(mapping["revision"]) is not int
        or type(mapping["content_hash"]) is not str
        or not mapping["content_hash"]
        or mapping["source_revision"] != mapping["revision"]
        for mapping in sources.values()
    ):
        return None
    try:
        # Keep the ordinary cheap path for tiny archives. The large-archive
        # benefit is skipping unrelated publication counts and diagnostics.
        if not large_archive(store):
            return None
        db = store.connection
        if db.execute(
            """SELECT 1 FROM main.settings WHERE
                   (key IN ('import_failures','sync_preflight_errors') AND value IS NOT '[]')
                OR (key='docs_web_session' AND value IS NOT 'false' AND value IS NOT 'null')
               LIMIT 1"""
        ).fetchone():
            return None
        # Query only an actual witness from the current snapshot. Do not send
        # the entire queue, any identifier, or even a stage string to Rust.
        segment = db.execute(
            """SELECT CASE s.state WHEN 'open' THEN 1 WHEN 'sealed' THEN 2 ELSE 0 END,
                      sm.source_id IS NULL, COALESCE(sm.revision!=s.revision,0),
                      COALESCE(s.content_hash='',0)
               FROM main.segments s LEFT JOIN main.source_map sm ON s.id=sm.segment_id
               WHERE s.state!='retired'
                 AND (sm.source_id IS NULL OR sm.revision!=s.revision OR s.content_hash='')
               LIMIT 1"""
        ).fetchone()
        if segment is not None and segment[0] in (1, 2):
            return {"segment": [segment[0], *(bool(value) for value in segment[1:])]}
        job = db.execute(
            """SELECT CASE stage
                  WHEN 'pending' THEN 1 WHEN 'blocked' THEN 2 WHEN 'uploading' THEN 3
                  WHEN 'uncertain' THEN 4 WHEN 'registered' THEN 5 WHEN 'processing' THEN 6
                  WHEN 'ready' THEN 7 WHEN 'cleanup' THEN 8 WHEN 'missing' THEN 9 ELSE 0 END
               FROM main.sync_jobs WHERE stage NOT IN ('done','superseded') LIMIT 1"""
        ).fetchone()
        if job is not None and 1 <= job[0] <= 9:
            return {"job": job[0]}
        if coverage and segment is None and job is None:
            return _current_coverage(store, sources, minimum)
    except (OSError, sqlite3.Error):
        pass
    return None


def _current_coverage(store, sources, minimum):
    from .publication import published_message_counts
    from .store import LOCAL_ONLY_DOT_SQL

    # Reuse the canonical DISTINCT published-message accounting, but project
    # only the two counts per publishable chat. No chat ID or body goes to Rust.
    chats = store.connection.execute(
        f"""SELECT c.id FROM conversations c
            WHERE NOT {LOCAL_ONLY_DOT_SQL}
              AND EXISTS(SELECT 1 FROM messages m WHERE m.conversation_id=c.id)
            LIMIT ?""",
        (_MAX_CONVERSATIONS + 1,),
    ).fetchall()
    if not 0 < len(chats) <= _MAX_CONVERSATIONS:
        return None
    # Reject over-budget coverage before doing per-conversation count work.
    totals = store.connection.execute(
        """SELECT chat.value,(SELECT count(*) FROM messages m WHERE m.conversation_id=chat.value)
           FROM json_each(?) chat""",
        (json.dumps([row[0] for row in chats]),),
    ).fetchall()
    if sum(total for _, total in totals) < minimum:
        return None
    published = published_message_counts(store, sources)
    return {
        "coverage": [(total, published.get(cid, 0)) for cid, total in totals],
        "eligible": len(sources),
    }
