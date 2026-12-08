"""Fixed packaged scalar ABI for ordinary NotebookLM inventory reconciliation."""

import os
import platform
import stat
import sys
import threading
from pathlib import Path

_ABI = 0x4D454D494E560001
_LIBRARY = "memory-rust-inventory.so"
_LOAD_LOCK = threading.Lock()
_PACKAGE = None
_REJECTED = False


def _library_path():
    return Path(__file__).with_name(_LIBRARY)


def _stamp(info):
    return info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns


def _trusted(info, *, directory=False):
    kind = (
        stat.S_ISDIR(info.st_mode)
        if directory
        else stat.S_ISREG(info.st_mode) and info.st_nlink == 1
    )
    return (
        kind and info.st_uid == os.geteuid() and not (info.st_mode & (stat.S_IWGRP | stat.S_IWOTH))
    )


def inventory_planner_loaded():
    """A speculative load may have finished during the independent read."""
    return _PACKAGE is not None


def inventory_planner_available():
    """Cheap preflight; never try an absent, unsupported or untrusted file."""
    if sys.platform != "linux" or platform.machine() != "x86_64" or _REJECTED:
        return False
    try:
        return _trusted(_library_path().lstat())
    except OSError:
        return False


def prepare_inventory_planner():
    return _planner() is not None


def _planner():
    return _call_slot(4)


def _call_slot(index):
    """Load only the installed sibling, from its checked inode, once per process."""
    global _PACKAGE, _REJECTED
    if sys.platform != "linux" or platform.machine() != "x86_64" or _REJECTED:
        return None
    path = _library_path()
    try:
        directory = path.parent
        if (
            not path.is_absolute()
            or directory.resolve() != directory
            or not _trusted(directory.lstat(), directory=True)
        ):
            return None
        expected = path.lstat()
    except (OSError, RuntimeError):
        return None
    if not _trusted(expected):
        return None

    with _LOAD_LOCK:
        if _PACKAGE is not None:
            stamp, installed, *_ = _PACKAGE
            return _PACKAGE[index] if path == installed and stamp == _stamp(expected) else None
        if _REJECTED:
            return None
        fd = None
        try:
            import ctypes

            fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_CLOEXEC | os.O_NONBLOCK)
            current = os.fstat(fd)
            if not _trusted(current) or _stamp(current) != _stamp(expected):
                return None
            header = os.pread(fd, 20, 0)
            if not (header[:7] == b"\x7fELF\x02\x01\x01" and header[16:20] == b"\x03\x00\x3e\x00"):
                _REJECTED = True
                return None
            library = ctypes.CDLL(f"/proc/self/fd/{fd}", mode=os.RTLD_NOW | os.RTLD_LOCAL)
            protocol = library.memory_inventory_abi_v1
            protocol.argtypes = ()
            protocol.restype = ctypes.c_uint64
            if protocol() != _ABI or _stamp(os.fstat(fd)) != _stamp(expected):
                _REJECTED = True
                return None
            call = library.memory_inventory_plan_v1
            call.argtypes = (ctypes.c_uint64,) * 8
            call.restype = ctypes.c_uint64
            recover = getattr(library, "memory_inventory_recover_v1", None)
            if recover is not None:
                recover.argtypes = (ctypes.c_uint64,) * 4
                recover.restype = ctypes.c_uint64
            dispatch = getattr(library, "memory_inventory_dispatch_v1", None)
            journal = getattr(library, "memory_inventory_journal_v1", None)
            for optional in (dispatch, journal):
                if optional is not None:
                    optional.argtypes = (ctypes.c_uint64,) * 4
                    optional.restype = ctypes.c_uint64
            rank = getattr(library, "memory_inventory_queue_rank_v1", None)
            if rank is not None:
                rank.argtypes = (ctypes.c_uint64,) * 5
                rank.restype = ctypes.c_uint64
            holds = getattr(library, "memory_inventory_holds_v1", None)
            if holds is not None:
                holds.argtypes = (ctypes.c_uint64,) * 13
                holds.restype = ctypes.c_uint64
            ready_gate = getattr(library, "memory_inventory_ready_gate_v1", None)
            if ready_gate is not None:
                ready_gate.argtypes = (ctypes.c_uint64,) * 4
                ready_gate.restype = ctypes.c_uint64
            unready = getattr(library, "memory_inventory_unready_v1", None)
            if unready is not None:
                unready.argtypes = (ctypes.c_uint64,) * 4
                unready.restype = ctypes.c_uint64
            cleanup = getattr(library, "memory_inventory_cleanup_v1", None)
            if cleanup is not None:
                cleanup.argtypes = (ctypes.c_uint64,) * 3
                cleanup.restype = ctypes.c_uint64
            observations = getattr(library, "memory_inventory_observations_v1", None)
            if observations is not None:
                observations.argtypes = (ctypes.c_uint64,) * 7
                observations.restype = ctypes.c_uint64
            reconciliation = getattr(library, "memory_inventory_reconcile_v1", None)
            if reconciliation is not None:
                reconciliation.argtypes = (ctypes.c_uint64,) * 9
                reconciliation.restype = ctypes.c_uint64
            preflight = getattr(library, "memory_inventory_preflight_v1", None)
            if preflight is not None:
                preflight.argtypes = (ctypes.c_uint64,) * 6
                preflight.restype = ctypes.c_uint64
            reconcile = getattr(library, "memory_inventory_established_plan_v1", None)
            if reconcile is not None:
                reconcile.argtypes = (ctypes.c_uint64,) * 11
                reconcile.restype = ctypes.c_uint64
            # Pin the unique fd number for the loader's entire process
            # lifetime. Reloading a swapped package is not supported.
            _PACKAGE = (
                _stamp(expected),
                path,
                fd,
                library,
                call,
                recover,
                dispatch,
                journal,
                rank,
                holds,
                ready_gate,
                unready,
                cleanup,
                observations,
                reconciliation,
                preflight,
                reconcile,
            )
            fd = None
            return _PACKAGE[index]
        except (AttributeError, ImportError, OSError, ValueError):
            _REJECTED = True
            return None
        finally:
            if fd is not None:
                os.close(fd)


