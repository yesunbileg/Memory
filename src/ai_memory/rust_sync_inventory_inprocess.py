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
