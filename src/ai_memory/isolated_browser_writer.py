"""Client for the explicitly provisioned Linux Rust writer.

A native host may use this after validating the browser origin, endpoint and
archive binding. This module is intentionally not wired into ordinary ingestion
until the distinct-UID deployment is qualified. No outcome permits fallback.
"""

import json
import os
import re
import socket
import struct
import time
from pathlib import Path

from .ingest import MAX_BODY_BYTES, _normalize_packet

_TIMEOUT = 10.0
_RESPONSE_LIMIT = 4096
_PROJECTION_RESPONSE_LIMIT = 16 * 1024 * 1024
_PEER = struct.Struct("iII")
_FRAME = struct.Struct("!I")
_ERRORS = {
    "writer_fence_changed",
    "archive_changed",
    "chat_missing",
    "projection_too_large",
    "projection_unsupported",
    "commit_unconfirmed",
    "archive_busy",
    "archive_unavailable",
    "unsupported_archive",
    "unsupported_state",
    "invalid_request",
    "requires_reconciliation",
}


class BrowserWriterError(RuntimeError):
    """Fixed transport/protocol status. Never resolve by trying another writer."""


def _remaining(deadline):
    remaining = deadline - time.monotonic()
    if remaining <= 0:
        raise TimeoutError
    return remaining


def _read_exact(peer, length, deadline):
    data = bytearray()
    while len(data) < length:
        peer.settimeout(_remaining(deadline))
        chunk = peer.recv(length - len(data))
        if not chunk:
            raise EOFError
        data += chunk
    return data


def _verified_peer(peer, expected_service_uid):
    try:
        overflow = int(Path("/proc/sys/kernel/overflowuid").read_text(encoding="ascii").strip())
        pid, uid, _ = _PEER.unpack(
            peer.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, _PEER.size)
        )
        return pid > 0 and uid == expected_service_uid and uid not in (0, os.geteuid(), overflow)
    except (AttributeError, OSError, ValueError, struct.error):
        return False


