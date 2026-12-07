"""Archive-local queries and inventory observations for NotebookLM publication state."""

import json
import os
import re
import subprocess
import time

from .cold_archive import PLAN
from .diagnostics import PublicInputError
from .notebook import validate_source_inventory
from .privacy import MASKING_POLICY, snapshot_sha256
from .rust_sync_inventory import classify_inventory
from .rust_sync_inventory_inprocess import _planner as _plain_inventory_planner
from .rust_sync_inventory_inprocess import (
    classify_resident_observations,
    plan_plain_inventory,
    ready_gate_entry,
    unready_entry,
)
from .rust_sync_inventory_journal import inventory_journal_binary, plan_inventory_journal
from .source_names import matches_source_title
from .web_docs_publication import DOCS_SETTING

_CHAT_HEADING = re.compile(r'(?m)^## ([A-Z]{2}-[A-F0-9]{16})\n\n```yaml\nconversation_id: "\1"\n')


def allowed_sources(store, *, include_staged=False):
    """Freeze managed, attested revisions only. Never infer ownership from filenames."""
    documents = ""
    mappings = "SELECT segment_id,source_id,revision FROM source_map"
    if store.get_setting(DOCS_SETTING):
        documents = """complete_docs AS (
            SELECT d.segment_id,d.ready_revision,d.part_count FROM google_docs_publications d
            WHERE d.updating=0 AND d.part_count>0 AND d.part_count=(
                SELECT count(*) FROM google_docs_parts p JOIN source_receipts r USING(source_id)
                WHERE p.segment_id=d.segment_id AND p.part<d.part_count
                  AND r.segment_id=d.segment_id AND r.revision=d.ready_revision
                  AND r.remote_state='ready')
            ), """
        mappings = """
        SELECT m.segment_id,m.source_id,m.revision FROM source_map m
        WHERE NOT EXISTS (SELECT 1 FROM google_docs_parts p WHERE p.source_id=m.source_id)
          OR EXISTS (SELECT 1 FROM complete_docs d
            WHERE d.segment_id=m.segment_id AND d.ready_revision=m.revision)
        UNION ALL
        SELECT p.segment_id,p.source_id,m.revision FROM google_docs_parts p
        JOIN complete_docs d ON d.segment_id=p.segment_id
        JOIN source_map m ON m.segment_id=p.segment_id AND m.revision=d.ready_revision
        WHERE p.part>0 AND p.part<d.part_count AND p.source_id IS NOT NULL"""
    plan = None if include_staged else store.get_setting(PLAN)
    staged = plan["children"] if plan and "cleanup" not in plan else []
    return {
        row["source_id"]: dict(row)
        for row in store.connection.execute(
            f"""WITH {documents}mappings AS ({mappings})
       SELECT m.source_id,m.segment_id,m.revision AS source_revision,s.revision,s.content_hash,r.sha256
       FROM mappings m JOIN segments s ON s.id=m.segment_id
       JOIN source_receipts r ON r.source_id=m.source_id AND r.segment_id=m.segment_id AND r.revision=m.revision
       JOIN outbound_revisions o ON o.segment_id=m.segment_id AND o.revision=m.revision
          AND o.masking_policy=r.masking_policy AND o.sha256=r.sha256
       WHERE s.state!='retired' AND r.masking_policy=? AND r.remote_state='ready'
         AND s.id NOT IN (SELECT value FROM json_each(?))
         AND NOT EXISTS(SELECT 1 FROM sync_jobs h WHERE h.segment_id=s.id AND h.stage='missing')
       ORDER BY m.segment_id""",
            (MASKING_POLICY, json.dumps(staged)),
        )
    }


def current_segments(sources):
    return {
        row["segment_id"]
        for row in sources.values()
        if row["content_hash"] and row["source_revision"] == row["revision"]
    }


def _chat_sections(snapshot):
    sections = {}
    headings = list(_CHAT_HEADING.finditer(snapshot))
    for index, heading in enumerate(headings):
        end = headings[index + 1].start() if index + 1 < len(headings) else len(snapshot)
        sections.setdefault(heading[1], []).append(snapshot[heading.end() : end].rstrip("\n"))
    return sections


_MAX_COMPARISON_WIRE = 16 * 1024 * 1024
_CHAT_ID = re.compile(r"[A-Z]{2}-[A-F0-9]{16}\Z")


