"""Ordinary local queue admission using the pinned scalar Rust planner."""

from functools import lru_cache

from . import cold_archive
from . import rust_sync_inventory_inprocess as resident
from .privacy import MASKING_POLICY
from .store import LOCAL_ONLY_DOT_SQL

_MAX = 50
_CANDIDATES = f"""
    SELECT s.*, j.id AS _existing,
      EXISTS(SELECT 1 FROM segment_messages smsg
             JOIN messages m ON m.id=smsg.message_id
             JOIN conversations c ON c.id=m.conversation_id
             WHERE smsg.segment_id=s.id AND {LOCAL_ONLY_DOT_SQL}) AS _private
    FROM segments s LEFT JOIN source_map sm ON sm.segment_id=s.id
    LEFT JOIN sync_jobs j ON j.segment_id=s.id AND j.revision=s.revision
    WHERE s.state!='retired' AND s.content_hash!=''
      AND NOT EXISTS(SELECT 1 FROM sync_jobs blocked
                     WHERE blocked.segment_id=s.id AND blocked.stage='missing')
      AND (sm.source_id IS NULL OR sm.revision!=s.revision)
    ORDER BY s.rowid LIMIT 51
"""
_ROOTS = """
    SELECT DISTINCT j.segment_id FROM sync_jobs j
    WHERE j.stage IN ('uploading','uncertain','processing','registered','ready')
      AND j.new_source_id IS NULL
      AND NOT EXISTS (SELECT 1 FROM outbound_revisions o
          WHERE o.segment_id=j.segment_id AND o.revision=j.revision
          AND o.masking_policy=?)
"""


@lru_cache(maxsize=2)
def _typed_symbol(library):
    import ctypes

    call = getattr(library, "memory_inventory_enqueue_v1", None)
    if call is not None:
        call.argtypes = (ctypes.c_uint64,) * 22
        call.restype = ctypes.c_uint64
    return call


def _native_symbol():
    # Slot 3 is the existing verified CDLL retained while the library fd is
    # pinned. We do not create another loader or depend on later ABI tuple slots.
    library = resident._call_slot(3)
    return None if library is None else _typed_symbol(library)


def enqueue_plan(store, segment_ids):
    """Return an audited plan for the caller's still-open write transaction.

    Outside the owner's transaction or for unsupported resident packages,
    execute the original local policy. Neither branch starts provider sends.
    """
    db = store.connection
    if not db.in_transaction:
        return None
    # Prove emptiness against the caller's open transaction before touching
    # the loader or enumerating holds. Holds only remove choices.
    rows = db.execute(_CANDIDATES).fetchall()
    if len(rows) > _MAX:
        return None
    if segment_ids is not None:
        rows = [row for row in rows if row["id"] in segment_ids]
    plan = store.get_setting(cold_archive.PLAN)
    if plan and (
        type(plan) is not dict
        or any(type(plan.get(group)) is not list for group in ("parents", "children"))
        or any(type(key) is not str for group in ("parents", "children") for key in plan[group])
    ):
        return None
    # A valid no-work result still validates persisted cold-plan shape;
    # leave legacy malformed-state behavior to the established caller.
    if not rows:
        return ()
    cold_parents = set(plan["parents"]) if plan else set()
    cold_children = set(plan["children"]) if plan else set()
    roots = {row[0] for row in db.execute(_ROOTS, (MASKING_POLICY,))}
    call = _native_symbol()
    if call is None:
        return None
    # Without a retained root, no ancestry edge or cold child can affect
    # eligibility. Give Rust the exact empty graph instead of querying it.
    edges = (
        [tuple(row) for row in db.execute("SELECT parent_id,segment_id FROM segment_parents LIMIT 51")]
        if roots
        else []
    )
    if not roots:
        cold_parents.intersection_update(row["id"] for row in rows)
        cold_children.clear()
    if len(edges) > _MAX:
        return None
    ids = dict.fromkeys(row["id"] for row in rows)
    for parent, child in edges:
        ids.setdefault(parent)
        ids.setdefault(child)
    for item in roots | cold_parents | cold_children:
        ids.setdefault(item)
    if len(ids) > _MAX:
        return None
    nodes = {key: i for i, key in enumerate(ids)}
    words = [0] * 10
    for i, (parent, child) in enumerate(edges):
        words[i // 5] |= (nodes[parent] | nodes[child] << 6) << ((i % 5) * 12)

    def mask(keys):
        return sum(1 << nodes[key] for key in keys)

    candidate_mask = (1 << len(rows)) - 1
    local_only = mask(row["id"] for row in rows if row["_private"])
    parent_mask, child_mask, root_mask = map(mask, (cold_parents, cold_children, roots))
    args = (
        len(nodes),
        candidate_mask,
        candidate_mask,
        candidate_mask,
        0,
        local_only,
        candidate_mask,
        parent_mask,
        child_mask,
        root_mask,
        len(edges),
        *words,
    )
    chosen, base_held = call(0, *args), call(1, *args)
    if (
        (chosen | base_held) >> len(nodes)
        or root_mask & ~base_held
        or any(
            base_held & (1 << nodes[parent]) and not base_held & (1 << nodes[child])
            for parent, child in edges
        )
    ):
        return None
    held = base_held | (child_mask if base_held & parent_mask else 0)
    if chosen != candidate_mask & ~(local_only | parent_mask | held):
        return None
    return [_row(row) for i, row in enumerate(rows) if chosen & (1 << i)]


def _row(row):
    entry = dict(row)
    job_id = entry.pop("_existing")
    del entry["_private"]
    return entry, job_id
