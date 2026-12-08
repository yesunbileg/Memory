"""Record a document write before sending its differential Google Docs payload."""

import json
import os
import re
import subprocess
import time
from contextlib import suppress
from uuid import uuid4

from ._native_helpers import bundled_helper
from .privacy import snapshot_sha256
from .rust_catalog import _BridgeError, _invalid_constant, _run_local_rust
from .rust_docs_claim_pending import claim_docs_pending
from .rust_docs_confirm_write import confirm_docs_write
from .rust_docs_preflight import preflight_route
from .rust_docs_repair import repair_route
from .rust_docs_retain_repair import adopt_retained_repair, capture_retained_repair
from .sync_timing import provider_timing
from .web_docs_protocol import editor_commands
from .web_docs_transport import DocsReconciliationRequired, DocsWebError
from .web_text_delta import text_edits, utf16_length

DOCS_LIMIT = 1_000_000
INDEX_RECEIPT_PREFIX = "Memory publication receipt "
_WRITE_TEXT_BUDGET = 64_000
_UNSAFE_CONTROL = re.compile(r"[\x00-\x08\x0b-\x1f\ue000-\uf8ff]")


def docs_text(text):
    # Google Docs exports canonical newlines as LF; normalize before journaling.
    text = text.replace("\r\n", "\n").replace("\r", "\n")
    # Preserve controls as visible escapes when the editor would drop or fold them.
    return _UNSAFE_CONTROL.sub(lambda match: f"\\u{ord(match[0]):04x}", text)


def split_document(text):
    # Explicit local qualification only; never discover a binary on PATH.
    binary = os.environ.get("MEMORY_RUST_DOCS_SPLIT_BIN")
    if binary is not None:
        return _native_split_document(binary, text)
    # Package-owned pure planner only; no untrusted executable discovery.
    if DOCS_LIMIT == 1_000_000 and type(text) is str and len(text) <= _SPLIT_REQUEST_LIMIT:
        try:
            helper = bundled_helper("memory-rust-docs")
            if helper is not None:
                payload = text.encode("utf-8")
                if len(payload) <= _SPLIT_REQUEST_LIMIT:
                    return _bundled_split_document(helper, text, payload)
        except ValueError:
            raise DocsWebError("docs_web_split_failed") from None
    return _python_split_document(text)


_SPLIT_REQUEST_LIMIT = 8 * 1024 * 1024
_SPLIT_RESPONSE_LIMIT = 64 * 1024 * 1024


def _checked_parts(parts, text):
    limit = DOCS_LIMIT - len(INDEX_RECEIPT_PREFIX) - 25
    if (
        type(parts) is not list
        or not parts
        or any(type(part) is not str or utf16_length(part) > limit for part in parts)
        or (len(parts) > 1 and any(not part for part in parts))
        or "".join(parts) != docs_text(text)
    ):
        raise ValueError
    return parts


def _bundled_split_document(binary, text, payload):
    try:
        raw = _run_local_rust(
            [str(binary), "--split-document"], request=payload,
            request_limit=_SPLIT_REQUEST_LIMIT, response_limit=_SPLIT_RESPONSE_LIMIT,
            timeout=15, child_errors=set(),
        )
        return _checked_parts(json.loads(raw, parse_constant=_invalid_constant), text)
    except (ValueError, RecursionError, _BridgeError):
        raise DocsWebError("docs_web_split_failed") from None


def _native_split_document(binary, text):
    try:
        if not os.path.isabs(binary):
            raise ValueError
        payload = text.encode("utf-8")
        if len(payload) > 8 * 1024 * 1024:
            raise ValueError
        result = subprocess.run(
            [binary, "--split-document"],
            input=payload,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            timeout=15,
            check=True,
        )
        if len(result.stdout) > 64 * 1024 * 1024:
            raise ValueError
        return _checked_parts(json.loads(result.stdout), text)
    except (OSError, ValueError, RecursionError, subprocess.SubprocessError):
        # Never retry through the other planner after an explicitly opted-in failure.
        raise DocsWebError("docs_web_split_failed") from None