def _native_unchanged_sections(old_snapshot, current_snapshot, old_sha256):
    """Compare only already-masked snapshots; return structural IDs, never text."""
    from ._native_helpers import bundled_helper

    try:
        binary = bundled_helper("memory-rust-cli")
        if binary is None or len(old_snapshot) + len(current_snapshot) > _MAX_COMPARISON_WIRE:
            return None
        packet = json.dumps(
            {
                "version": 3,
                "operation": "compare_publication_sections",
                "old_sha256": old_sha256,
                "old_snapshot": bytes(old_snapshot).decode(),
                "current_snapshot": current_snapshot,
            },
            ensure_ascii=False,
            separators=(",", ":"),
        ).encode()
        if len(packet) > _MAX_COMPARISON_WIRE:
            return None
        result = subprocess.run(
            [binary, "--render-masked-outbound"],
            input=packet,
            capture_output=True,
            check=False,
            env={"PATH": os.defpath, "LC_ALL": "C.UTF-8"},
            timeout=3,
        )
        if result.returncode or result.stderr or not 0 < len(result.stdout) <= _MAX_COMPARISON_WIRE:
            return None
        ids = json.loads(result.stdout)
        if (
            type(ids) is not list
            or any(type(id_) is not str or not _CHAT_ID.fullmatch(id_) for id_ in ids)
            or len(set(ids)) != len(ids)
        ):
            return None
        return ids
    except (OSError, ValueError, RecursionError, subprocess.TimeoutExpired):
        return None


def _comparison_witness(db, source):
    """Reobserve revision/hash and dirty membership before accepting a comparison."""
    row = db.execute(
        "SELECT revision,content_hash,state FROM segments WHERE id=?",
        (source["segment_id"],),
    ).fetchone()
    if (
        row is None
        or row["state"] == "retired"
        or row["revision"] != source["revision"]
        or row["content_hash"] != source["content_hash"]
        or source["source_revision"] > row["revision"]
    ):
        return None
    signature = (
        source["source_revision"], source["sha256"], row["revision"], row["content_hash"]
    )
    if not row["content_hash"]:
        revisions = db.execute(
            """SELECT m.id,m.content_hash,c.revision FROM segment_messages sm
            JOIN messages m ON m.id=sm.message_id JOIN conversations c ON c.id=m.conversation_id
            WHERE sm.segment_id=? ORDER BY sm.position""",
            (source["segment_id"],),
        )
        signature += tuple(tuple(row) for row in revisions)
    return signature


# A bounded structural-only route for fully current publications. Large, small,
# mixed-revision and legacy archives keep the existing SQL/comparison path.
_MAX_COUNT_ROWS = 65_536
_MAX_COUNT_SEGMENTS = 4_096
_COUNT_SEGMENT_ID = re.compile(r"SEG-[0-9]{3,20}\Z")
_COUNT_HASH = re.compile(r"[0-9a-f]{64}\Z")


