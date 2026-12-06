"""Reusable, bounded private Rust child for a canonical MCP SDK application."""

import json
import os
import select
import stat as stat_mode
import subprocess
from contextlib import suppress
from time import monotonic

from .rust_catalog import _BridgeError, _invalid_constant, _unique_keys

_HELLO = b"memory-rust-citation-worker-v1\n"
_MAX_PACKET = 192 * 1024
_TIMEOUT = 0.75


def _poll(fd, event, deadline):
    poller = select.poll()
    poller.register(fd, event)
    while True:
        remaining = deadline - monotonic()
        if remaining <= 0:
            raise _BridgeError("rust_citation_worker_timeout")
        if poller.poll(max(1, int(remaining * 1000))):
            return


def _read(fd, length, deadline):
    payload = bytearray()
    while len(payload) < length:
        _poll(fd, select.POLLIN, deadline)
        try:
            chunk = os.read(fd, min(length - len(payload), 64 * 1024))
        except BlockingIOError:
            continue
        if not chunk:
            raise _BridgeError("rust_citation_worker_unavailable")
        payload.extend(chunk)
    return bytes(payload)


def _write(fd, packet, deadline):
    remaining = memoryview(packet)
    while remaining:
        _poll(fd, select.POLLOUT, deadline)
        try:
            count = os.write(fd, remaining)
        except BlockingIOError:
            continue
        if count <= 0:
            raise _BridgeError("rust_citation_worker_unavailable")
        remaining = remaining[count:]


class CitationWorker:
    command = "--citation-worker-v1"
    greeting = _HELLO

    @staticmethod
    def matches_reply(reply):
        return (
            type(reply) is dict
            and reply.keys() in ({"version", "groups"}, {"version", "groups", "sync_status"})
            and ("sync_status" not in reply or reply["sync_status"] in ("pending", "up_to_date"))
            and type(reply["version"]) is int
            and reply["version"] == 1
            and type(reply["groups"]) is list
        )

    def __init__(self):
        self._process = None
        self._identity = None
        self._unavailable = None
        self._serial = 0

    def close(self):
        child, self._process = self._process, None
        self._identity = None
        self._serial = 0
        if child is None:
            return
        child.stdin.close()
        child.stdout.close()
        # No user input or provider workflow relies on the accelerator's
        # lifetime. Reap it on every binding transition and SDK shutdown.
        with suppress(ProcessLookupError):
            child.kill()
        child.wait()

    def reject(self):
        identity = self._identity
        self.close()
        if identity is not None:
            self._unavailable = identity

    def _start(self, binary, identity, deadline):
        self.close()
        self._process = subprocess.Popen(
            [str(binary), self.command],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            env={"PATH": os.defpath, "LC_ALL": "C"},
        )
        fd_in = self._process.stdin.fileno()
        fd_out = self._process.stdout.fileno()
        os.set_blocking(fd_in, False)
        os.set_blocking(fd_out, False)
        if _read(fd_out, len(self.greeting), deadline) != self.greeting:
            raise _BridgeError("rust_citation_worker_response")
        self._identity = identity

    @property
    def running(self):
        return self._process is not None and self._process.poll() is None

    def request(self, binary, packet, *, reuse_only=False):
        if not 0 < len(packet) <= _MAX_PACKET:
            raise _BridgeError("rust_citation_worker_request")
        try:
            stat = binary.stat(follow_symlinks=False)
            if (
                not stat_mode.S_ISREG(stat.st_mode)
                or stat.st_uid not in (0, os.geteuid())
                or stat.st_mode & 0o6022
            ):
                raise OSError("untrusted citation helper")
            identity = (binary, stat.st_dev, stat.st_ino, stat.st_size, stat.st_ctime_ns)
        except OSError:
            self.close()
            raise _BridgeError("rust_citation_worker_unavailable") from None
        if identity == self._unavailable:
            raise _BridgeError("rust_citation_worker_unavailable")
        deadline = monotonic() + _TIMEOUT
        try:
            if (
                self._process is None
                or identity != self._identity
                or self._process.poll() is not None
            ):
                if reuse_only:
                    return None
                self._start(binary, identity, deadline)
            self._serial += 1
            serial = self._serial.to_bytes(8, "big")
            framed = (len(packet) + 8).to_bytes(4, "big") + serial + packet
            _write(self._process.stdin.fileno(), framed, deadline)
            fd = self._process.stdout.fileno()
            length = int.from_bytes(_read(fd, 4, deadline), "big")
            if not 8 < length <= _MAX_PACKET + 8 or _read(fd, 8, deadline) != serial:
                raise _BridgeError("rust_citation_worker_response")
            reply = json.loads(
                _read(fd, length - 8, deadline),
                object_pairs_hook=_unique_keys,
                parse_constant=_invalid_constant,
            )
            if reply is not None and not self.matches_reply(reply):
                raise _BridgeError("rust_citation_worker_response")
            return reply
        except (OSError, ValueError, RecursionError, _BridgeError):
            # Do not let a stale, mismatched or partial response pollute the
            # next query, or repeatedly spawn an incompatible old helper.
            self.close()
            self._unavailable = identity
            raise _BridgeError("rust_citation_worker_unavailable") from None


class LocalReadWorker(CitationWorker):
    """Same framed supervisor, with a separate archive-only native capability."""

    command = "--local-read-worker-v1"
    greeting = b"memory-rust-local-read-worker-v1\n"

    @staticmethod
    def matches_reply(reply):
        return (
            type(reply) is dict
            and reply.keys() == {"version", "result"}
            and type(reply["version"]) is int
            and reply["version"] == 1
            and type(reply["result"]) is dict
        )
