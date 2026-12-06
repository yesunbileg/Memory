"""Atomic browser ingestion and the legacy loopback HTTP receiver.

Public health, authenticated connection checks, and hstry ``POST /ingest`` are exposed.
Capture archives locally; publication runs after the packet commits.
Receipts count accepted conversation records, partitioned into created, updated
(actual stored revision change), and unchanged replay. A nonzero
capture_conflicts count separately reports conversations with tied alternates.
"""

from __future__ import annotations

import hashlib
import hmac
import json
import re
import sqlite3
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path

from .connection import archive_identity, receiver_proof
from .normalization import normalize_conversation
from .store import DOT_EXTERNAL_PREFIX, Store

MAX_BODY_BYTES = 16 * 1024 * 1024
MAX_CONVERSATIONS = 100
DOT_WEB_ADAPTER = "dot-web"
_DOT_ROOM_ID = re.compile(r"[0-9a-f]{64}~[0-9a-f]{32}")
_PLATFORMS = {
    "chatgpt-web": "chatgpt",
    DOT_WEB_ADAPTER: "chatgpt",
    "claude-web": "claude",
    "gemini": "gemini",
    "gemini-web": "gemini",
}
_EXTENSION_ORIGIN = re.compile(
    r"(?:chrome-extension://[a-p]{32}|moz-extension://[0-9a-fA-F-]{36})\Z"
)
_CAPTURE_ACCOUNT_PREFIX = "browser-principal-v1:"
_CAPTURE_ACCOUNT_FIELDS = {
    "chatgpt-web": "accountId",
    DOT_WEB_ADAPTER: "accountId",
    "claude-web": "orgId",
}


def _capture_account(packet, raw, metadata, projection=None):
    """Resolve the archive account or independently check a native account plan."""
    candidates = (
        metadata.get("accountId"),
        metadata.get("orgId"),
        raw.get("account"),
        packet.get("account"),
        packet["source"],
    )
    slot = next(i for i, candidate in enumerate(candidates) if candidate)
    account = candidates[slot]
    if not isinstance(account, str) or len(account) > 1024:
        raise ValueError("invalid account")
    digest = None
    if "capturePrincipal" in metadata:
        field = _CAPTURE_ACCOUNT_FIELDS.get(packet["adapter"])
        principal = metadata["capturePrincipal"]
        if (
            field is None
            or not isinstance(principal, list)
            or len(principal) != 2
            or any(
                not isinstance(value, str) or not re.fullmatch(r"[A-Za-z0-9_-]{1,256}", value)
                for value in principal
            )
            or principal[1] != metadata.get(field)
            or principal[1] != account
        ):
            raise ValueError("invalid verified capture principal")
        encoded = json.dumps(principal, separators=(",", ":")).encode()
        digest = hashlib.sha256(encoded).hexdigest()
    elif account.startswith(_CAPTURE_ACCOUNT_PREFIX):
        raise ValueError("reserved capture account namespace")
    if projection is not None:
        if (
            type(projection) is not list
            or len(projection) != 2
            or type(projection[0]) is not int
            or projection != [slot, digest]
        ):
            raise ValueError("native capture account mismatch")
        # The native plan determines the resolved writer identity; its exact
        # slot and digest were independently cross-checked above.
        slot, digest = projection
        account = candidates[slot]
    return account if digest is None else _CAPTURE_ACCOUNT_PREFIX + digest


def _verified_capture_accounts(packet, projection):
    captures = packet.get("conversations")
    if (
        type(captures) is not list
        or type(projection) is not list
        or len(captures) != len(projection)
        or len(captures) > MAX_CONVERSATIONS
    ):
        raise ValueError("native capture account count mismatch")
    accounts = []
    for raw, row in zip(captures, projection, strict=True):
        if type(raw) is not dict or type(raw.get("metadata", {})) is not dict or row is None:
            raise ValueError("native capture account shape mismatch")
        accounts.append(_capture_account(packet, raw, raw.get("metadata", {}), row))
    return tuple(accounts)