def _native_current_counts(db, sources):
    from ._native_helpers import bundled_helper

    if not sources or len(sources) > _MAX_COUNT_SEGMENTS:
        return None
    expected = set()
    for source in sources.values():
        segment = source["segment_id"]
        revision = source["revision"]
        content_hash = source["content_hash"]
        if (
            type(segment) is not str
            or not _COUNT_SEGMENT_ID.fullmatch(segment)
            or type(revision) is not int
            or not 0 <= revision <= 2**63 - 1
            or type(source["source_revision"]) is not int
            or source["source_revision"] != revision
            or type(content_hash) is not str
            or not _COUNT_HASH.fullmatch(content_hash)
        ):
            return None
        expected.add((segment, revision, content_hash))
    try:
        binary = bundled_helper("memory-rust-cli")
        if binary is None:
            return None
        segments = sorted(expected)
        witness = (db.execute("PRAGMA data_version").fetchone()[0], db.total_changes)
        # One SQLite statement observes both membership and revision/hash/state.
        # Numeric rowids identify the same message across multiple memberships.
        # Never send provider identifiers, message bodies, titles or snapshots.
        rows = db.execute(
            """SELECT CAST(r.key AS INTEGER),s.revision,s.content_hash,s.state,
                      m.rowid,m.conversation_id
               FROM json_each(?) r
               LEFT JOIN segments s ON s.id=json_extract(r.value,'$[0]')
               LEFT JOIN segment_messages sm ON sm.segment_id=s.id
               LEFT JOIN messages m ON m.id=sm.message_id
               LIMIT ?""",
            (json.dumps(segments), _MAX_COUNT_ROWS + 1),
        ).fetchall()
        if not 16 <= len(rows) <= _MAX_COUNT_ROWS:
            return None
        facts = []
        for row in rows:
            slot, revision, content_hash, state, message, chat = row
            if (
                revision is not None
                and (type(revision) is not int or not 0 <= revision <= 2**63 - 1)
                or content_hash is not None
                and (
                    type(content_hash) is not str
                    or content_hash != "" and not _COUNT_HASH.fullmatch(content_hash)
                )
                or state not in (None, "open", "sealed", "retired")
                or (message is None) != (chat is None)
                or chat is not None
                and (type(chat) is not str or not _CHAT_ID.fullmatch(chat))
            ):
                return None
            facts.append(tuple(row))
        packet = json.dumps(
            {
                "version": 4,
                "operation": "count_current_publication",
                "segments": segments,
                "rows": facts,
            },
            separators=(",", ":"),
        ).encode()
        if len(packet) > _MAX_COMPARISON_WIRE:
            return None
        result = subprocess.run(
            [binary, "--render-masked-outbound"],
            input=packet,
            capture_output=True,
            check=False,
            env={"PATH": os.defpath, "LC_ALL": "C.UTF-8"},
            timeout=3,
        )
        if result.returncode or result.stderr or not 0 < len(result.stdout) <= _MAX_COMPARISON_WIRE:
            return None
        receipt = json.loads(result.stdout)
        if (
            type(receipt) is not list
            or len(receipt) != 3
            or type(receipt[0]) is not int
            or receipt[0] != 4
            or receipt[1] != snapshot_sha256(packet)
            or type(receipt[2]) is not list
        ):
            return None
        counts = {}
        previous = ""
        total = 0
        for item in receipt[2]:
            if type(item) is not list or len(item) != 2:
                return None
            chat, count = item
            if (
                type(chat) is not str
                or not _CHAT_ID.fullmatch(chat)
                or chat <= previous
                or type(count) is not int
                or not 1 <= count <= len(facts)
            ):
                return None
            counts[chat] = count
            previous = chat
            total += count
        if witness != (db.execute("PRAGMA data_version").fetchone()[0], db.total_changes):
            # An external commit outside a pinned read transaction or a
            # same-connection write invalidates this receipt; reobserve via SQL.
            return None
        return counts if total <= len(facts) else None
    except (OSError, ValueError, RecursionError, subprocess.TimeoutExpired):
        return None


def published_message_counts(store, sources, *, comparison_cache=None):
    """Count messages in ready sources whose chat sections still match the archive."""
    from .segments import SegmentBuilder

    db = store.connection
    native = _native_current_counts(db, sources)
    if native is not None:
        if comparison_cache is not None:
            comparison_cache.clear()
        return native
    current = current_segments(sources)
    unchanged = {}
    for source in sources.values():
        segment_id = source["segment_id"]
        if segment_id in current:
            continue
        content_hash = source["content_hash"]
        signature = _comparison_witness(db, source)
        if signature is None:
            continue
        cached = comparison_cache.get(segment_id) if comparison_cache is not None else None
        if cached and cached[0] == signature:
            unchanged[segment_id] = cached[1]
            continue
        row = db.execute(
            "SELECT snapshot FROM outbound_revisions WHERE segment_id=? AND revision=?",
            (segment_id, source["source_revision"]),
        ).fetchone()
        if not row or snapshot_sha256(row[0]) != source["sha256"]:
            continue
        snapshot = SegmentBuilder(store).render_outbound(
            segment_id,
            refresh_metadata=not content_hash,
        )
        matches = _native_unchanged_sections(row[0], snapshot, source["sha256"])
        if matches is None:
            # Older/absent helpers and oversized requests retain the portable path.
            old = _chat_sections(bytes(row[0]).decode())
            new = _chat_sections(snapshot)
            matches = [chat_id for chat_id, parts in new.items() if old.get(chat_id) == parts]
        if _comparison_witness(db, source) != signature:
            continue
        unchanged[segment_id] = matches
        if comparison_cache is not None:
            comparison_cache[segment_id] = signature, unchanged[segment_id]
    if comparison_cache is not None:
        for segment_id in comparison_cache.keys() - unchanged.keys():
            del comparison_cache[segment_id]

    # A formerly current source may have gone stale after the caller observed
    # its revision. Never count it as fully published on that old observation.
    current = {
        source["segment_id"]
        for source in sources.values()
        if source["segment_id"] in current
        and source["content_hash"]
        and source["source_revision"] == source["revision"]
        and _comparison_witness(db, source) is not None
    }
    return dict(
        db.execute(
            """WITH published AS (
            SELECT sm.message_id FROM segment_messages sm JOIN json_each(?) current
                ON sm.segment_id=current.value
            UNION
            SELECT sm.message_id FROM json_each(?) stale JOIN json_each(stale.value) chat
            JOIN messages m ON m.conversation_id=chat.value
            JOIN segment_messages sm ON sm.segment_id=stale.key AND sm.message_id=m.id
        ) SELECT m.conversation_id,count(*) FROM published
        JOIN messages m ON m.id=published.message_id GROUP BY m.conversation_id""",
            (json.dumps(sorted(current)), json.dumps(unchanged)),
        )
    )


