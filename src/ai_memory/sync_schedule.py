"""Provider-free publication clocks over the worker's durable queue fences."""

import json

from . import cold_archive
from .privacy import MASKING_POLICY
from .store import LOCAL_ONLY_DOT_SEGMENTS_SQL, LOCAL_ONLY_DOT_SQL

_HISTORICAL = """(j.stage='superseded' AND j.failure_phase='google_docs_cutover'
    AND j.new_source_id IS NULL)"""
_UNRESOLVED = """(
    j.stage IN ('uploading','uncertain')
    OR (j.stage='processing' AND j.failure_phase='finalize_uncertain')
    OR (j.stage IN ('processing','registered','ready') AND NOT EXISTS (
        SELECT 1 FROM main.outbound_revisions o
        WHERE o.segment_id=j.segment_id AND o.revision=j.revision AND o.masking_policy=?1
    ))
)"""

_CLOCK = f"""
WITH RECURSIVE
    edges(parent,child) AS (
        SELECT parent_id,segment_id FROM main.segment_parents
        UNION
        SELECT p.value,c.value FROM json_each(?2,'$.parents') p
        CROSS JOIN json_each(?2,'$.children') c
    ), held(id) AS (
        SELECT j.segment_id FROM main.sync_jobs j WHERE {_HISTORICAL} OR {_UNRESOLVED}
        UNION
        SELECT e.child FROM edges e JOIN held h ON e.parent=h.id
    ), missing(id) AS (
        SELECT DISTINCT j.segment_id FROM main.sync_jobs j WHERE j.stage='missing'
    ), local_only(id) AS (
        {LOCAL_ONLY_DOT_SEGMENTS_SQL}
    )
SELECT
    EXISTS(SELECT 1 FROM main.messages m
        JOIN main.conversations c ON c.id=m.conversation_id
        WHERE NOT {LOCAL_ONLY_DOT_SQL}
          AND NOT EXISTS(SELECT 1 FROM main.segment_messages sm
            JOIN main.segments s ON s.id=sm.segment_id
            WHERE sm.message_id=m.id AND s.state!='retired'))
    OR EXISTS(
        SELECT 1 FROM main.segments s LEFT JOIN main.source_map m ON m.segment_id=s.id
        WHERE s.state!='retired'
          AND NOT EXISTS(SELECT 1 FROM missing x WHERE x.id=s.id)
          AND NOT EXISTS(SELECT 1 FROM held x WHERE x.id=s.id)
          AND NOT EXISTS(SELECT 1 FROM local_only x WHERE x.id=s.id)
          AND (
              (s.id NOT IN (SELECT value FROM json_each(?3))
               AND (s.content_hash='' OR (
                  (m.source_id IS NULL OR m.revision!=s.revision)
                  AND NOT EXISTS(SELECT 1 FROM main.sync_jobs j
                      WHERE j.segment_id=s.id AND j.revision=s.revision))))
              OR (m.revision=s.revision AND NOT EXISTS(SELECT 1 FROM main.source_receipts r
                    WHERE r.source_id=m.source_id AND r.masking_policy=?1))
          )),
    (SELECT min(j.next_attempt) FROM main.sync_jobs j
        WHERE j.stage NOT IN ('done','superseded','missing')
          AND NOT EXISTS(SELECT 1 FROM missing x WHERE x.id=j.segment_id)
          AND NOT EXISTS(SELECT 1 FROM local_only x WHERE x.id=j.segment_id)
          AND (j.stage NOT IN ('pending','blocked')
               OR NOT EXISTS(SELECT 1 FROM held x WHERE x.id=j.segment_id))),
    EXISTS(SELECT 1 FROM main.sync_jobs j WHERE {_HISTORICAL})
"""


def read_hold_roots(conn, *, cutover_only=False):
    """Use the same durable facts as the no-send decision clock."""
    predicate = _HISTORICAL if cutover_only else f"{_HISTORICAL} OR {_UNRESOLVED}"
    args = () if cutover_only else (MASKING_POLICY,)
    return {
        row[0]
        for row in conn.execute(
            f"SELECT DISTINCT j.segment_id FROM main.sync_jobs j WHERE {predicate}", args
        )
    }


def queue_clock(store, *, plan=None):
    """Read immediate work, earliest runnable retry, and historical hold evidence.

    The arguments to the planner are local facts. This projection never gates
    authentication, proves absence, or calls a provider.
    """
    saved_plan = plan or store.get_setting(cold_archive.PLAN) or {}
    return store.connection.execute(
        _CLOCK,
        (
            MASKING_POLICY,
            json.dumps(saved_plan),
            json.dumps(plan["parents"] if plan else []),
        ),
    ).fetchone()