def _normalize_packet(packet: object, *, verified_accounts=None) -> list[dict]:
    if not isinstance(packet, dict):
        raise ValueError("invalid packet")
    adapter = packet.get("adapter")
    if not isinstance(adapter, str) or adapter not in _PLATFORMS:
        raise ValueError("unsupported browser adapter")
    source = packet.get("source")
    if not isinstance(source, str) or not re.fullmatch(r"[a-zA-Z0-9_-]{1,128}", source):
        raise ValueError("invalid source")
    dot = adapter == DOT_WEB_ADAPTER
    if dot != (source == DOT_WEB_ADAPTER):
        raise ValueError("invalid Dot source")
    conversations = packet.get("conversations")
    if not isinstance(conversations, list) or len(conversations) > MAX_CONVERSATIONS:
        raise ValueError("invalid conversation list")
    if verified_accounts is not None and len(verified_accounts) != len(conversations):
        raise ValueError("native capture account count mismatch")
    result = []
    for index, raw in enumerate(conversations):
        if not isinstance(raw, dict):
            raise ValueError("invalid conversation")
        for field in ("title", "workspace", "externalId"):
            if raw.get(field) is not None and not isinstance(raw[field], str):
                raise ValueError("invalid conversation metadata")
        metadata = raw.get("metadata", {})
        if not isinstance(metadata, dict):
            raise ValueError("invalid conversation metadata")
        external_id = raw.get("externalId")
        namespaced = isinstance(external_id, str) and external_id.startswith(DOT_EXTERNAL_PREFIX)
        if dot:
            room_id = external_id[len(DOT_EXTERNAL_PREFIX) :] if namespaced else ""
            if (
                not _DOT_ROOM_ID.fullmatch(room_id)
                or metadata.get("url") != f"https://chatgpt.com/dots/{room_id}"
                or "capturePrincipal" not in metadata
            ):
                raise ValueError("invalid Dot identity")
        elif _PLATFORMS[adapter] == "chatgpt" and namespaced:
            raise ValueError("reserved Dot conversation namespace")
        account = (
            _capture_account(packet, raw, metadata)
            if verified_accounts is None
            else verified_accounts[index]
        )
        raw_messages = raw.get("messages")
        if not isinstance(raw_messages, list):
            raise ValueError("invalid messages")
        for message in raw_messages:
            if not isinstance(message, dict):
                raise ValueError("invalid message")
            if message.get("content") is not None and not isinstance(message["content"], str):
                raise ValueError("invalid message content")
            if message.get("metadata") is not None and not isinstance(message["metadata"], dict):
                raise ValueError("invalid message metadata")
            parts = message.get("parts")
            if parts is not None and (
                not isinstance(parts, list) or any(not isinstance(part, dict) for part in parts)
            ):
                raise ValueError("invalid message parts")
            if parts and any(
                part.get("text") is not None and not isinstance(part["text"], str) for part in parts
            ):
                raise ValueError("invalid part text")
        conversation = normalize_conversation(raw, _PLATFORMS[adapter], account)
        # Validate the complete batch before entering the archive write transaction.
        # Escaped unpaired surrogates are JSON strings but cannot be stored as
        # lossless UTF-8 text.
        json.dumps(conversation, ensure_ascii=False).encode("utf-8")
        ids = [message["native_id"] for message in conversation["messages"]]
        if dot and any(
            native_id.startswith("derived:") or len(native_id) > 256 for native_id in ids
        ):
            raise ValueError("Dot capture requires stable native message IDs")
        if len(set(ids)) != len(ids):
            raise ValueError("duplicate message IDs")
        result.append(conversation)
    return result


class ArchiveChanged(ValueError):
    pass


def save_packet(store: Store, packet: dict, *, verified_accounts=None, transaction=None) -> dict:
    """A positive receipt is published only after the complete packet commits."""
    conversations = _normalize_packet(packet, verified_accounts=verified_accounts)
    expected = packet.get("archive_instance_id")
    created = updated = unchanged = conflicts = 0
    with (transaction or store.import_transaction)():
        if expected is not None and expected != store.archive_instance_id():
            raise ArchiveChanged("Archive changed")
        for conversation in conversations:
            result = store.ingest_outcome(conversation, reconcile_order=True)
            conflicts += result.capture_conflict
            if result.created:
                created += 1
            elif result.updated:
                updated += 1
            else:
                unchanged += 1
    receipt = {
        "conversations": len(conversations),
        "created": created,
        "updated": updated,
        "unchanged": unchanged,
    }
    if conflicts:
        receipt["capture_conflicts"] = conflicts
    return receipt