def publication_status(store, *, sources=None):
    inventory = [
        dict(row)
        for row in store.connection.execute("""
        SELECT m.segment_id,m.revision,CASE WHEN EXISTS(SELECT 1 FROM sync_jobs h WHERE h.segment_id=m.segment_id AND h.stage='missing')
        THEN 'missing' ELSE COALESCE(r.remote_state,'unverified') END AS state,r.verified_at
        FROM source_map m LEFT JOIN source_receipts r USING(source_id) ORDER BY m.segment_id""")
    ]
    return {
        "managed_sources": inventory,
        "eligible_sources": len(allowed_sources(store) if sources is None else sources),
    }


async def cleanup_legacy_sources(store, adapter, source_ids):
    """Preview old replacements and delete only explicitly selected source IDs."""
    inventory = validate_source_inventory(await adapter.list_sources())
    sources = {source["id"]: source for source in inventory}
    eligible = allowed_sources(store)
    recorded = store.connection.execute("""
        SELECT old.new_source_id AS source_id, old.segment_id, old.revision, old.title,
               replacement.new_source_id AS replacement_id,
               replacement.revision AS replacement_revision, replacement.title AS replacement_title
        FROM sync_jobs replacement
        JOIN source_map current ON current.source_id=replacement.new_source_id
             AND current.segment_id=replacement.segment_id AND current.revision=replacement.revision
        JOIN json_each(replacement.old_source_ids) predecessor
        JOIN sync_jobs old ON old.new_source_id=predecessor.value
             AND old.segment_id=replacement.segment_id AND old.revision<replacement.revision
        WHERE replacement.stage='done' AND old.stage='done' AND old.prior_source_ids IS NULL
          AND EXISTS (SELECT 1 FROM json_each(replacement.prior_source_ids)
                      WHERE value=old.new_source_id)
          AND NOT EXISTS (SELECT 1 FROM source_map WHERE source_id=old.new_source_id)
        ORDER BY old.segment_id, old.revision
    """)
    checked = {}
    for row in recorded:
        replacement_id = row["replacement_id"]
        mapped = eligible.get(replacement_id)
        remote = sources.get(replacement_id, {})
        if (
            not mapped
            or mapped["revision"] != row["replacement_revision"]
            or remote.get("ready") is not True
            or not matches_source_title(
                store, replacement_id, remote.get("title"), row["replacement_title"]
            )
        ):
            continue
        source_id = row["source_id"]
        if source_id in sources and not matches_source_title(
            store, source_id, sources[source_id].get("title"), row["title"]
        ):
            continue
        checked[source_id] = {
            key: row[key]
            for key in ("source_id", "segment_id", "revision", "title", "replacement_revision")
        }

    requested = list(dict.fromkeys(source_ids))
    if any(source_id not in checked for source_id in requested):
        raise PublicInputError(
            "An ID does not match a legacy copy with a verified ready replacement. Run cleanup-legacy to review the candidates."
        )
    removals = [sid for sid in requested if sid in sources]
    already_absent = [sid for sid in requested if sid not in sources]
    for sid in removals:
        await adapter.delete(sid)
    remaining = set(sources)
    if removals:
        verified = validate_source_inventory(await adapter.list_sources())
        remaining = {source["id"] for source in verified}
        if remaining.intersection(removals):
            raise PublicInputError(
                "NotebookLM still lists a selected legacy source. Run cleanup-legacy to check what remains."
            )
    candidates = [item for sid, item in checked.items() if sid in remaining]
    return {"candidates": candidates, "deleted": removals, "already_absent": already_absent}


def _absence_key(segment_id, revision=None):
    prefix = f"remote-absence:{segment_id}:"
    return prefix if revision is None else prefix + str(revision)


def forget_inventory_omission(db, segment_id):
    prefix = _absence_key(segment_id)
    db.execute("DELETE FROM checkpoints WHERE key>=? AND key<?", (prefix, prefix + "~"))


def _original_job_stage(db, segment_id, revision):
    return db.execute(
        "SELECT stage FROM sync_jobs WHERE segment_id=? AND revision=?", (segment_id, revision)
    ).fetchone()


