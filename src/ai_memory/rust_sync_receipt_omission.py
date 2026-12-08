"""Borrow the existing SQLite transaction for the resident Rust journal writer.

No raw CPython sqlite3 handle, separate database, transaction or provider
transport. The Rust symbol owns the SQL; this adapter only binds and executes
on the caller's connection, synchronously, before its ordinary commit.
"""

import ctypes
import json

from .rust_sync_inventory_inprocess import _call_slot, inventory_planner_loaded

_BATCH = (1 << 64) - 1
_Execute = ctypes.CFUNCTYPE(
    ctypes.c_int64, ctypes.c_void_p, ctypes.c_size_t, ctypes.c_uint64
)


def apply_receipt_omissions(db, rows, actions, now):
    """False only before handoff; True means applied, not committed.

    Caller has independently verified all opcodes from one BEGIN IMMEDIATE
    generation. The callback cannot be reused after the call returns. Errors
    after handoff always propagate to the existing transaction's rollback.
    """
    if not db.in_transaction or not inventory_planner_loaded():
        return False
    # Slot 3 is the existing trusted CDLL itself. Do not change the loader's
    # slot ordering or interfere with the separately integrated slot 16 plan.
    library = _call_slot(3)
    if library is None:
        return False
    native = getattr(library, "memory_inventory_apply_receipts_v1", None)
    if native is None:
        return False
    if len(rows) != len(actions) or len(rows) > 50:
        raise RuntimeError("Invalid established-source receipt generation")
    words = [0] * 4
    active = []
    for index, (row, action) in enumerate(zip(rows, actions, strict=True)):
        if type(action) is not int or not 0 <= action <= 11:
            raise RuntimeError("Invalid established-source receipt opcode")
        words[index // 15] |= action << (4 * (index % 15))
        if action:
            active.append((row["source_id"], action))
    if not active:
        return True
    observations = json.dumps(active, ensure_ascii=True, separators=(",", ":"))
    failure = []

    @_Execute
    def execute(address, length, ordinal):
        # ctypes callbacks must not allow exceptions to escape into Rust.
        # Preserve even a cancellation/interrupt for the outer transaction.
        try:
            if failure or not db.in_transaction or not address or not 0 < length <= 4096:
                raise RuntimeError("Invalid established-source SQLite handoff")
            sql = ctypes.string_at(address, length).decode("ascii")
            if ordinal == _BATCH:
                params = {"observations": observations, "now": now}
            elif 0 <= ordinal < len(rows) and actions[ordinal]:
                row = rows[ordinal]
                params = {
                    "segment": row["segment_id"],
                    "revision": row["revision"],
                    "source": row["source_id"],
                }
            else:
                raise RuntimeError("Invalid established-source row ordinal")
            cursor = db.execute(sql, params)
            if not db.in_transaction:
                raise RuntimeError("Established-source transaction ended during handoff")
            # sqlite3 reports -1 for CTE UPDATE. Only the three direct
            # omission recovery statements consume the actual changed count.
            return max(0, cursor.rowcount)
        except BaseException as exc:
            if not failure:
                failure.append(exc)
            return -1

    native.argtypes = (ctypes.c_uint64,) * 5 + (_Execute,)
    native.restype = ctypes.c_uint64
    result = native(len(rows), *words, execute)
    if failure:
        raise failure[0]
    if result != 1 or not db.in_transaction:
        raise RuntimeError("Native established-source receipt mutation unconfirmed")
    return True