def _python_split_document(text):
    text = docs_text(text)
    limit = DOCS_LIMIT - len(INDEX_RECEIPT_PREFIX) - 25
    parts = []
    while utf16_length(text) > limit:
        stop = len(text.encode("utf-16-le")[: limit * 2].decode("utf-16-le", errors="ignore"))
        newline = text.rfind("\n", max(0, stop - 8192), stop)
        end = newline + 1 if newline >= 0 else stop
        parts.append(text[:end])
        text = text[end:]
    return [*parts, text]


def _next_target(before, after):
    """Bound seed writes and other large edits without resending their unchanged context."""
    edits = text_edits(before, after)
    if sum(len(edit.text) + 64 for edit in edits) <= _WRITE_TEXT_BUDGET:
        return after
    # Apply the largest prefix of the ordered edits that fits a provider write.
    result = before.encode("utf-16-le")
    budget = _WRITE_TEXT_BUDGET
    for edit in edits:
        budget -= 64
        if budget <= 0:
            break
        text = edit.text[:budget]
        result = result[: edit.start * 2] + text.encode("utf-16-le") + result[edit.end * 2 :]
        budget -= len(text)
    return result.decode("utf-16-le")


class DocumentJournal:
    def __init__(
        self,
        store,
        provider,
        document_id,
        *,
        on_write=None,
        before_mutation=None,
        pending_claim=None,
    ):
        self.store = store
        self.db = store.connection
        self.provider = provider
        self.document_id = document_id
        self.key = f"docs-web:{document_id}"
        self.write_payload_bytes = 0
        self.repaired = False
        self.on_write = on_write
        self.before_mutation = before_mutation
        self.pending_claim = pending_claim

    def _check_mutation(self):
        if self.before_mutation:
            self.before_mutation()

    def _load(self):
        row = self.db.execute("SELECT value FROM checkpoints WHERE key=?", (self.key,)).fetchone()
        return json.loads(row[0]) if row else {"text": ""}

    def _save(self, record):
        with self.db:
            self.db.execute(
                "INSERT OR REPLACE INTO checkpoints VALUES(?,?)",
                (self.key, json.dumps(record, ensure_ascii=False)),
            )

    async def _write(self, *args, **kwargs):
        self._check_mutation()
        started = time.monotonic()
        sent = await self.provider.write(*args, **kwargs)
        if self.on_write and type(sent) is int and sent > 0:
            # Positive bytes are the transport's confirmed save-payload count.
            # Reconciliation without a new write returns zero.
            with suppress(Exception):
                self.on_write(sent, time.monotonic() - started)
        return sent

    async def _send(self, record):
        before = record["text"]
        pending = record["pending"]
        after = pending["text"]
        try:
            sent = await self._write(
                self.document_id,
                pending["id"],
                snapshot_sha256(before),
                snapshot_sha256(after),
                editor_commands(text_edits(before, after)),
                recovering=False,
            )
        except DocsWebError as error:
            if error.definitely_not_sent or error.code == "docs_web_not_sent":
                self._save({"text": before})
            raise
        self.write_payload_bytes += sent
        self._save({"text": after})

    async def verify_remote(self, text):
        """Independently attest the committed model before linking or indexing it."""
        text = docs_text(text)
        record = self._load()
        if record != {"text": text}:
            raise DocsWebError("docs_web_uncertain")
        remote = await self.provider.call("check", id=self.document_id)
        if remote.get("hash") != snapshot_sha256(text):
            raise DocsWebError("docs_web_conflict")
        if type(remote.get("revision")) is not int or remote["revision"] < 0:
            raise DocsWebError("docs_web_uncertain")
        return remote["revision"]

    async def _prove_pending_hash(self, before, after):
        try:
            remote = await self.provider.call("check", id=self.document_id)
        except (DocsWebError, OSError, TimeoutError):
            raise DocsReconciliationRequired("read_unavailable") from None
        if not isinstance(remote, dict):
            raise DocsReconciliationRequired("read_unavailable")
        digest = remote.get("hash")
        revision = remote.get("revision")
        if (
            type(revision) is not int
            or revision < 0
            or not isinstance(digest, str)
            or not re.fullmatch(r"[0-9a-f]{64}", digest)
        ):
            raise DocsReconciliationRequired("read_unavailable")
        if digest != after:
            raise DocsReconciliationRequired(
                "prior_revision" if digest == before else "other_revision"
            )
        return digest, revision

    async def preflight_pending(self):
        """Observe a held part before any other part of a batch can be changed."""
        record = self._load()
        route = preflight_route(record)
        if route == "pending":
            await self._prove_pending_hash(
                snapshot_sha256(record["text"]), snapshot_sha256(record["pending"]["text"])
            )
        elif route == "repair_pending":
            pending = record["repair_pending"]
            await self._prove_pending_hash(pending["before"], pending["after"])
        elif route == "hold":
            # A legacy repair journal cannot prove an intermediate snapshot.
            # The single-document repair path can still verify its exact target.
            raise DocsReconciliationRequired("read_unavailable")

    async def _observe_pending_write(self, record):
        """A fresh editor read can confirm a save; it cannot authorize a replay."""
        after = record["pending"]["text"]
        remote_sha, remote_revision = await self._prove_pending_hash(
            snapshot_sha256(record["text"]), snapshot_sha256(after)
        )
        # Discard any in-memory packet for this now-proved write before a
        # later approved revision reuses the editor. Close is never a save.
        try:
            await self.provider.call("close", id=self.document_id)
        except (DocsWebError, OSError, TimeoutError):
            raise DocsReconciliationRequired("read_unavailable") from None
        self._check_mutation()
        if self._load() != record:
            raise DocsReconciliationRequired("journal_changed")
        adopted = confirm_docs_write(
            self.store, self.document_id, record, remote_sha, remote_revision
        )
        if isinstance(adopted, str):
            raise DocsReconciliationRequired(adopted)
        if adopted is None:
            self._save({"text": after})

    async def sync(self, text):
        self.write_payload_bytes = 0
        self.repaired = False
        text = docs_text(text)
        record = self._load()
        if "repair" in record:
            raise DocsWebError("docs_web_uncertain")
        if "pending" in record:
            await self._observe_pending_write(record)
            record = self._load()
        while record["text"] != text:
            # Opening the document first keeps a closed browser from creating an uncertain write.
            prepared = await self.provider.call(
                "prepare", id=self.document_id, known=snapshot_sha256(record["text"])
            )
            if prepared.get("status") != "ready":
                raise DocsWebError("docs_web_conflict")
            self._check_mutation()
            pending = {"id": uuid4().hex, "text": _next_target(record["text"], text)}
            claimed = (
                claim_docs_pending(
                    self.store, self.document_id, record, pending, self.pending_claim
                )
                if self.pending_claim is not None and self.before_mutation is not None
                else None
            )
            if isinstance(claimed, str):
                raise DocsReconciliationRequired(claimed)
            record["pending"] = pending
            if claimed is None:
                self._save(record)
            await self._send(record)
            record = self._load()
        return self.write_payload_bytes

    async def matches_remote(self, text, *, editor_only=False):
        known = snapshot_sha256(text)
        inspect_editor = getattr(self.provider, "inspect_editor", None) if editor_only else None
        if callable(inspect_editor):
            with provider_timing("docs_editor"):
                actual = await inspect_editor(self.document_id, known)
        else:
            with provider_timing("docs_single_proof"):
                actual = await self.provider.call("inspect", id=self.document_id, known=known)
        if not isinstance(actual, dict):
            raise DocsWebError("docs_web_uncertain")
        received = actual.get("hash")
        if actual.get("status") == "ready" and received == known:
            return True
        if (
            actual.get("status") == "changed"
            and isinstance(received, str)
            and re.fullmatch(r"[0-9a-f]{64}", received)
            and received != known
        ):
            return False
        raise DocsWebError("docs_web_uncertain")

    async def sync_mirror(self, text, *, repair_target=None):
        """Restore a managed copy from the archive, including remote-only edits."""
        self.write_payload_bytes = 0
        self.repaired = False
        text = docs_text(text)
        record = self._load()
        if "repair" not in record:
            try:
                if record == {"text": text}:
                    if await self.matches_remote(text):
                        return 0
                else:
                    return await self.sync(text)
            except DocsWebError as error:
                if error.code != "docs_web_conflict" or "pending" in self._load():
                    # A conflict reported after submitting a packet does not
                    # establish that it was never applied.
                    raise
            self._save({"text": self._load()["text"], "repair": True, "repair_pending": None})

        self.repaired = True
        if repair_target is not None:
            text = docs_text(repair_target())
        previous_hash = None
        while True:
            record = self._load()
            route = repair_route(record)
            retained = record.get("repair_pending")
            witness = (
                capture_retained_repair(self.store, self.document_id, record)
                if route == "retained" and self.before_mutation is not None
                else None
            )
            requires_proof = route != "fresh"
            try:
                actual = await self.provider.read_repair_base(self.document_id)
            except (DocsWebError, OSError, TimeoutError):
                if requires_proof:
                    raise DocsReconciliationRequired("read_unavailable") from None
                raise
            before = actual.get("text") if isinstance(actual, dict) else None
            before_hash = actual.get("hash") if isinstance(actual, dict) else None
            revision = actual.get("revision") if isinstance(actual, dict) else None
            if (
                not isinstance(before, str)
                or snapshot_sha256(before) != before_hash
                or type(revision) is not int
                or revision < 0
            ):
                if requires_proof:
                    raise DocsReconciliationRequired("read_unavailable")
                raise DocsWebError("docs_web_uncertain")
            self._check_mutation()
            if self._load() != record:
                raise DocsReconciliationRequired("journal_changed")
            if route == "retained":
                if before_hash != retained["after"]:
                    raise DocsReconciliationRequired(
                        "prior_revision" if before_hash == retained["before"] else "other_revision"
                    )
                await self.provider.call("close", id=self.document_id)
                self._check_mutation()
                if self._load() != record:
                    raise DocsReconciliationRequired("journal_changed")
                if witness is not None:
                    adopt_retained_repair(
                        self.store, self.document_id, record, before_hash, revision, witness
                    )
                else:
                    record["repair_pending"] = None
                    self._save(record)
            elif route == "legacy" and before != text:
                # Legacy journals did not retain a candidate hash. Only the
                # exact approved final text can resolve that ambiguity.
                raise DocsReconciliationRequired("other_revision")
            if before == text:
                self._save({"text": text})
                return self.write_payload_bytes
            if before_hash == previous_hash:
                raise DocsWebError("docs_web_uncertain")
            previous_hash = before_hash
            after = _next_target(before, text)
            after_hash = snapshot_sha256(after)
            edits = editor_commands(text_edits(before, after))
            # Retain evidence, not remote-only private content, before a write.
            record["repair_pending"] = {"before": before_hash, "after": after_hash}
            self._save(record)
            try:
                self.write_payload_bytes += await self._write(
                    self.document_id,
                    uuid4().hex,
                    before_hash,
                    after_hash,
                    edits,
                    recovering=False,
                )
            except DocsWebError as error:
                if error.definitely_not_sent or error.code == "docs_web_not_sent":
                    record["repair_pending"] = None
                    self._save(record)
                raise
            if after == text:
                self._save({"text": text})
                return self.write_payload_bytes
            # Keep the proved intermediate digest until a new read confirms
            # that the editor sees it; a stale read must not replay that write.