def _capture_omission(db, segment_id, revision, prior):
    db.execute(
        "INSERT OR IGNORE INTO checkpoints(key,value) VALUES(?,?)",
        (_absence_key(segment_id, revision), json.dumps(prior)),
    )


def _mark_missing(db, mapping):
    segment_id, revision = mapping["segment_id"], mapping["revision"]
    db.execute(
        """INSERT INTO sync_jobs(segment_id,revision,title,stage,new_source_id,error)
        VALUES(?,?,?,'missing',?,'remote_missing') ON CONFLICT(segment_id,revision)
        DO UPDATE SET stage='missing',error='remote_missing',next_attempt=0""",
        (
            segment_id,
            revision,
            f"{segment_id}-r{revision}-missing.md",
            mapping["source_id"],
        ),
    )
    db.execute("UPDATE segments SET state='sealed' WHERE id=? AND state='open'", (segment_id,))


def _missing(db, mapping):
    """Portable path, including compatibility with user-defined SQLite triggers."""
    segment_id, revision = mapping["segment_id"], mapping["revision"]
    prior = _original_job_stage(db, segment_id, revision)
    # Only restore finished publications or resume their already-journaled
    # cleanup. Historical/unclassified missing jobs still require authorization.
    if prior is None or prior["stage"] in {"done", "cleanup"}:
        _capture_omission(db, segment_id, revision, prior["stage"] if prior else None)
    _mark_missing(db, mapping)


def _recovery_evidence(db, segment_id, revision, sources):
    key = _absence_key(segment_id, revision)
    saved = db.execute("SELECT value FROM checkpoints WHERE key=?", (key,)).fetchone()
    if not saved:
        return 0, 0, len(sources)
    eligible = db.execute(
        """SELECT count(*) FROM source_receipts r
           JOIN outbound_revisions o USING(segment_id,revision)
           WHERE r.segment_id=? AND r.revision=? AND r.source_id IN (SELECT value FROM json_each(?))
             AND r.masking_policy=? AND o.masking_policy=r.masking_policy
             AND o.sha256=r.sha256 AND r.remote_state='ready'""",
        (segment_id, revision, json.dumps(sorted(sources)), MASKING_POLICY),
    ).fetchone()[0]
    if not sources or eligible != len(sources):
        return 0, eligible, len(sources)
    prior = json.loads(saved[0])
    if prior is None:
        action = 1
    elif prior in {"done", "cleanup"}:
        action = 2 if prior == "done" else 3
    else:
        action = 0
    return action, eligible, len(sources)


def _apply_omission_recovery(db, segment_id, revision, action):
    values = (segment_id, revision)
    if action == 1:
        changed = db.execute(
            """DELETE FROM sync_jobs
               WHERE segment_id=? AND revision=? AND stage='missing' AND error='remote_missing'""",
            values,
        )
    elif action in (2, 3):
        changed = db.execute(
            """UPDATE sync_jobs SET stage=?,error=NULL,next_attempt=0
               WHERE segment_id=? AND revision=? AND stage='missing' AND error='remote_missing'""",
            ("done" if action == 2 else "cleanup", *values),
        )
    else:
        return
    if changed.rowcount:
        db.execute("DELETE FROM checkpoints WHERE key=?", (_absence_key(segment_id, revision),))


def _recover_inventory_omission(db, segment_id, revision, sources):
    action, _, _ = _recovery_evidence(db, segment_id, revision, sources)
    _apply_omission_recovery(db, segment_id, revision, action)


def _apply_inventory_journal(db, binary, missing, recoverable):
    # Keep the first absent part as owner of newly created missing-job rows.
    # The original stage is observed once, in this same IMMEDIATE transaction.
    original = {}
    absence_facts = []
    for mapping in missing:
        group = (mapping["segment_id"], mapping["revision"])
        if group not in original:
            row = _original_job_stage(db, *group)
            stage = {None: 0, "done": 1, "cleanup": 2}.get(row["stage"] if row else None, 3)
            original[group] = (len(original), stage)
        absence_facts.append(original[group])
    recovery_facts = [_recovery_evidence(db, *group, sources) for group, sources in recoverable]
    if not missing and not any(prior for prior, _, _ in recovery_facts):
        return
    missing_plan, recover_plan = plan_inventory_journal(binary, absence_facts, recovery_facts)
    for mapping, action in zip(missing, missing_plan, strict=True):
        if action:
            _capture_omission(
                db,
                mapping["segment_id"],
                mapping["revision"],
                (None, "done", "cleanup")[action - 1],
            )
        _mark_missing(db, mapping)
    for ((segment_id, revision), _), action in zip(recoverable, recover_plan, strict=True):
        _apply_omission_recovery(db, segment_id, revision, action)


