"""Linux sealable anonymous files, including Python builds without the wrapper."""

import errno
import os
import sys


def create_sealable_memfd(name: str) -> int:
    """Allocate a Linux anonymous file that supports irreversible kernel seals."""
    flags = getattr(os, "MFD_CLOEXEC", 1) | getattr(os, "MFD_ALLOW_SEALING", 2)
    create = getattr(os, "memfd_create", None)
    if create is not None:
        return create(name, flags)
    if sys.platform != "linux":
        raise OSError(errno.ENOSYS, "memfd_create unavailable")

    # Some Linux Python builds omit the wrapper and its flag constants.
    # Use the libc ABI only in that case, never an ordinary temporary file.
    import ctypes

    try:
        create = ctypes.CDLL(None, use_errno=True).memfd_create
    except AttributeError as exc:
        raise OSError(errno.ENOSYS, "libc memfd_create unavailable") from exc
    create.argtypes = (ctypes.c_char_p, ctypes.c_uint)
    create.restype = ctypes.c_int
    fd = create(os.fsencode(name), flags)
    if fd < 0:
        error = ctypes.get_errno()
        raise OSError(error, os.strerror(error))
    return fd