def make_server(db_path: Path, token: str, port: int = 0) -> HTTPServer:
    """Return a server bound to 127.0.0.1; the caller owns serve/shutdown."""
    if not isinstance(token, str) or not token or "\r" in token or "\n" in token:
        raise ValueError("A nonempty ingest token is required")
    db_path = Path(db_path).expanduser().resolve()
    expected_auth = ("Bearer " + token).encode("utf-8")

    class Handler(BaseHTTPRequestHandler):
        server_version = "AI-Memory"
        sys_version = ""
        # Closing each request also prevents unconsumed oversized bodies from
        # being interpreted as another request on a persistent connection.
        protocol_version = "HTTP/1.0"

        def setup(self):
            super().setup()
            self.connection.settimeout(5)

        def log_message(self, format, *args):
            # Paths, tokens, and source text must never reach default HTTP logs.
            pass

        def _allowed_origin(self, origin: str) -> bool:
            return bool(_EXTENSION_ORIGIN.fullmatch(origin)) or origin in {
                f"http://127.0.0.1:{self.server.server_port}",
                f"http://localhost:{self.server.server_port}",
            }

        def _boundary(self) -> bool:
            hosts = self.headers.get_all("Host", [])
            origins = self.headers.get_all("Origin", [])
            if len(hosts) != 1 or hosts[0] not in {
                f"127.0.0.1:{self.server.server_port}",
                f"localhost:{self.server.server_port}",
            }:
                self._reply(403, {"error": "untrusted_host"}, cors=False)
                return False
            if len(origins) > 1 or (origins and not self._allowed_origin(origins[0])):
                self._reply(403, {"error": "untrusted_origin"}, cors=False)
                return False
            return True

        def _reply(
            self,
            status: int,
            data: dict | None = None,
            *,
            cors: bool = True,
            preflight: bool = False,
        ):
            body = (
                json.dumps(data, ensure_ascii=True, separators=(",", ":")).encode("utf-8")
                if data is not None
                else b""
            )
            self.send_response(status)
            self.send_header("Content-Type", "application/json; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Cache-Control", "no-store")
            self.send_header("X-Content-Type-Options", "nosniff")
            origin = self.headers.get("Origin")
            if cors and origin and self._allowed_origin(origin):
                self.send_header("Access-Control-Allow-Origin", origin)
                self.send_header("Vary", "Origin")
                if preflight:
                    self.send_header("Access-Control-Allow-Methods", "POST")
                    self.send_header("Access-Control-Allow-Headers", "Authorization, Content-Type")
                    self.send_header("Access-Control-Max-Age", "600")
                    if self.headers.get("Access-Control-Request-Private-Network") == "true":
                        self.send_header("Access-Control-Allow-Private-Network", "true")
            self.end_headers()
            if body:
                self.wfile.write(body)

        def do_GET(self):
            if self._boundary():
                self._reply(200, {"status": "ok"}) if self.path == "/health" else self._reply(
                    404, {"error": "not_found"}
                )

        def do_OPTIONS(self):
            if not self._boundary():
                return
            requested = {
                header.strip().lower()
                for header in self.headers.get("Access-Control-Request-Headers", "").split(",")
                if header.strip()
            }
            if self.path not in {"/ingest", "/auth/check"}:
                self._reply(404, {"error": "not_found"})
            elif (
                not self.headers.get("Origin")
                or self.headers.get("Access-Control-Request-Method") != "POST"
                or not requested <= {"authorization", "content-type"}
            ):
                self._reply(403, {"error": "invalid_preflight"})
            else:
                self._reply(204, preflight=True)

        def do_POST(self):
            if not self._boundary():
                return
            if self.path not in {"/ingest", "/auth/check", "/auth/probe"}:
                self._reply(404, {"error": "not_found"})
                return
            authorization = self.headers.get_all("Authorization", [])
            if self.path != "/auth/probe" and (
                len(authorization) != 1
                or not hmac.compare_digest(authorization[0].encode("utf-8"), expected_auth)
            ):
                self._reply(401, {"error": "unauthorized"})
                return
            lengths = self.headers.get_all("Content-Length", [])
            if (
                self.headers.get("Transfer-Encoding")
                or len(lengths) != 1
                or not lengths[0].isascii()
                or not lengths[0].isdecimal()
            ):
                self._reply(400, {"error": "invalid_body_length"})
                return
            if len(lengths[0]) > 20:
                self._reply(413, {"error": "body_too_large"})
                return
            length = int(lengths[0])
            if length > MAX_BODY_BYTES:
                self._reply(413, {"error": "body_too_large"})
                return
            if (
                self.headers.get("Content-Type", "").split(";", 1)[0].strip().lower()
                != "application/json"
            ):
                self._reply(415, {"error": "json_required"})
                return
            try:
                raw = self.rfile.read(length)
                if len(raw) != length:
                    raise ValueError("incomplete body")
                packet = json.loads(raw.decode("utf-8")) if raw else {}
                if self.path == "/auth/probe":
                    challenge = packet.get("challenge") if isinstance(packet, dict) else None
                    if not isinstance(challenge, str) or not re.fullmatch(
                        "[0-9a-f]{64}", challenge
                    ):
                        raise ValueError("invalid challenge")
                    with Store(db_path) as store:
                        instance = store.archive_instance_id()
                    location = archive_identity(db_path)
                    proof = receiver_proof(token, challenge, location, instance)
                    self._reply(
                        200,
                        {
                            "status": "ok",
                            "service": "ai-memory",
                            "schema": 1,
                            "archive_instance_id": instance,
                            "archive_id": location,
                            "proof": proof,
                        },
                    )
                    return
                if self.path == "/auth/check":
                    if not isinstance(packet, dict) or packet:
                        raise ValueError("connection check requires an empty object")
                    with Store(db_path) as store:
                        instance_id = store.archive_instance_id()
                    self._reply(
                        200,
                        {
                            "status": "ok",
                            "service": "ai-memory",
                            "schema": 1,
                            "archive_id": archive_identity(db_path),
                            "archive_instance_id": instance_id,
                        },
                    )
                    return
                with Store(db_path) as store:
                    receipt = save_packet(store, packet)
            except ArchiveChanged:
                self._reply(409, {"error": "archive_changed"})
                return
            except sqlite3.OperationalError:
                self._reply(503, {"error": "archive_unavailable"})
                return
            except (ValueError, TypeError, UnicodeError, RecursionError, TimeoutError):
                self._reply(400, {"error": "invalid_payload"})
                return
            self._reply(200, receipt)

    return HTTPServer(("127.0.0.1", port), Handler)