def _inventory_fact(source_id, inventory, expected):
    source = inventory.get(source_id)
    if source is None:
        return None, 0
    ready = source.get("ready") is True
    if source_id not in expected:
        return ready, 0
    document_id = expected[source_id]
    if "drive_document_id" not in source:
        return ready, int(document_id is not None)
    return ready, 2 if source["drive_document_id"] != document_id else 0


def _refresh_ready_receipts(db, mappings, now):
    # Bound placeholders preserve even unusual legacy source IDs verbatim;
    # never encode identifiers as JSON object keys.
    placeholders = ",".join(["?"] * len(mappings))
    db.execute(
        f"""UPDATE source_receipts SET remote_state='ready',verified_at=?
            WHERE source_id IN ({placeholders})""",
        (now, *(row["source_id"] for row in mappings)),
    )


def _apply_plain_inventory_plan(db, mappings, plan, now):
    missing, unready, ready, remember_null, remember_done, remember_cleanup, restore = plan
    if missing or unready:
        pairs = []
        for i, row in enumerate(mappings):
            bit = 1 << i
            state = "missing" if missing & bit else "unready" if unready & bit else "ready"
            pairs.extend((row["source_id"], state))
        values = ",".join(["(?,?)"] * len(mappings))
        db.execute(
            f"""WITH observations(id,state) AS (VALUES {values})
                UPDATE source_receipts
                SET remote_state=(SELECT state FROM observations WHERE id=source_receipts.source_id),
                    verified_at=?
                WHERE source_id IN (SELECT id FROM observations)""",
            (*pairs, now),
        )
    else:
        _refresh_ready_receipts(db, mappings, now)
    if missing or restore:
        for i, row in enumerate(mappings):
            bit = 1 << i
            segment_id, revision = row["segment_id"], row["revision"]
            if missing & bit:
                if (remember_null | remember_done | remember_cleanup) & bit:
                    prior = (
                        "done"
                        if remember_done & bit
                        else "cleanup"
                        if remember_cleanup & bit
                        else None
                    )
                    _capture_omission(db, segment_id, revision, prior)
                _mark_missing(db, row)
            if restore & bit:
                _recover_inventory_omission(db, segment_id, revision, {row["source_id"]})
    assert ready | missing | unready == (1 << len(mappings)) - 1
    return {row["segment_id"] for i, row in enumerate(mappings) if unready & (1 << i)}


# First observation of every Rust policy shape still uses the original path.
_READY_BATCH_MIN = 1


def _no_omission_checkpoint(db):
    return not db.execute(
        "SELECT 1 FROM checkpoints WHERE key>=? AND key<? LIMIT 1",
        ("remote-absence:", "remote-absence:~"),
    ).fetchone()


def _ready_gate(db, rows, inventory, decide):
    # Feed exact local ordinals, never provider identities or bytes. Foreign
    # inventory rows don't inhibit the no-op certificate for managed sources.
    present = ready = 0
    for ordinal, row in enumerate(rows):
        observed = inventory.get(row["source_id"])
        if observed is not None:
            present |= 1 << ordinal
            if observed.get("ready") is True:
                ready |= 1 << ordinal
    args = (len(rows), present, ready)
    if decide(*args, 0) != 1:
        return False
    witness = 1 if _no_omission_checkpoint(db) else 2
    # An unsafe positive cannot refresh an absent source or suppress recovery.
    return decide(*args, witness) == 2 and witness == 1 and ready == (1 << len(rows)) - 1