def plan_plain_inventory(mappings, inventory, call):
    """Derive verified mutation opcodes from ordinal provider/local facts only."""
    if not 1 <= len(mappings) <= 50:
        return None
    present = ready = no_row = done = cleanup = omission = 0
    for index, row in enumerate(mappings):
        bit = 1 << index
        remote = inventory.get(row["source_id"])
        if remote is not None:
            present |= bit
            if remote.get("ready") is True:
                ready |= bit
        stage = row["prior_stage"]
        if stage is None:
            no_row |= bit
        elif stage == "done":
            done |= bit
        elif stage == "cleanup":
            cleanup |= bit
        if row["omission"]:
            omission |= bit
    args = (len(mappings), present, ready, no_row, done, cleanup, omission)
    plan = tuple(call(index, *args) for index in range(7))
    missing = ((1 << len(mappings)) - 1) & ~present
    # A malformed, stale, or incompatible receipt cannot mark rows missing
    # or clear a saved checkpoint. The existing planner handles the facts.
    expected = (
        missing,
        present & ~ready,
        ready,
        missing & no_row,
        missing & done,
        missing & cleanup,
        ready & omission,
    )
    return plan if plan == expected else None


def select_retained_inventory(evidence):
    """Return the positive ordinal, None for hold, or NotImplemented for fallback."""
    recover = _call_slot(5)
    if recover is None or len(evidence) > 50:
        return NotImplemented
    exact = claimed = unreadable = 0
    for index, record in enumerate(evidence):
        bit = 1 << index
        if record == 1:
            exact |= bit
        elif record == 2:
            claimed |= bit
        elif record == 3:
            unreadable |= bit
        elif record != 0:
            return NotImplemented
    selected = recover(len(evidence), exact, claimed, unreadable)
    if selected == (1 << 64) - 2:
        return None
    # A concurrent local mutation or an unsafe positive can never authorize
    # adoption. The existing ownership-check transaction also remains required.
    if not 0 <= selected < len(evidence) or claimed or unreadable or exact != 1 << selected:
        return NotImplemented
    return selected


def dispatch_entry():
    return _call_slot(6)


def journal_entry():
    return _call_slot(7)


def queue_rank_entry():
    return _call_slot(8)


def hold_graph_entry():
    return _call_slot(9)


def ready_gate_entry():
    return _call_slot(10)


def unready_entry():
    return _call_slot(11)


