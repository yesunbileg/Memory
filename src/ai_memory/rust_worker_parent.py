"""Bound a private policy/SDK peer to its actual Linux native owner."""
import ctypes
import os
import signal
import sys


def bind(expected: str) -> bool:
    if sys.platform != "linux" or not expected.isascii() or not expected.isdecimal():
        return False
    pid = int(expected)
    if pid < 2 or os.getppid() != pid:
        return False
    libc = ctypes.CDLL(None, use_errno=True)
    prctl = libc.prctl
    prctl.argtypes = (ctypes.c_int, ctypes.c_ulong, ctypes.c_ulong, ctypes.c_ulong, ctypes.c_ulong)
    prctl.restype = ctypes.c_int
    return prctl(1, signal.SIGKILL, 0, 0, 0) == 0 and os.getppid() == pid
