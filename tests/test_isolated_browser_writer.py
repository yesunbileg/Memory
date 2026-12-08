import json
import os
import socket
import struct
import threading
from pathlib import Path

import pytest

from ai_memory import isolated_browser_writer as writer

ARCHIVE = "0123456789abcdef0123456789abcdef"
PACKET = {
    "archive_instance_id": ARCHIVE,
    "source": "browser",
    "adapter": "chatgpt-web",
    "conversations": [
        {
            "externalId": "test",
            "messages": [{"id": "1", "role": "user", "content": "Synthetic"}],
        }
    ],
}


class ConnectedTestSocket:
    def __init__(self, peer):
        self.peer = peer

    def __enter__(self):
        return self

    def __exit__(self, *args):
        self.peer.close()

    def connect(self, path):
        assert path == "/synthetic/socket"

    def __getattr__(self, key):
        return getattr(self.peer, key)


def test_real_kernel_peer_uid_denial_sends_no_request(monkeypatch):
    client, server = socket.socketpair()
    try:
        monkeypatch.setattr(writer.socket, "socket", lambda *_: ConnectedTestSocket(client))
        with pytest.raises(writer.BrowserWriterError, match="writer_unverified"):
            writer.save_browser_packet(Path("/synthetic/socket"), os.geteuid() or 1234, PACKET)
        assert server.recv(1) == b""
    finally:
        server.close()


def exact(peer, n):
    out = b""
    while len(out) < n:
        chunk = peer.recv(n - len(out))
        if not chunk:
            raise EOFError
        out += chunk
    return out


@pytest.mark.parametrize(
    ("reply", "error"),
    [
        ("correct", None),
        ("short", "commit_unconfirmed"),
        ("wrong_archive", "commit_unconfirmed"),
        ("wrong_cardinality", "commit_unconfirmed"),
        ("trailing", "commit_unconfirmed"),
        ("duplicate", "commit_unconfirmed"),
        ("explicit_refusal", "requires_reconciliation"),
    ],
)
def test_strict_client_wire_receipt_and_commit_uncertainty(monkeypatch, reply, error):
    client, server = socket.socketpair()
    monkeypatch.setattr(writer.socket, "socket", lambda *_: ConnectedTestSocket(client))
    # Auth is synthetic in this case. The separate same-UID test uses actual SO_PEERCRED.
    monkeypatch.setattr(writer, "_verified_peer", lambda _, uid: uid == 1234)
    received = []

    def serve():
        with server:
            server.settimeout(2)
            (length,) = struct.unpack("!I", exact(server, 4))
            received.append(json.loads(exact(server, length)))
            assert server.recv(1) == b""
            response = {
                "version": 1,
                "archive_instance_id": ARCHIVE,
                "receipt": {"conversations": 1, "created": 1, "updated": 0, "unchanged": 0},
            }
            if reply == "wrong_archive":
                response["archive_instance_id"] = "different"
            if reply == "wrong_cardinality":
                response["receipt"] = {
                    "conversations": 2,
                    "created": 1,
                    "updated": 1,
                    "unchanged": 0,
                }
            if reply == "explicit_refusal":
                response = {"version": 1, "error": "requires_reconciliation"}
            body = json.dumps(response).encode()
            if reply == "duplicate":
                body = b'{"version":1,' + body[1:]
            if reply == "short":
                server.sendall(struct.pack("!I", len(body)) + body[:3])
            else:
                server.sendall(
                    struct.pack("!I", len(body)) + body + (b"x" if reply == "trailing" else b"")
                )

    worker = threading.Thread(target=serve)
    worker.start()
    try:
        if error:
            with pytest.raises(writer.BrowserWriterError, match=error):
                writer.save_browser_packet(Path("/synthetic/socket"), 1234, PACKET)
        else:
            receipt = writer.save_browser_packet(Path("/synthetic/socket"), 1234, PACKET)
            assert receipt == {"conversations": 1, "created": 1, "updated": 0, "unchanged": 0}
    finally:
        worker.join(timeout=3)
    assert received[0]["archive_instance_id"] == ARCHIVE
    assert received[0]["conversations"][0]["messages"][0]["text"] == "Synthetic"