def _unique_fields(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError
        result[key] = value
    return result


def _wire_reply(peer, deadline, limit):
    (size,) = _FRAME.unpack(_read_exact(peer, _FRAME.size, deadline))
    if not 0 < size <= limit:
        raise ValueError
    response = json.loads(_read_exact(peer, size, deadline), object_pairs_hook=_unique_fields)
    peer.settimeout(_remaining(deadline))
    if peer.recv(1) or not isinstance(response, dict) or type(response.get("version")) is not int:
        raise ValueError
    if response["version"] != 1:
        raise ValueError
    error = response.get("error")
    if response.keys() == {"version", "error"} and isinstance(error, str) and error in _ERRORS:
        raise BrowserWriterError(error)
    return response


def _receipt(response, instance):
    if response.keys() != {"version", "archive_instance_id", "receipt"}:
        raise ValueError
    receipt = response["receipt"]
    if (
        instance != response["archive_instance_id"]
        or not isinstance(receipt, dict)
        or receipt.keys() != {"conversations", "created", "updated", "unchanged"}
        or any(type(n) is not int or n < 0 for n in receipt.values())
        or receipt["conversations"] > 100
        or receipt["conversations"]
        != receipt["created"] + receipt["updated"] + receipt["unchanged"]
    ):
        raise ValueError
    return receipt


def save_browser_packet(socket_path: Path, service_uid: int, packet: dict) -> dict:
    """Submit one already authenticated native-host packet and await commit."""
    conversations = _normalize_packet(packet)
    return save_normalized_browser_packet(
        socket_path, service_uid, packet.get("archive_instance_id"), conversations
    )


def save_normalized_browser_packet(
    socket_path: Path, service_uid: int, instance: str, conversations: list
) -> dict:
    """Submit independently checked normalized rows through the same writer."""
    if not isinstance(instance, str) or re.fullmatch("[0-9a-f]{32}", instance) is None:
        raise ValueError("Archive identity required")
    payload = json.dumps(
        {"version": 1, "archive_instance_id": instance, "conversations": conversations},
        separators=(",", ":"),
        ensure_ascii=False,
        allow_nan=False,
    ).encode("utf-8")
    if len(payload) > MAX_BODY_BYTES:
        raise ValueError("Invalid normalized packet size")
    try:
        result = _receipt(_exchange(socket_path, service_uid, payload, write=True), instance)
        if result["conversations"] != len(conversations):
            raise ValueError
        return result
    except ValueError:
        raise BrowserWriterError("commit_unconfirmed") from None


def query_browser_writer_identity(
    socket_path: Path,
    service_uid: int,
    archive_instance_id: str | None = None,
) -> str:
    """Read identity through the authenticated service without opening SQLite.

    Without an expected ID this is discovery; with one it is a readiness and
    binding check. A mismatch is `BrowserWriterError("archive_changed")`.
    """
    packet = {"version": 1, "op": "identity"}
    if archive_instance_id is not None:
        if not isinstance(archive_instance_id, str) or not re.fullmatch(
            "[0-9a-f]{32}",
            archive_instance_id,
        ):
            raise ValueError("Archive identity required")
        packet.update(op="check", archive_instance_id=archive_instance_id)
    payload = json.dumps(packet, separators=(",", ":")).encode("ascii")
    response = _exchange(socket_path, service_uid, payload, write=False)
    identity = response.get("archive_instance_id")
    if (
        response.keys() != {"version", "status", "archive_instance_id"}
        or response["status"] != "ok"
        or not isinstance(identity, str)
        or not re.fullmatch("[0-9a-f]{32}", identity)
        or (archive_instance_id is not None and identity != archive_instance_id)
    ):
        raise BrowserWriterError("writer_unavailable")
    return identity


def read_browser_writer_status(
    socket_path: Path,
    service_uid: int,
    archive_instance_id: str,
) -> bytes:
    """Return canonical CLI status JSON using only the authenticated socket."""
    return _read_projection(socket_path, service_uid, archive_instance_id)


def read_browser_writer_show(
    socket_path: Path,
    service_uid: int,
    archive_instance_id: str,
    chat_id: str,
) -> bytes:
    """Read the requested local transcript for the configured owner UID."""
    if (
        not isinstance(chat_id, str)
        or "\0" in chat_id
        or not 0 < len(chat_id.encode("utf-8")) <= 1024
    ):
        raise ValueError("Invalid conversation identity")
    return _read_projection(socket_path, service_uid, archive_instance_id, chat_id=chat_id)


def _read_projection(socket_path, service_uid, instance, *, chat_id=None):
    if not isinstance(instance, str) or not re.fullmatch("[0-9a-f]{32}", instance):
        raise ValueError("Archive identity required")
    operation = "status" if chat_id is None else "show"
    packet = {"version": 1, "op": operation, "archive_instance_id": instance}
    if chat_id is not None:
        packet["chat_id"] = chat_id
    body = json.dumps(packet, ensure_ascii=False, separators=(",", ":")).encode("utf-8")
    response = _exchange(
        socket_path,
        service_uid,
        body,
        write=False,
        response_limit=_PROJECTION_RESPONSE_LIMIT,
    )
    fields = {"version", "archive_instance_id", "projection", "payload"}
    if chat_id is not None:
        fields.add("chat_id")
    if (
        response.keys() != fields
        or response["archive_instance_id"] != instance
        or response["projection"] != operation
        or response.get("chat_id") != chat_id
        or not isinstance(response["payload"], str)
        or not response["payload"].endswith("\n")
    ):
        raise BrowserWriterError("writer_unavailable")
    try:
        payload = response["payload"].encode("utf-8")
        content = json.loads(payload, object_pairs_hook=_unique_fields)
        if not isinstance(content, dict) or (chat_id is not None and content.get("id") != chat_id):
            raise ValueError
    except (ValueError, RecursionError):
        raise BrowserWriterError("writer_unavailable") from None
    return payload


def _exchange(
    socket_path: Path,
    service_uid: int,
    payload: bytes,
    *,
    write: bool,
    response_limit: int = _RESPONSE_LIMIT,
) -> dict:
    if not socket_path.is_absolute() or type(service_uid) is not int or service_uid <= 0:
        raise BrowserWriterError("writer_unverified")
    deadline = time.monotonic() + _TIMEOUT
    attempted = False
    try:
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as peer:
            peer.settimeout(_remaining(deadline))
            peer.connect(os.fspath(socket_path))
            if not _verified_peer(peer, service_uid):
                raise BrowserWriterError("writer_unverified")
            peer.settimeout(_remaining(deadline))
            attempted = True
            peer.sendall(_FRAME.pack(len(payload)) + payload)
            peer.shutdown(socket.SHUT_WR)
            return _wire_reply(peer, deadline, response_limit)
    except (OSError, EOFError, ValueError, RecursionError):
        raise BrowserWriterError(
            "commit_unconfirmed" if write and attempted else "writer_unavailable",
        ) from None
