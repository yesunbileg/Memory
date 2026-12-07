"""Ordinary established-source reconciliation using one resident decision batch.

The caller owns the Python SQLite connection and its BEGIN IMMEDIATE. Rust
owns the transition opcode; SQL executes it while the same snapshot is locked.
No provider request, upload registration, retry, predecessor deletion or cache.
"""

import json
import re

from .privacy import MASKING_POLICY
from .rust_sync_inventory_inprocess import resident_reconciliation

_ID = re.compile(r"[A-Za-z0-9_-]{1,128}\Z")
_SEGMENT = re.compile(r"SEG-[0-9]{3,20}\Z")


def _eligible_scope(store, inventory):
    db = store.connection
    if not db.in_transaction or MASKING_POLICY != 3 or len(inventory) > 50:
        return False
    # Conservative historical exclusion: do not alter either current or
    # inactive Docs policy, cold replacement groups, or unusual schema shapes.
    if db.execute(
        """SELECT EXISTS(SELECT 1 FROM main.sqlite_schema
                         WHERE type='table' AND name IN
                         ('google_docs_parts','google_docs_publications'))
               OR EXISTS(SELECT 1 FROM checkpoints WHERE key>='docs-' AND key<'docs.')
               OR EXISTS(SELECT 1 FROM sync_jobs WHERE failure_phase='google_docs_cutover')
               OR EXISTS(SELECT 1 FROM main.settings WHERE key IN
                         ('docs_web_session','cold_archive_plan','cold_archive_enabled'))
               OR EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type='trigger')
               OR EXISTS(SELECT 1 FROM temp.sqlite_schema)"""
    ).fetchone()[0]:
        return False
    # Reject exotic identity/readiness projections. Original validator and
    # publication owner remain authoritative for every out-of-domain record.
    return all(
        type(sid) is str and _ID.fullmatch(sid) and type(row) is dict
        and "drive_document_id" not in row
        for sid, row in inventory.items()
    )


def _receipt_facts(db):
    # One coherent SQLite generation, including retired candidates. A ready
    # observation refreshes remote_state before recovery in the old owner;
    # the attestation witness therefore deliberately excludes remote_state.
    return db.execute(
        """SELECT m.segment_id,m.source_id,m.revision,s.state,
                  j.id AS job_id,j.stage,j.error,j.failure_phase,
                  c.value AS omission,
                  EXISTS(SELECT 1 FROM source_receipts r
                         JOIN outbound_revisions o USING(segment_id,revision)
                         WHERE r.source_id=m.source_id AND r.segment_id=m.segment_id
                           AND r.revision=m.revision AND r.masking_policy=?
                           AND o.masking_policy=r.masking_policy AND o.sha256=r.sha256)
                    AS attested
           FROM source_map m JOIN segments s ON s.id=m.segment_id
           LEFT JOIN sync_jobs j ON j.segment_id=m.segment_id AND j.revision=m.revision
           LEFT JOIN checkpoints c ON c.key='remote-absence:'||m.segment_id||':'||m.revision
           LIMIT 51""",
        (MASKING_POLICY,),
    ).fetchall()


def _fact(row, inventory):
    state = row["state"]
    if state == "retired":
        return 0
    segment, sid, revision = row["segment_id"], row["source_id"], row["revision"]
    if (
        state not in ("open", "sealed")
        or type(segment) is not str or not _SEGMENT.fullmatch(segment)
        or type(sid) is not str or not _ID.fullmatch(sid)
        or type(revision) is not int or not 0 <= revision <= 2**63 - 1
    ):
        return None
    # No retained send enters the new owner. The older path still handles
    # unusual mixed-stage or in-flight mapping evidence exactly as before.
    stage, phase = row["stage"], row["failure_phase"]
    if phase is not None or stage not in (None, "done", "cleanup", "missing"):
        return None
    if row["job_id"] is None:
        job = 0
    elif stage == "done":
        job = 1
    elif stage == "cleanup":
        job = 2
    elif stage == "missing" and row["error"] == "remote_missing":
        job = 3
    else:
        job = 4
    source = inventory.get(sid)
    remote = 0 if source is None else 2 if source.get("ready") is True else 1
    attested = bool(row["attested"])
    saved = 0
    if row["omission"] is not None:
        saved = 4
        # Match the old lazy parse: unready/missing or unattested checkpoints
        # are not decoded. Invalid JSON/custom values retain the legacy path.
        if remote == 2 and attested:
            try:
                prior = json.loads(row["omission"])
            except (TypeError, ValueError, RecursionError):
                return None
            if prior is None:
                saved = 1
            elif type(prior) is str and prior in ("done", "cleanup"):
                saved = 2 if prior == "done" else 3
            else:
                # In particular, list/dict would raise in the old membership
                # check; defer instead of silently accepting those checkpoints.
                return None
    return 1 | (remote << 1) | (job << 3) | (saved << 6) | (int(attested) << 9)