@pytest.mark.parametrize(
    ("expected", "response", "error", "operation"),
    [
        (None, {"version": 1, "status": "ok", "archive_instance_id": ARCHIVE}, None, "identity"),
        (ARCHIVE, {"version": 1, "status": "ok", "archive_instance_id": ARCHIVE}, None, "check"),
        (ARCHIVE, {"version": 1, "error": "archive_changed"}, "archive_changed", "check"),
        (
            ARCHIVE,
            {"version": 1, "status": "ok", "archive_instance_id": "f" * 32},
            "writer_unavailable",
            "check",
        ),
        (
            None,
            {"version": 1, "status": "ok", "archive_instance_id": ARCHIVE, "extra": []},
            "writer_unavailable",
            "identity",
        ),
        (None, None, "writer_unavailable", "identity"),
    ],
)
def test_identity_wire_correlation_without_sqlite_or_commit_error(
    monkeypatch,
    expected,
    response,
    error,
    operation,
):
    client, server = socket.socketpair()
    monkeypatch.setattr(writer.socket, "socket", lambda *_: ConnectedTestSocket(client))
    monkeypatch.setattr(writer, "_verified_peer", lambda _, uid: uid == 1234)
    received = []

    def serve():
        with server:
            server.settimeout(2)
            (length,) = struct.unpack("!I", exact(server, 4))
            received.append(json.loads(exact(server, length)))
            assert server.recv(1) == b""
            if response is not None:
                body = json.dumps(response).encode()
                server.sendall(struct.pack("!I", len(body)) + body)

    worker = threading.Thread(target=serve)
    worker.start()
    try:
        if error:
            with pytest.raises(writer.BrowserWriterError, match=error):
                writer.query_browser_writer_identity(Path("/synthetic/socket"), 1234, expected)
        else:
            assert (
                writer.query_browser_writer_identity(
                    Path("/synthetic/socket"),
                    1234,
                    expected,
                )
                == ARCHIVE
            )
    finally:
        worker.join(timeout=3)
    assert received == [
        {"version": 1, "op": operation}
        | ({"archive_instance_id": expected} if expected is not None else {})
    ]


def test_identity_real_kernel_peer_uid_denial_sends_no_request(monkeypatch):
    client, server = socket.socketpair()
    try:
        monkeypatch.setattr(writer.socket, "socket", lambda *_: ConnectedTestSocket(client))
        with pytest.raises(writer.BrowserWriterError, match="writer_unverified"):
            writer.query_browser_writer_identity(Path("/synthetic/socket"), os.geteuid() or 1234)
        assert server.recv(1) == b""
    finally:
        server.close()


@pytest.mark.parametrize("chat_id", [None, "CG-synthetic"])
def test_projection_round_trips_canonical_bytes_without_client_archive(monkeypatch, chat_id):
    operation = "status" if chat_id is None else "show"
    pretty = '{\n  "id": "CG-synthetic",\n  "title": "Монгол 🦀"\n}\n'
    response = {
        "version": 1,
        "archive_instance_id": ARCHIVE,
        "projection": operation,
        "payload": pretty,
    }
    packet = {"version": 1, "op": operation, "archive_instance_id": ARCHIVE}
    if chat_id is not None:
        response["chat_id"] = chat_id
        packet["chat_id"] = chat_id
    call = []

    def fake_wire(path, uid, body, *, write, response_limit):
        assert path == Path("/synthetic/socket") and uid == 1234
        assert write is False and response_limit == 16 * 1024 * 1024
        call.append(json.loads(body))
        return response

    monkeypatch.setattr(writer, "_exchange", fake_wire)
    if chat_id is None:
        result = writer.read_browser_writer_status(Path("/synthetic/socket"), 1234, ARCHIVE)
    else:
        result = writer.read_browser_writer_show(Path("/synthetic/socket"), 1234, ARCHIVE, chat_id)
    assert call == [packet]
    assert result == pretty.encode()


def test_show_refuses_transcript_for_wrong_id(monkeypatch):
    monkeypatch.setattr(
        writer,
        "_exchange",
        lambda *_, **__: {
            "version": 1,
            "archive_instance_id": ARCHIVE,
            "projection": "show",
            "chat_id": "CG-expected",
            "payload": '{"id": "CG-other"}\n',
        },
    )
    with pytest.raises(writer.BrowserWriterError, match="writer_unavailable"):
        writer.read_browser_writer_show(Path("/synthetic/socket"), 1234, ARCHIVE, "CG-expected")