def resident_cleanup_planner():
    """Use only a previously loaded package; never delay the cleanup path."""
    return _call_slot(12) if inventory_planner_loaded() else None


def resident_observation_entry():
    """Never block on first load in the SQLite write transaction."""
    return _call_slot(13) if inventory_planner_loaded() else None


def classify_resident_observations(facts, groups):
    """Ready/unready/absent and exact group receipts, with no provider data transfer."""
    call = resident_observation_entry()
    count = len(facts)
    if call is None or not 1 <= count <= 50:
        return None
    from .rust_sync_inventory import _failure

    present = ready = undisclosed = mismatch = 0
    for i, (value, link) in enumerate(facts):
        if (
            (value is not None and type(value) is not bool)
            or type(link) is not int
            or not 0 <= link <= 2
            or (value is None and link != 0)
        ):
            raise _failure()
        bit = 1 << i
        if value is not None:
            present |= bit
        if value is True:
            ready |= bit
        if link == 1:
            undisclosed |= bit
        elif link == 2:
            mismatch |= bit
    args = (count, present, ready, undisclosed, mismatch)
    all_rows = (1 << count) - 1
    expected = (
        (all_rows & ~present) | mismatch,
        present & ~ready & ~mismatch,
        ready & ~mismatch,
        ready & ~(undisclosed | mismatch),
    )
    masks = tuple(call(op, *args, 0) for op in range(4))
    if masks != expected:
        raise _failure()
    seen = 0
    recovered = []
    for group in groups:
        scope = 0
        for row in group:
            if type(row) is not int or not 0 <= row < count or seen & (1 << row):
                raise _failure()
            bit = 1 << row
            seen |= bit
            scope |= bit
        reply = call(4, *args, scope)
        if not scope or reply != int(scope & masks[3] == scope):
            raise _failure()
        recovered.append(bool(reply))
    if seen != all_rows:
        raise _failure()
    states = [0 if masks[0] & (1 << i) else 1 if masks[1] & (1 << i) else 2 for i in range(count)]
    return states, recovered


def resident_reconciliation_planner():
    """Both reconciliation phases share the same checked, resident ABI symbol."""
    return _call_slot(14) if inventory_planner_loaded() else None


def resident_inventory_preflight(sources):
    """One bounded equality-class receipt, or None for the established validator."""
    if type(sources) is not list or len(sources) > 50 or not inventory_planner_loaded():
        return None
    call = _call_slot(15)
    if call is None:
        return None
    ordinals = {}
    words = [0] * 5
    for i, source in enumerate(sources):
        # Keep custom containers/IDs, large IDs and all Drive observations on
        # the exact existing validator. Never project a title or source bytes.
        if type(source) is not dict or "drive_document_id" in source:
            return None
        sid = source.get("id")
        if sid is None:
            ordinal = 0
        elif type(sid) is not str or len(sid) > 1024:
            return None
        elif not sid:
            ordinal = 0
        else:
            ordinal = ordinals.setdefault(sid, len(ordinals) + 1)
        words[i // 10] |= ordinal << (6 * (i % 10))
    result = call(len(sources), *words)
    # Exact Python string equivalence (including surrogate strings) is the
    # boundary witness. The dictionary is already needed to assign ordinals;
    # no second row scan or cross-generation certificate is used.
    expected = int(len(ordinals) == len(sources))
    if result != expected:
        return None
    return b"valid\n" if result == 1 else b"invalid-ids\n"


def resident_reconciliation(facts):
    """Return the complete native opcode vector; never cache any generation."""
    if not inventory_planner_loaded() or len(facts) > 50:
        return None
    call = _call_slot(16)
    if call is None:
        return None
    words = [0] * 9
    for index, fact in enumerate(facts):
        if type(fact) is not int or not 0 <= fact < 1024:
            return None
        words[index // 6] |= fact << (10 * (index % 6))
    actions = []
    for selector in range(4):
        word = call(selector, len(facts), *words)
        if type(word) is not int or not 0 <= word < 1 << 60:
            return None
        for slot in range(15):
            opcode = (word >> (4 * slot)) & 15
            index = selector * 15 + slot
            if index >= len(facts):
                if opcode:
                    return None
            elif opcode > 11:
                return None
            else:
                actions.append(opcode)
    return actions
