"""Use a signed-in Brave editor session to send Google Docs web edits."""

import asyncio
import json
import logging
import os
import re
import tempfile
from pathlib import Path

from .web_docs_protocol import confirmed_revision

MAX_INSPECT_BATCH = 4
# One batch allows the cold worker (20s), export page navigation (12s),
# and overlapping export fetches (10s) before treating the bridge as hung.
_INSPECT_BATCH_TIMEOUT = 50

_DRIVER = Path(__file__).with_name("web_docs_driver.js")
_RESULT = re.compile(r"(?:^|\n)(?:\[log\] )?AI_MEMORY_DOCS_RESULT=(\{[^\r\n]*\})")

_LOGGER = logging.getLogger(__name__)
_DIAGNOSTICS = frozenset(
    {
        "preflight_failed",
        "save_timeout",
        "save_connection_failed",
        "save_http_failure",
        "save_response_invalid_json",
        "save_bridge_failed",
        "save_ack_invalid",
        "worker_reply_timeout",
        "worker_unavailable",
        "worker_response_invalid",
    }
)


class DocsWebError(RuntimeError):
    def __init__(self, code, *, definitely_not_sent=False, diagnostic=None):
        super().__init__("Google Docs web sync could not confirm the operation")
        self.code = code
        self.definitely_not_sent = definitely_not_sent
        self.diagnostic = (
            diagnostic if type(diagnostic) is str and diagnostic in _DIAGNOSTICS else None
        )


class DocsReconciliationRequired(DocsWebError):
    """A retained write that cannot be proved committed and must not be replayed."""

    code_value = "docs_web_reconciliation_required"
    observations = frozenset(
        {"prior_revision", "other_revision", "read_unavailable", "journal_changed"}
    )

    def __init__(self, observation):
        super().__init__(self.code_value)
        self.observation = observation if observation in self.observations else "read_unavailable"


class WebDocsTransport:
    async def call(self, action, **payload):
        result, _ = await self._operation(action, payload)
        return result

    async def release(self):
        return await self.call("release")

    async def inspect_many(self, entries):
        """Return matching export proofs only; False requires authoritative inspection."""
        try:
            async with asyncio.timeout(_INSPECT_BATCH_TIMEOUT):
                result = await self.call(
                    "inspect_many", entries=[{"id": doc, "known": known} for doc, known in entries]
                )
        except TimeoutError:
            # Unknown batch outcome, not negative per-document evidence.
            # BackgroundDocsTransport resets its serial worker on cancellation.
            raise DocsWebError("docs_web_uncertain", diagnostic="worker_reply_timeout") from None
        matches = result.get("matches")
        if (
            result.get("status") != "inspected"
            or not isinstance(matches, list)
            or len(matches) != len(entries)
            or any(type(value) is not bool for value in matches)
        ):
            raise DocsWebError("docs_web_uncertain")
        return matches

    async def inspect_editor(self, doc, known):
        return await self.call("inspect_editor", id=doc, known=known)

    async def read_repair_base(self, doc):
        result, content = await self._operation("read_repair_base", {"id": doc})
        return {**result, "text": content}

    async def _run_script(self, file):
        raise NotImplementedError("A Docs worker transport is required")

    async def _operation(self, action, payload):
        with tempfile.TemporaryDirectory(prefix="ai-memory-docs-web-") as directory:
            file = Path(directory) / "operation.js"
            content_file = Path(directory) / "repair.txt"
            if action == "read_repair_base":
                payload = {**payload, "output": str(content_file)}
            with os.fdopen(os.open(file, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "w") as run:
                run.write(f"const input = {json.dumps({'action': action, **payload})};\n")
                run.write(_DRIVER.read_text(encoding="utf-8"))
            try:
                output, status = await self._run_script(file)
            except TimeoutError:
                raise DocsWebError(
                    "docs_web_uncertain", diagnostic="worker_reply_timeout"
                ) from None
            content = None
            if action == "read_repair_base" and content_file.is_file():
                try:
                    with content_file.open(encoding="utf-8", newline="") as source:
                        content = source.read()
                except (UnicodeError, OSError):
                    raise DocsWebError("docs_web_uncertain") from None
        matches = _RESULT.findall(output)
        if status or len(matches) != 1:
            if action in {"create", "write"} and "extension is not connected" in output:
                raise DocsWebError("docs_web_not_sent", definitely_not_sent=True)
            raise DocsWebError("docs_web_unavailable", diagnostic="worker_response_invalid")
        try:
            result = json.loads(matches[0])
        except ValueError:
            raise DocsWebError("docs_web_uncertain", diagnostic="worker_response_invalid") from None
        if not isinstance(result, dict):
            raise DocsWebError("docs_web_uncertain", diagnostic="worker_response_invalid")
        if result.get("status") == "unavailable":
            raise DocsWebError("docs_web_unavailable")
        if result.get("status") == "auth_required":
            raise DocsWebError("docs_web_auth_required", diagnostic=result.get("diagnostic"))
        return result, content

    async def create(self, title):
        result = await self.call("create", title=title)
        doc = result.get("id")
        if not isinstance(doc, str) or not re.fullmatch(r"[\w-]{20,150}", doc):
            raise DocsWebError("docs_web_uncertain")
        return doc

    async def confirm_title(self, doc, title):
        result = await self.call("title", id=doc, title=title)
        if result.get("status") != "named":
            raise DocsWebError("docs_web_title_unconfirmed")

    async def write(self, doc, transaction, before, after, commands, *, recovering):
        try:
            return await self._write_with_ack(
                doc, transaction, before, after, commands, recovering=recovering
            )
        except DocsWebError as error:
            if error.diagnostic:
                _LOGGER.warning("Google Docs write diagnostic: %s", error.diagnostic)
            raise

    async def _write_with_ack(self, doc, transaction, before, after, commands, *, recovering):
        result = await self.call(
            "write",
            id=doc,
            transaction=transaction,
            before=before,
            after=after,
            commands=commands,
            recover=recovering,
        )
        if result.get("status") == "committed":
            if type(result.get("bytes")) is not int or result["bytes"] != 0:
                raise DocsWebError("docs_web_uncertain")
            return 0
        if result.get("status") == "conflict":
            raise DocsWebError("docs_web_conflict")
        if result.get("status") == "not_sent":
            raise DocsWebError("docs_web_not_sent", diagnostic=result.get("diagnostic"))
        if result.get("status") != "submitted":
            raise DocsWebError("docs_web_uncertain", diagnostic=result.get("diagnostic"))
        previous, ack, count = result.get("previous"), result.get("ack"), result.get("bytes")
        if not (
            type(previous) is int
            and previous >= 0
            and type(count) is int
            and count > 0
            and isinstance(ack, dict)
            and type(ack.get("http")) is int
            and 200 <= ack["http"] < 300
        ):
            raise DocsWebError("docs_web_uncertain", diagnostic="save_ack_invalid")
        metadata = ack.get("metadata")
        if isinstance(metadata, dict) and metadata.get("needsTransformOnClient") is True:
            # The server may have applied a transformed stale packet. Keep the
            # journal pending and show a conflict; never attest this response.
            raise DocsWebError("docs_web_conflict")
        if confirmed_revision(ack, previous) is None:
            raise DocsWebError("docs_web_uncertain", diagnostic="save_ack_invalid")
        return count