def ordinary_unready_cleanup(db, mappings):
    """Apply a current, scoped native batch inside the caller's SQLite write lock."""
    plan = unready_entry()
    if plan is None or not 1 <= len(mappings) <= 50 or not db.in_transaction:
        return False
    if db.execute(
        """SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type='trigger')
                   OR EXISTS(SELECT 1 FROM temp.sqlite_schema WHERE type='trigger')"""
    ).fetchone()[0]:
        return False
    args = tuple((i, row["segment_id"], row["revision"]) for i, row in enumerate(mappings))
    triples = ",".join(["(?,?,?)"] * len(args))
    observed = db.execute(
        f"""WITH selected(slot,segment,revision) AS (VALUES {triples})
           SELECT chosen.slot,j.id,j.stage FROM selected chosen LEFT JOIN sync_jobs j
               ON j.segment_id=chosen.segment AND j.revision=chosen.revision
           ORDER BY chosen.slot""",
        tuple(value for row in args for value in row),
    ).fetchall()
    if len(observed) != len(mappings):
        return False
    existing = done = 0
    for slot, job_id, stage in observed:
        if job_id is not None:
            existing |= 1 << slot
        if stage == "done":
            done |= 1 << slot
    add = plan(0, len(mappings), existing, done)
    reopen = plan(1, len(mappings), existing, done)
    if add != ((1 << len(mappings)) - 1) & ~existing or reopen != done:
        return False
    insertions = []
    reopenings = []
    for index, mapping in enumerate(mappings):
        source, segment, revision = mapping["source_id"], mapping["segment_id"], mapping["revision"]
        if add & (1 << index):
            insertions.append((segment, revision, f"{segment}-r{revision}-check.md", source))
        if reopen & (1 << index):
            reopenings.append((observed[index][1], source))
    if insertions:
        values = ",".join(["(?,?,?,'cleanup',?)"] * len(insertions))
        db.execute(
            f"""INSERT OR IGNORE INTO sync_jobs (segment_id,revision,title,stage,new_source_id) VALUES {values}""",
            tuple(value for row in insertions for value in row),
        )
    if reopenings:
        values = ",".join(["(?,?)"] * len(reopenings))
        db.execute(
            f"""WITH checked(id,source) AS (VALUES {values})
                UPDATE sync_jobs SET stage='cleanup',
                   new_source_id=(SELECT source FROM checked WHERE checked.id=sync_jobs.id),
                   error=NULL,attempts=0,next_attempt=0
                WHERE id IN (SELECT id FROM checked) AND stage='done'""",
            tuple(value for row in reopenings for value in row),
        )
    return True


