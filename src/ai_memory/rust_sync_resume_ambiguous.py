"""Known-ID ordinary restart; no provider mutation or upload permit.

The session scope is supplied by the existing authenticated owner, never
constructed here from notebook settings or a browser/profile. It must pin
one actual session until the sealed ready-link command returns. See A17
integration notes for the internal read-only capability interface.
"""
import json

from .privacy import snapshot_sha256
from .rust_catalog import _invalid_constant, _unique_keys
from .rust_sync_finish_cleanup import borrow_archive_writer
from .rust_sync_link_ready import link_ready_source
from .rust_sync_register_upload import _SOURCE_ID


def _json(raw):
    return json.loads(raw, object_pairs_hook=_unique_keys, parse_constant=_invalid_constant)


def _id(value):
    return isinstance(value, str) and bool(_SOURCE_ID.fullmatch(value))


def _session_identity(session):
    # identity() must return the actual already-authenticated identity of
    # this pinned session, not the notebook_identity cache or claimed email.
    value = session.identity()
    if type(value) is not dict or set(value) != {"issuer", "subject", "notebook", "account_email"}:
        return None
    if not all(isinstance(v, str) and v and len(v) <= 256 and v.isprintable() for v in value.values()):
        return None
    if value["issuer"] != "https://accounts.google.com" or not _id(value["notebook"]):
        return None
    if "@" not in value["account_email"] or len(value["account_email"]) > 254:
        return None
    return dict(value)


def _capture(store, job):
    db = store.connection
    if db.in_transaction or job["old_source_ids"] != "[]":
        return None
    if not _id(job["new_source_id"]) or job["prior_source_ids"] is None:
        return None
    row = db.execute("SELECT * FROM sync_jobs WHERE id=?", (job["id"],)).fetchone()
    if row is None or dict(row) != job:
        return None
    snap = db.execute(
        """SELECT o.snapshot,o.sha256,o.masking_policy FROM outbound_revisions o JOIN segments s
               ON s.id=o.segment_id AND s.revision=o.revision
           WHERE o.segment_id=? AND o.revision=? AND o.masking_policy IN (3,4)
             AND s.state IN ('open','sealed') AND s.content_hash<>''""",
        (job["segment_id"], job["revision"]),
    ).fetchone()
    if snap is None or type(snap[0]) is not bytes or not snap[0]:
        return None
    raw, sha, policy = snap
    if snapshot_sha256(raw) != sha or job["title"] != f'{job["segment_id"]}-r{job["revision"]}-{sha[:16]}.md':
        return None
    raw.decode("utf-8")
    marker = db.execute("SELECT value FROM checkpoints WHERE key=?", (f'markdown-attempt-binding:{job["id"]}',)).fetchone()
    if marker is None or not isinstance(marker[0], str) or len(marker[0]) > 4096:
        return None
    settings = {}
    for key in ("archive_instance_id", "notebook_id", "notebook_identity"):
        found = db.execute("SELECT value FROM settings WHERE key=?", (key,)).fetchone()
        if found is None or not isinstance(found[0], str) or len(found[0]) > 8192:
            return None
        settings[key] = found[0]
    return raw, sha, marker[0], settings, policy


def _binding(capture, job, identity):
    _, sha, marker_raw, settings, policy = capture
    if identity is None:
        return None
    instance = _json(settings["archive_instance_id"])
    notebook = _json(settings["notebook_id"])
    cached = _json(settings["notebook_identity"])
    marker = _json(marker_raw)
    if not isinstance(instance, str) or not instance or len(instance) > 256:
        return None
    expected = dict(version=1, archive_instance=instance, job_id=job["id"],
        segment=job["segment_id"], revision=job["revision"], title=job["title"],
        masking_policy=policy, snapshot_sha256=sha, issuer=identity["issuer"],
        account_subject=identity["subject"], notebook_id=identity["notebook"])
    if type(marker) is not dict or marker != expected or any(type(marker[k]) is not int for k in ("version", "job_id", "revision", "masking_policy")):
        return None
    if notebook != identity["notebook"] or not isinstance(cached, dict) or cached.get("id") != notebook or cached.get("account") != identity["account_email"] or cached.get("can_write") is not True:
        return None
    return instance


async def resume_known_source(store, job, session_scope, *, adopted):
    """One read-only observation, then existing atomic writer. False is HOLD.

    The original job must be the pre-observation durable row. The caller
    must hold the ordinary publisher fence. No legacy fallback is allowed.
    """
    if session_scope is None:
        return False
    try:
        if borrow_archive_writer(store) is None:
            return False
        capture = _capture(store, job)
        if capture is None:
            return False
        raw, sha, _, _, _ = capture
        # The context manager must borrow the existing proved session, not
        # authenticate a new account or release/reacquire the archive lock.
        async with session_scope() as session:
            expected = _session_identity(session)
            instance = _binding(capture, job, expected)
            if instance is None:
                return False
            inventory = await session.read_inventory()
            if type(inventory) is not dict or inventory.get("complete") is not True or inventory.get("session") != expected:
                return False
            sources = inventory.get("sources")
            if type(sources) is not list or len(sources) > 50:
                return False
            ids = []
            target = None
            for source in sources:
                if type(source) is not dict or not _id(source.get("id")) or source["id"] in ids:
                    return False
                ids.append(source["id"])
                if source["id"] == job["new_source_id"]:
                    target = source
            if target is None or target.get("ready") is not True or target.get("title") != job["title"]:
                return False
            content = await session.read_source_text(job["new_source_id"])
            if type(content) is not dict or content.get("session") != expected or not isinstance(content.get("text"), str):
                return False
            if content["text"].encode("utf-8") != raw:
                return False
            current = _session_identity(session)
            if current != expected or _capture(store, job) != capture:
                return False
            proof = dict(archive_instance=instance, adopted=adopted,
                expected=expected, inventory_session=dict(inventory["session"]),
                content_session=dict(content["session"]), current=current,
                complete=True, ids=ids, target=job["new_source_id"],
                target_title=target["title"], target_ready=True, target_sha256=sha)
            # Same live session scope through durable readback. Only the
            # existing owner/writer may repair the phase and link. A lost
            # handoff is a hold, not a reason to invoke the old path.
            return link_ready_source(store, job, resume=proof) is True
    except Exception:
        # Provider/readback exceptions are a hold, not the ordinary batch's
        # processing-failure cleanup/requeue path. Cancellation still escapes.
        return False
