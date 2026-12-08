"""Provider-free publication clocks over the worker's durable queue fences."""

import json
from pathlib import Path

from . import cold_archive
from .outbound_policy import OUTBOUND_POLICY

_HISTORICAL = """(j.stage='superseded' AND j.failure_phase='google_docs_cutover'
    AND j.new_source_id IS NULL)"""
_UNRESOLVED = """(
    j.stage IN ('uploading','uncertain')
    OR (j.stage='processing' AND j.failure_phase='finalize_uncertain')
    OR (j.stage IN ('processing','registered','ready') AND (
        EXISTS (SELECT 1 FROM main.checkpoints c WHERE c.key='source-adoption:' || j.new_source_id)
        OR NOT EXISTS (SELECT 1 FROM main.outbound_revisions o
            WHERE o.segment_id=j.segment_id AND o.revision=j.revision AND o.masking_policy=?1)
    ))
)"""

_CLOCK = Path(__file__).with_name("sync_schedule.sql").read_text(encoding="utf-8")


def read_hold_roots(conn, *, cutover_only=False):
    """Use the same durable facts as the no-send decision clock."""
    predicate = _HISTORICAL if cutover_only else f"{_HISTORICAL} OR {_UNRESOLVED}"
    args = () if cutover_only else (OUTBOUND_POLICY,)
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
            OUTBOUND_POLICY,
            json.dumps(saved_plan),
            json.dumps(plan["parents"] if plan else []),
        ),
    ).fetchone()