def observe_inventory(
    store, sources, *, ready_batch_min=None, use_inprocess=False, use_grouped_resident=False,
    resident_preflight=False, reconcile_batch=False, expected_binding=None,
):
    """Record provider-confirmed observations and return segments that need a readiness check."""
    db = store.connection
    now = time.time()
    if resident_preflight and not store.get_setting(DOCS_SETTING):
        sources = validate_source_inventory(sources, resident_preflight=True)
    else:
        sources = validate_source_inventory(sources)
    inventory = {s["id"]: s for s in sources}
    mapped = "SELECT sm.* FROM source_map sm JOIN segments s ON s.id=sm.segment_id WHERE s.state!='retired'"
    unready = set()
    # The installed direct writer owns eligible ordinary mapped receipts.
    # A refusal here is only safe before dispatch; an uncertain reply raises.
    if reconcile_batch and use_inprocess and not db.in_transaction:
        from .rust_sync_direct_reconciliation import commit_existing_inventory

        if commit_existing_inventory(store, inventory, now, expected_binding=expected_binding):
            # The direct Rust transaction included unready queue transitions.
            return unready
    with db:
        # Pin all local mapping/Drive evidence through receipt validation and
        # journal application; no provider requests or waits in this scope.
        owns_generation = not db.in_transaction
        if owns_generation:
            db.execute("BEGIN IMMEDIATE")
        if expected_binding is not None:
            from .rust_sync_direct_reconciliation import verify_inventory_binding

            verify_inventory_binding(db, expected_binding)
        expected = {}
        docs_enabled = bool(store.get_setting(DOCS_SETTING))
        if docs_enabled:
            expected = dict(
                db.execute(
                    "SELECT source_id,document_id FROM google_docs_parts WHERE source_id IS NOT NULL"
                )
            )
            mapped += """ UNION ALL SELECT p.segment_id,p.source_id,m.revision FROM google_docs_parts p
                JOIN google_docs_publications d ON d.segment_id=p.segment_id
                JOIN source_map m ON m.segment_id=p.segment_id AND m.revision=d.ready_revision
                JOIN segments s ON s.id=p.segment_id
                WHERE s.state!='retired' AND p.part>0 AND p.part<d.part_count AND p.source_id IS NOT NULL"""
        # Preserve the exact historical observation/mutation order with any
        # user-defined SQLite trigger. The native ABI does not group Docs parts.
        custom_triggers = db.execute(
            """SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type='trigger')
                       OR EXISTS(SELECT 1 FROM temp.sqlite_schema WHERE type='trigger')"""
        ).fetchone()[0]
        if (
            reconcile_batch and owns_generation and use_inprocess
            and not docs_enabled and not custom_triggers
        ):
            from .rust_sync_existing_reconciliation import reconcile_existing

            if reconcile_existing(
                store, inventory, now, capture=_capture_omission, missing=_mark_missing,
                recover=_apply_omission_recovery, refresh=_refresh_ready_receipts,
            ):
                # Unready queue transitions were part of this same locked
                # generation. Do not queue them again against another snapshot.
                return unready
        if use_inprocess and not docs_enabled and not custom_triggers and len(inventory) <= 50:
            planner = _plain_inventory_planner()
            if planner is not None:
                decide = ready_gate_entry()
                if decide is not None:
                    ready_rows = db.execute(mapped + " LIMIT 51").fetchall()
                    if not ready_rows:
                        return unready
                    if len(ready_rows) <= 50 and _ready_gate(db, ready_rows, inventory, decide):
                        _refresh_ready_receipts(db, ready_rows, now)
                        return unready
                elif inventory and all(
                    source.get("ready") is True for source in inventory.values()
                ):
                    # Existing ABI has no readiness gate. Preserve its path
                    # and hold behavior for already installed older wheels.
                    ready_rows = db.execute(mapped + " LIMIT 51").fetchall()
                    if not ready_rows:
                        return unready
                    if (
                        len(ready_rows) <= 50
                        and all(row["source_id"] in inventory for row in ready_rows)
                        and _no_omission_checkpoint(db)
                    ):
                        mask = (1 << len(ready_rows)) - 1
                        if planner(2, len(ready_rows), mask, mask, 0, 0, 0, 0) == mask:
                            _refresh_ready_receipts(db, ready_rows, now)
                            return unready
                plain = db.execute(
                    """SELECT sm.*,j.stage AS prior_stage,c.key IS NOT NULL AS omission
                       FROM source_map sm JOIN segments s ON s.id=sm.segment_id
                       LEFT JOIN sync_jobs j ON j.segment_id=sm.segment_id AND j.revision=sm.revision
                       LEFT JOIN checkpoints c ON c.key='remote-absence:'||sm.segment_id||':'||sm.revision
                       WHERE s.state!='retired' LIMIT 51"""
                ).fetchall()
                if not plain:
                    return unready
                plan = plan_plain_inventory(plain, inventory, planner)
                if plan is not None:
                    return _apply_plain_inventory_plan(db, plain, plan, now)
        mappings = db.execute(mapped).fetchall()
        if not mappings:
            return unready
        facts = [_inventory_fact(row["source_id"], inventory, expected) for row in mappings]
        groups = {}
        for i, row in enumerate(mappings):
            groups.setdefault((row["segment_id"], row["revision"]), []).append(i)
        threshold = _READY_BATCH_MIN if ready_batch_min is None else ready_batch_min
        try_batch = not docs_enabled and threshold <= len(mappings) <= 50
        group_ordinals = list(groups.values())
        receipt = (
            classify_resident_observations(facts, group_ordinals)
            if use_grouped_resident and docs_enabled and not custom_triggers
            else None
        )
        if receipt is None:
            receipt = classify_inventory(facts, group_ordinals, ready_batch=try_batch)
        if receipt is None:
            states = [
                0 if ready is None or link == 2 else 2 if ready else 1 for ready, link in facts
            ]
            recover = [all(facts[i] == (True, 0) for i in indices) for indices in groups.values()]
        else:
            states, recover = receipt[:2]

        if try_batch and receipt is not None and receipt[2] and not custom_triggers:
            # Native certified every exact observed source ready. A saved
            # omission may still require recovery, never bypass that journal.
            if not db.execute(
                """SELECT 1 FROM checkpoints WHERE key>=? AND key<? LIMIT 1""",
                ("remote-absence:", "remote-absence:~"),
            ).fetchone():
                _refresh_ready_receipts(db, mappings, now)
                return unready
        native = None if custom_triggers else inventory_journal_binary()
        missing = []
        for mapping, observation in zip(mappings, states, strict=True):
            source_id = mapping["source_id"]
            state = ("missing", "unready", "ready")[observation]
            db.execute(
                "UPDATE source_receipts SET remote_state=?,verified_at=? WHERE source_id=?",
                (state, now, source_id),
            )
            if state == "missing":
                if native is None:
                    _missing(db, mapping)
                else:
                    missing.append(mapping)
            elif state == "unready":
                unready.add(mapping["segment_id"])
        recoverable = [
            (group, {mappings[i]["source_id"] for i in indices})
            for (group, indices), restore in zip(groups.items(), recover, strict=True)
            if restore
        ]
        if native is not None and (missing or recoverable):
            _apply_inventory_journal(db, native, missing, recoverable)
        else:
            for (segment_id, revision), candidate_sources in recoverable:
                _recover_inventory_omission(db, segment_id, revision, candidate_sources)
    return unready