def _verified_opcode(fact, action):
    """Independently fence native output before any mutation is applied."""
    if not fact:
        return action == 0
    remote, job, saved = (fact >> 1) & 3, (fact >> 3) & 7, (fact >> 6) & 7
    if remote == 0:
        return action == (9 + job if job <= 2 else 8)
    if remote == 1:
        return action == (6 if job == 0 else 7 if job == 1 else 5)
    if remote == 2:
        return action == (1 + saved if fact & 512 and job == 3 and 1 <= saved <= 3 else 1)
    return False


def reconcile_existing(store, inventory, now, *, capture, missing, recover, refresh):
    """True: complete native decision applied; False: no effects, use legacy.

    All provider facts are consumed synchronously in the caller's SQLite write
    transaction. The return value is never a reusable inventory certificate.
    After the first write, errors propagate to the caller's rollback; there
    is no fallback or replay of a partly applied journal.
    """
    db = store.connection
    if not _eligible_scope(store, inventory):
        return False
    rows = _receipt_facts(db)
    if len(rows) > 50:
        return False
    facts = []
    for row in rows:
        fact = _fact(row, inventory)
        if fact is None:
            return False
        facts.append(fact)
    actions = resident_reconciliation(facts)
    if actions is None or len(actions) != len(rows) or not all(
        _verified_opcode(fact, action) for fact, action in zip(facts, actions, strict=True)
    ):
        return False

    active = [(row, action) for row, action in zip(rows, actions, strict=True) if action]
    if not active:
        return True
    from .rust_sync_receipt_omission import apply_receipt_omissions

    if not apply_receipt_omissions(db, rows, actions, now):
        # Refresh all observations first, exactly as the old plain resident path.
        # All-ready retains the existing set-based receipt refresh implementation.
        if all(action <= 4 for _, action in active):
            refresh(db, [row for row, _ in active], now)
        else:
            values = ",".join(["(?,?)"] * len(active))
            pairs = [value for row, action in active for value in (
                row["source_id"], "ready" if action <= 4 else "unready" if action <= 7 else "missing"
            )]
            db.execute(
                f"""WITH observations(id,state) AS (VALUES {values})
                    UPDATE source_receipts
                    SET remote_state=(SELECT state FROM observations WHERE id=source_receipts.source_id),
                        verified_at=? WHERE source_id IN (SELECT id FROM observations)""",
                (*pairs, now),
            )
        for row, action in active:
            segment, revision, sid = row["segment_id"], row["revision"], row["source_id"]
            if action >= 8:
                if action >= 9:
                    capture(db, segment, revision, (None, "done", "cleanup")[action - 9])
                missing(db, row)
            elif 2 <= action <= 4:
                # SQL still checks the original missing/error witness and clears
                # the checkpoint only if the exact held row changed.
                recover(db, segment, revision, action - 1)
    # The old owner applies all receipt/omission mutations before queuing
    # unready jobs. Keep that ordering, including new job ID allocation.
    for row, action in active:
        segment, revision, sid = row["segment_id"], row["revision"], row["source_id"]
        if action == 6:
            db.execute(
                """INSERT OR IGNORE INTO sync_jobs
                   (segment_id,revision,title,stage,new_source_id)
                   VALUES(?,?,?,'cleanup',?)""",
                (segment, revision, f"{segment}-r{revision}-check.md", sid),
            )
        elif action == 7:
            db.execute(
                """UPDATE sync_jobs SET stage='cleanup',new_source_id=?,
                   error=NULL,attempts=0,next_attempt=0
                   WHERE id=? AND segment_id=? AND revision=? AND stage='done'""",
                (sid, row["job_id"], segment, revision),
            )
    return True
