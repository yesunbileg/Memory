"""Live archive access for mem.py. Reads never initialize or migrate an archive."""

from __future__ import annotations

import asyncio
import json
import math
import os
import re
import signal
import sqlite3
import subprocess
import sys
from contextlib import closing, contextmanager, suppress
from dataclasses import dataclass
from datetime import datetime
from pathlib import Path

DEFAULT_REPO = Path(__file__).resolve().parent
_PACKAGED = __package__ == "ai_memory"
PROVIDER_LABELS = {
    "chatgpt": "ChatGPT",
    "claude": "Claude",
    "gemini": "Gemini",
    "codex": "Codex",
    "opencode": "OpenCode",
}
_BROWSER_FOLDERS = {
    "Brave": "BraveSoftware/Brave-Browser",
    "Chrome": "google-chrome",
    "Chromium": "chromium",
}
_CONTROL = re.compile(r"[\x00-\x08\x0b-\x1f\x7f-\x9f]")
_SYNC_OPERATIONS = {"sync", "auto-sync"}
_WORKER_LINE_LIMIT = 1024 * 1024
_STOP_GRACE = 2.0
_SYNC_STOP_GRACE = 5.0
_TIMEOUTS = {
    "ask": 420,
    "check": 90,
    "login": 165,
    "docs-connect": 90,
    "setup": 205,
    **dict.fromkeys(_SYNC_OPERATIONS, 1800),
}


class BackendError(RuntimeError):
    """Display-safe operation failure."""

    def __init__(self, message: str, *, code: str = "operation_failed") -> None:
        super().__init__(message)
        self.code = code


@dataclass(frozen=True)
class Citation:
    label: str
    source_id: str
    revision: int
    chat_id: str = ""
    message_id: str = ""
    number: int = 0
    stale: bool = False
    passage: str = ""


def display_text(value: str) -> str:
    return _CONTROL.sub("", value.replace("\r\n", "\n").replace("\r", "\n"))


def _single_line(value: str) -> str:
    return " ".join(display_text(value).split())


def _epoch(value: str | None) -> float:
    if value:
        try:
            return datetime.fromisoformat(value).timestamp()
        except (ValueError, OSError, OverflowError):
            pass
    return 0.0


def _use_repo(repo: Path) -> None:
    source = repo / "src"
    if not (source / "ai_memory" / "store.py").is_file():
        raise BackendError(
            "AI Memory-ийн хавтас олдсонгүй. AI_MEMORY_REPO-г шалгана уу.",
            code="repository_missing",
        )
    if str(source) not in sys.path:
        sys.path.insert(0, str(source))


_RUST_PROGRESS_FIELDS = frozenset(
    {
        "phase",
        "tasks_processed",
        "tasks_completed",
        "tasks_total",
        "upload_bytes_acknowledged",
        "docs_write_bytes_acknowledged",
        "upload_seconds",
        "docs_write_seconds",
    }
)


def rust_progress_keys(activity: dict) -> frozenset[str]:
    return _RUST_PROGRESS_FIELDS.intersection(activity)


def rust_progress_payload(activity: dict) -> dict:
    """Only local, bounded presentation scalars may enter the optional formatter."""
    payload = {}
    phase = activity.get("phase")
    if isinstance(phase, str) and phase in (
        "prepare",
        "reconcile",
        "upload",
        "readiness",
        "cleanup",
    ):
        payload["phase"] = phase
    for name in (
        "tasks_processed",
        "tasks_completed",
        "tasks_total",
        "upload_bytes_acknowledged",
        "docs_write_bytes_acknowledged",
    ):
        value = activity.get(name)
        if type(value) is int and 0 <= value <= 2**63 - 1:
            payload[name] = value
    for name in ("upload_seconds", "docs_write_seconds"):
        value = activity.get(name)
        if type(value) in (float, int) and 0 <= value <= 2**63 - 1 and math.isfinite(value):
            payload[name] = value
    return payload


class Backend:
    def __init__(
        self,
        db: Path | str | None = None,
        repo: Path | str | None = None,
        *,
        rust_progress_bin: Path | None = None,
    ) -> None:
        self.rust_progress_bin = rust_progress_bin
        selected = repo or os.environ.get("AI_MEMORY_REPO")
        if selected is None and not _PACKAGED:
            selected = DEFAULT_REPO
        self.repo = Path(selected).expanduser().resolve() if selected is not None else None
        self.default_db = (self.repo or Path.cwd()) / "data" / "conversations.sqlite"
        self.db = (
            Path(db or os.environ.get("AI_MEMORY_DB") or self.default_db).expanduser().resolve()
        )
        self._coverage_cache = {}
        if self.repo is not None:
            _use_repo(self.repo)

    def render_rust_progress(self, activity: dict, *, show_batch: bool) -> list[str] | None:
        try:
            from ai_memory.rust_catalog import _BridgeError, _run_local_rust
        except ImportError:
            return None

        binary = self.rust_progress_bin
        if (
            binary is None
            or not binary.is_absolute()
            or not binary.is_file()
            or not os.access(binary, os.X_OK)
        ):
            return None
        request = json.dumps(rust_progress_payload(activity), allow_nan=False).encode()
        try:
            raw = _run_local_rust(
                [str(binary), "--show-batch" if show_batch else "--hide-batch"],
                child_errors=set(),
                request=request,
            )
            value = json.loads(raw)
        except (_BridgeError, ValueError, RecursionError):
            return None
        if not (
            type(value) is dict
            and set(value) == {"version", "metrics"}
            and type(value["version"]) is int
            and value["version"] == 1
            and type(value["metrics"]) is list
            and len(value["metrics"]) <= 4
            and all(
                type(line) is str
                and len(line) <= 160
                and display_text(line) == line
                and "\n" not in line
                and "\t" not in line
                for line in value["metrics"]
            )
        ):
            return None
        return value["metrics"]

    @contextmanager
    def _archive(self, *, writable: bool = False):
        if not self.db.is_file():
            raise BackendError(
                "Архивын SQLite файл олдсонгүй. --db эсвэл AI_MEMORY_DB-г шалгана уу.",
                code="archive_missing",
            )
        try:
            mode = "rw" if writable else "ro"
            with closing(
                sqlite3.connect(f"{self.db.as_uri()}?mode={mode}", uri=True, timeout=2)
            ) as conn:
                conn.row_factory = sqlite3.Row
                conn.execute("BEGIN IMMEDIATE" if writable else "BEGIN")
                version = conn.execute("PRAGMA user_version").fetchone()[0]
                if version not in (1, 2, 3):
                    raise BackendError(
                        "Архивын SQLite хувилбар тохирохгүй байна.",
                        code="archive_incompatible",
                    )
                if writable:
                    from ai_memory.diagnostics import PublicInputError
                    from ai_memory.store import _validate_archive

                    # Validate through Store's existing admission check under
                    # the same writer reservation that will persist the toggle.
                    # Do not initialize or migrate the selected database here.
                    try:
                        _validate_archive(conn)
                    except PublicInputError:
                        raise BackendError(
                            "Архивын SQLite бүтэц тохирохгүй байна.",
                            code="archive_incompatible",
                        ) from None
                yield conn, version
        except sqlite3.Error as exc:
            if getattr(exc, "sqlite_errorcode", 0) & 0xFF in (
                sqlite3.SQLITE_BUSY,
                sqlite3.SQLITE_LOCKED,
            ):
                raise BackendError(
                    "Архив завгүй байна. Түр хүлээгээд дахин оролдоно уу.",
                    code="archive_busy",
                ) from None
            raise BackendError(
                "Архивыг уншиж чадсангүй. SQLite файл болон эрхээ шалгана уу.",
                code="archive_unreadable",
            ) from None
        except (OSError, ValueError):
            raise BackendError(
                "Архивын тохиргоог уншиж чадсангүй.", code="archive_unreadable"
            ) from None

    @staticmethod
    def _view(conn):
        from ai_memory.store import Store

        # Store's query helpers only require this connection. Its constructor also
        # configures WAL and migrates databases, so reads use the read-only transaction.
        view = Store.__new__(Store)
        view.connection = conn
        return view

    def snapshot(self) -> dict:
        from ai_memory.publication import (
            allowed_sources,
            current_segments,
            published_message_counts,
        )
        from ai_memory.rust_live_sync_clock import read_auto_due
        from ai_memory.sync_activity import observed_archive_file_identity, read_sync_activity

        file_identity = observed_archive_file_identity(self.db)
        with self._archive() as (conn, version):
            data_version = conn.execute("PRAGMA main.data_version").fetchone()[0]
            view = self._view(conn)
            sync_activity = read_sync_activity(self.db)
            if version >= 2:
                sources = allowed_sources(view)
                published = published_message_counts(
                    view, sources, comparison_cache=self._coverage_cache
                )
                status = view.status(sources=sources, published=published)
                # A matching source_map revision alone does not prove publication:
                # its receipt can be missing, unverified, or excluded from use.
                status["segments_needing_publication"] = status["segments"] - len(
                    current_segments(sources)
                )
            else:
                status = {
                    "notebook_configured": bool(view.get_setting("notebook_id")),
                    "last_verified_remote": {
                        "managed_sources": [],
                        "eligible_sources": 0,
                    },
                    "sources": conn.execute("SELECT count(*) FROM source_map").fetchone()[0],
                    "schema_upgrade_required": True,
                }
                published = {}
            active_segment = sync_activity.get("segment_id") if sync_activity else None
            chats = self._chats(conn, published, active_segment)
            status["conversations"] = len(chats)
            status["messages"] = sum(chat["message_count"] for chat in chats)
            if version == 1:
                status["ready_conversations"] = 0
                status["pending_conversations"] = sum(chat["message_count"] > 0 for chat in chats)
                status["sync_status"] = (
                    "pending" if status["pending_conversations"] else "no_sources"
                )
            instance = view.get_setting("archive_instance_id")
            notebook_id = view.get_setting("notebook_id")
            auto_sync_preference = view.get_setting("tui_auto_sync", False) is True
            identity = view.get_setting("notebook_identity")
            if not isinstance(identity, dict) or identity.get("id") != notebook_id:
                identity = {}
            if not auto_sync_preference or not notebook_id:
                auto_sync_due = None
            else:
                available, auto_sync_due = read_auto_due(self.db, file_identity)
                if not available:
                    auto_sync_due = view.auto_sync_due()
                else:
                    # The child opened its own committed read. Do not combine
                    # two revisions if capture committed during either read.
                    conn.rollback()
                    if (
                        conn.execute("PRAGMA main.data_version").fetchone()[0] != data_version
                        or observed_archive_file_identity(self.db) != file_identity
                    ):
                        auto_sync_due = None  # the next refresh rechecks
        return {
            "chats": chats,
            "status": status,
            "connection": self._connection(instance),
            "notebook_id": notebook_id,
            "notebook_identity": identity,
            "sync_activity": sync_activity,
            "auto_sync": bool(notebook_id) and auto_sync_preference,
            "auto_sync_preference": auto_sync_preference,
            "auto_sync_due": auto_sync_due,
        }

    def set_auto_sync(self, enabled: bool) -> None:
        with self._archive(writable=True) as (conn, _):
            conn.execute("SELECT id FROM conversations LIMIT 0")
            self._view(conn).set_setting("tui_auto_sync", enabled)

    def background_sync_timer_active(self) -> bool:
        """Check the optional default-archive systemd timer."""
        launcher = Path.home() / ".local/bin/mem"
        if self.repo is None or self.db != (self.repo / "data/conversations.sqlite").resolve():
            return False
        if launcher.resolve() != (self.repo / "scripts/mem").resolve():
            return False
        with suppress(OSError, subprocess.TimeoutExpired):
            result = subprocess.run(
                ["systemctl", "--user", "is-active", "--quiet", "ai-memory-sync.timer"],
                capture_output=True,
                timeout=1,
            )
            return result.returncode == 0
        return False

    @staticmethod
    def _chats(conn, published: dict[str, int], active_segment: str | None = None) -> list[dict]:
        from ai_memory.diagnostics import SAFE_FAILURES

        if active_segment is None:
            active_lookup = ""
            running_value = "0"
            parameters = ()
        else:
            # Resolve memberships once via the existing segment index. IN keeps
            # one output row per chat and avoids a repeated scan of a joined set.
            active_lookup = """
            , active_chats AS (
                SELECT m.conversation_id
                FROM segments s
                JOIN segment_messages sm ON sm.segment_id=s.id
                JOIN messages m ON m.id=sm.message_id
                WHERE s.id=? AND s.state!='retired'
            )
            """
            running_value = "c.id IN (SELECT conversation_id FROM active_chats)"
            parameters = (active_segment,)

        query = f"""
            WITH message_totals AS (
                SELECT conversation_id, count(*) AS total FROM messages GROUP BY conversation_id
            ), errors AS (
                SELECT m.conversation_id, MIN(COALESCE(j.error,'remote_missing')) AS reason
                FROM sync_jobs j JOIN segments s ON s.id=j.segment_id
                JOIN segment_messages sm ON sm.segment_id=s.id
                JOIN messages m ON m.id=sm.message_id
                WHERE s.state!='retired' AND (
                    j.stage='missing' OR
                    (j.revision=s.revision AND j.error IS NOT NULL
                     AND j.stage NOT IN ('done','superseded'))
                ) GROUP BY m.conversation_id
            )
            {active_lookup}
            SELECT c.id,c.platform,c.account,c.title,c.project,c.created_at,c.updated_at,
                c.revision,COALESCE(message_totals.total,0) AS total,errors.reason,
                {running_value} AS running
            FROM conversations c LEFT JOIN message_totals ON message_totals.conversation_id=c.id
            LEFT JOIN errors ON errors.conversation_id=c.id
        """
        chats = []
        for (
            cid,
            platform,
            account,
            title,
            project,
            created,
            updated,
            revision,
            total,
            reason,
            running,
        ) in conn.execute(query, parameters):
            covered = published.get(cid, 0)
            if running:
                nb = "running"
            elif total and total == covered:
                nb = "done"
            elif reason:
                nb = "failed"
            elif covered:
                nb = "partial"
            else:
                nb = "pending"
            provider = PROVIDER_LABELS.get(platform)
            chats.append(
                {
                    "id": cid,
                    "ai": provider if provider is not None else _single_line(platform),
                    "title": _single_line(title or "") or cid,
                    "project": _single_line(project or ""),
                    "account": _single_line(account),
                    "platform": platform,
                    "created_at": created,
                    "updated_at": updated,
                    "ts": _epoch(updated) or _epoch(created),
                    "revision": revision,
                    "local": True,
                    "nb": nb,
                    "parts": (covered, total),
                    "error": (reason if reason in SAFE_FAILURES else "operation_failed")
                    if nb == "failed"
                    else "",
                    "prog": covered / total if total else 0.0,
                    "message_count": total,
                }
            )
        chats.sort(key=lambda item: (-item["ts"], item["id"]))
        return chats

    def messages(self, cid: str) -> list[tuple[str, str]]:
        from ai_memory.rust_terminal_session import archive_identity, read_leased_transcript

        identity = archive_identity(self.db) if sys.platform == "linux" else None
        with self._archive() as (conn, version):
            if not conn.execute("SELECT 1 FROM conversations WHERE id=?", (cid,)).fetchone():
                raise BackendError("Чат олдсонгүй. Архиваа шинэчилнэ үү.", code="chat_missing")
            if version == 3 and identity is not None:
                # The Python read transaction holds the normal SQLite WAL owner
                # and supplies the pinned revision. Unsupported native slices
                # fall through to an entire transcript from this same transaction.
                with suppress(sqlite3.Error):
                    revision = conn.execute(
                        "SELECT revision FROM conversations WHERE id=?", (cid,)
                    ).fetchone()[0]
                    native = read_leased_transcript(self.db, identity, cid, revision)
                    if native is not None:
                        return native
            return self._messages(conn, cid)

    @staticmethod
    def _messages(conn, cid: str) -> list[tuple[str, str]]:
        return [
            ("Та" if row["role"] == "user" else "AI", display_text(row["text"]))
            for row in conn.execute(
                "SELECT role,text FROM messages WHERE conversation_id=? ORDER BY sequence", (cid,)
            )
        ]

    @staticmethod
    def _current_citation(mapping, revision: int) -> bool:
        return bool(
            mapping
            and mapping["content_hash"]
            and mapping["source_revision"] == mapping["revision"] == revision
        )

    def cited_messages(self, citation: Citation) -> tuple[list[tuple[str, str]], int]:
        from ai_memory.publication import allowed_sources

        with self._archive() as (conn, _):
            mapping = allowed_sources(self._view(conn)).get(citation.source_id)
            if self._current_citation(mapping, citation.revision):
                target = self._citation(
                    conn, citation.message_id, citation.chat_id, mapping["segment_id"]
                )
                if target:
                    return self._messages(conn, citation.chat_id), target[1]
        raise BackendError(
            "Эх мессеж өөрчлөгдсөн байна. Асуултаа дахин асууна уу.", code="stale_citation"
        )

    @staticmethod
    def _citation(conn, message_id: str, conversation: str, segment: str) -> tuple[str, int] | None:
        row = conn.execute(
            """SELECT c.title, (SELECT count(*) FROM messages preceding
               WHERE preceding.conversation_id=m.conversation_id AND preceding.sequence<=m.sequence)
               AS display_index FROM messages m JOIN conversations c ON c.id=m.conversation_id
               JOIN segment_messages sm ON sm.message_id=m.id
               WHERE m.id=? AND c.id=? AND sm.segment_id=?""",
            (message_id, conversation, segment),
        ).fetchone()
        if row:
            return (
                _single_line(row["title"] or "") or conversation,
                row["display_index"],
            )
        return None

    def connection(self, *, probe: bool = False) -> dict:
        with self._archive() as (conn, _):
            instance = self._view(conn).get_setting("archive_instance_id")
        return self._connection(instance, probe=probe)

    def _connection(self, instance, *, probe: bool = False) -> dict:
        from ai_memory.archive_files import workspace_for
        from ai_memory.connection import (
            _read_connection,
            _read_private,
            check_running_receiver,
        )

        workspace = workspace_for(self.db)
        # A custom browser user-data directory may be registered outside the
        # default paths below. No match is not proof of an unpaired extension.
        result = {
            "transport": "unknown",
            "state": "unknown",
            "port": None,
            "connection_file": None,
            "browsers": [],
            "native_registered": False,
        }
        if isinstance(instance, str) and re.fullmatch(r"[0-9a-f]{32}", instance):
            host = "org.ai_memory.archive_" + instance
            root = Path(os.environ.get("XDG_CONFIG_HOME") or Path.home() / ".config")
            for browser, folder in _BROWSER_FOLDERS.items():
                path = root / folder / "NativeMessagingHosts" / f"{host}.json"
                try:
                    content = _read_private(path)
                    manifest = json.loads(content) if content else {}
                    if not isinstance(manifest, dict) or manifest.get("name") != host:
                        continue
                    origins = manifest.get("allowed_origins")
                    if not isinstance(origins, list):
                        continue
                    for origin in origins:
                        found = re.fullmatch(r"chrome-extension://([a-p]{32})/", str(origin))
                        if not found:
                            continue
                        directory = workspace / "native" / found[1]
                        executable = directory / "host"
                        descriptor = directory / "extension-connection.json"
                        if (
                            manifest.get("type") == "stdio"
                            and manifest.get("path") == str(executable)
                            and executable.is_file()
                            and os.access(executable, os.X_OK)
                        ):
                            data = _read_private(descriptor)
                            if data and json.loads(data) == {
                                "schema": 2,
                                "application": "ai-memory",
                                "transport": "native",
                                "native_host": host,
                                "archive_instance_id": instance,
                            }:
                                result["browsers"].append(browser)
                                result["connection_file"] = str(descriptor)
                                break
                except (OSError, ValueError):
                    continue
            if result["browsers"]:
                return {
                    **result,
                    "transport": "native",
                    "state": "registered",
                    "native_registered": True,
                }

        paths = [workspace / "extension-connection.json"]
        # Older installs stored the connection next to the repository archive.
        if self.repo is not None and self.db == self.repo / "data" / "conversations.sqlite":
            paths.append(self.db.parent / "extension-connection.json")
        for path in paths:
            try:
                config = _read_connection(path)
            except (OSError, ValueError):
                return {
                    **result,
                    "transport": "http",
                    "state": "invalid",
                    "connection_file": str(path),
                }
            if config:
                port = config["port"]
                status = check_running_receiver(port, config["token"], self.db) if probe else None
                state = {
                    "ok": "online",
                    "unauthorized": "invalid",
                    "different_archive": "invalid",
                    "incompatible": "unverified",
                }.get(status, "configured")
                return {
                    **result,
                    "transport": "http",
                    "state": state,
                    "port": port,
                    "connection_file": str(path),
                }
        return result

    def _cloud_citations(self, sources: list[dict]) -> list[Citation]:
        from ai_memory.publication import allowed_sources

        if not sources:
            return []
        result = []
        with self._archive() as (conn, _):
            eligible = allowed_sources(self._view(conn))
            for source in sources:
                cid = source.get("conversation_id")
                segment, revision, sid = (
                    source["segment_id"],
                    source["revision"],
                    source["source_id"],
                )
                stale = source.get("stale") or not self._current_citation(
                    eligible.get(sid), revision
                )
                resolved = [
                    Citation(target[0], sid, revision, cid, mid, target[1])
                    for mid in source.get("message_ids", [])
                    if cid and not stale
                    if (target := self._citation(conn, mid, cid, segment)) is not None
                ]
                result.extend(
                    resolved
                    or [
                        Citation(
                            f"{_single_line(segment)} · r{revision}",
                            sid,
                            revision,
                            stale=bool(stale),
                            passage=display_text(source.get("cited_text") or ""),
                        )
                    ]
                )
        return list(dict.fromkeys(result))

    async def call(self, operation: str, question: str | dict = "", *, on_progress=None) -> dict:
        if operation not in _TIMEOUTS:
            raise BackendError("Үйлдлийг таньсангүй.", code="invalid_operation")
        payload = b""
        if operation == "ask":
            if not isinstance(question, str) or not question.strip() or len(question) > 4000:
                raise BackendError("Асуултаа 1–4000 тэмдэгтээр бичнэ үү.", code="invalid_question")
            payload = question.encode("utf-8")
        elif operation in {"login", "setup"}:
            fields = question if isinstance(question, dict) else {"profile": question}
            limits = {"profile": 256, "account": 256}
            if operation == "setup":
                limits.update(mode=6, value=512, native_guard=128)
            if any(
                key not in limits
                or not isinstance(value, str)
                or len(value) > limits[key]
                or value != _single_line(value)
                for key, value in fields.items()
            ):
                raise BackendError(
                    "NotebookLM тохиргооны утгуудаа шалгана уу.", code="invalid_setup"
                )
            payload = json.dumps(fields, ensure_ascii=False).encode("utf-8")
        if _PACKAGED:
            default_python = sys.executable
            # Do not search the user's current directory before the installed module.
            worker = ("-P", "-m", "ai_memory._mem_backend", "")
        else:
            default_python = self.repo / ".venv" / "bin" / "python"
            worker = (str(Path(__file__).resolve()), str(self.repo))
        python = Path(os.environ.get("AI_MEMORY_PYTHON") or default_python)
        if not python.expanduser().is_file():
            raise BackendError(
                "AI Memory-ийн Python орчин олдсонгүй. AI_MEMORY_PYTHON-г шалгана уу.",
                code="backend_unavailable",
            )
        try:
            proc = await asyncio.create_subprocess_exec(
                str(python.expanduser().absolute()),
                *worker,
                str(self.db),
                operation,
                cwd=self.repo,
                stdin=asyncio.subprocess.PIPE,
                stdout=asyncio.subprocess.PIPE,
                stderr=asyncio.subprocess.DEVNULL,
                start_new_session=True,
                limit=_WORKER_LINE_LIMIT,
            )
        except OSError:
            raise BackendError(
                "AI Memory-ийн Python үйлдлийг эхлүүлж чадсангүй.",
                code="backend_unavailable",
            ) from None
        loop = asyncio.get_running_loop()
        deadline = loop.time() + _TIMEOUTS[operation]
        try:
            async with asyncio.timeout_at(deadline):
                if operation in _SYNC_OPERATIONS:
                    output = await self._sync_output(proc, on_progress)
                else:
                    output, _ = await proc.communicate(payload)
        except (asyncio.CancelledError, TimeoutError, BackendError) as error:
            # Give sync a short chance to checkpoint the current step, independent of its
            # much longer deadline. Oversized worker output needs the same cleanup.
            grace = _SYNC_STOP_GRACE if operation in _SYNC_OPERATIONS else _STOP_GRACE
            await self._stop(proc, grace=grace)
            if isinstance(error, (asyncio.CancelledError, BackendError)):
                raise
            raise BackendError("AI Memory-ийн үйлдлийн хугацаа хэтэрлээ.", code="timeout") from None
        try:
            result = json.loads(output)
        except (ValueError, UnicodeError):
            raise BackendError(
                "AI Memory-ээс хариу авч чадсангүй.", code="backend_unavailable"
            ) from None
        if not isinstance(result, dict):
            raise BackendError("AI Memory буруу хариу буцаалаа.", code="backend_unavailable")
        if proc.returncode:
            # CLI exit 1 also carries structured failures/partial sync results.
            # A success-shaped snapshot cannot override a failed or interrupted worker.
            status = result.get("status")
            valid_failure = isinstance(result.get("error"), dict) or (
                operation in _SYNC_OPERATIONS
                and (
                    result.get("blocked")
                    or result.get("archive_pending")
                    or (
                        operation == "sync"
                        and isinstance(status, dict)
                        and status.get("sync_status") == "pending"
                    )
                )
            )
            if proc.returncode != 1 or not valid_failure:
                raise BackendError("AI Memory-ийн үйлдэл амжилтгүй боллоо.")
        if operation == "ask" and "answer" in result:
            result["answer"] = display_text(result["answer"])
            result["citations"] = await asyncio.to_thread(
                self._cloud_citations, result.get("sources", [])
            )
        return result

    @staticmethod
    async def _sync_output(proc, on_progress) -> bytes:
        proc.stdin.close()
        output = b""
        while True:
            try:
                line = await proc.stdout.readuntil(b"\n")
            except asyncio.IncompleteReadError as exc:
                line = exc.partial
                if not line:
                    break
            except asyncio.LimitOverrunError:
                raise BackendError(
                    "AI Memory-ийн үйлдлийн хариу хэт том байна.", code="worker_output_too_large"
                ) from None
            try:
                event = json.loads(line)
            except ValueError:
                output = line
                continue
            if isinstance(event, dict) and "progress" in event:
                if on_progress and isinstance(event["progress"], dict):
                    with suppress(Exception):
                        on_progress(event["progress"])
            else:
                output = line
        await proc.wait()
        return output

    @staticmethod
    async def _stop(proc, *, grace: float) -> None:
        if proc.returncode is not None and proc.stdout.at_eof():
            return
        proc.stdin.close()

        async def discard_and_wait() -> None:
            # communicate() would collect the entire remaining response in memory.
            while await proc.stdout.read(64 * 1024):
                pass
            await proc.wait()

        with suppress(ProcessLookupError):
            os.killpg(proc.pid, signal.SIGINT)
        try:
            await asyncio.wait_for(discard_and_wait(), timeout=grace)
        except TimeoutError:
            with suppress(ProcessLookupError):
                os.killpg(proc.pid, signal.SIGKILL)
            await discard_and_wait()
        except asyncio.CancelledError:
            with suppress(ProcessLookupError):
                os.killpg(proc.pid, signal.SIGKILL)
            await discard_and_wait()
            raise


def _worker(repo: str, db: str, operation: str) -> int:
    if repo:
        _use_repo(Path(repo))
    from ai_memory.cli import main
    from ai_memory.gateway import MemoryApplication

    if operation not in _TIMEOUTS:
        return 2
    args = ["--db", db, "docs-web-enable" if operation == "docs-connect" else operation]
    if operation in _SYNC_OPERATIONS:
        args[-1] = "sync"
        if operation == "auto-sync":
            args.append("--automatic")

        def emit(event):
            print(json.dumps({"progress": event}, ensure_ascii=False), flush=True)

        return main(args, progress=emit) or 0
    if operation in {"check", "login", "setup"}:
        from ai_memory.archive_lock import ArchiveBusyError
        from ai_memory.notebook import (
            NotebookLMError,
            check_notebook_connection,
            login_from_brave,
            setup_notebook_from_brave,
        )

        try:
            if operation == "check":
                result = check_notebook_connection(Path(db))
            else:
                fields = json.loads(sys.stdin.buffer.read(8192))
                action = login_from_brave if operation == "login" else setup_notebook_from_brave
                result = action(Path(db), **fields)
        except NotebookLMError as error:
            message = str(error)
            if error.code == "auth_required":
                message = (
                    "Brave дээр NotebookLM болон Docs ашигладаг Google аккаунтаар нэвтэрч, "
                    "Холболт цонхоор дахин оролдоорой."
                )
            result = {"error": {"code": error.code, "message": message}}
        except ArchiveBusyError:
            result = {
                "error": {
                    "code": "archive_busy",
                    "message": "Архив завгүй байна. Түр хүлээгээд дахин оролдоно уу.",
                }
            }
        except (OSError, RuntimeError, ValueError, TypeError):
            result = {
                "error": {
                    "code": f"{operation}_failed",
                    "message": "NotebookLM үйлдэл амжилтгүй. Архив болон холболтоо шалгаарай.",
                }
            }
        except KeyboardInterrupt:
            return 130
        print(json.dumps(result, ensure_ascii=False))
        return 0
    if operation != "ask":
        return main(args) or 0

    # Keep private questions out of process listings and command history.
    question = sys.stdin.buffer.read(16001).decode("utf-8")
    try:
        result = asyncio.run(MemoryApplication(Path(db)).chat(question))
    except KeyboardInterrupt:
        return 130
    print(json.dumps(result, ensure_ascii=False))
    return 0


if __name__ == "__main__":
    raise SystemExit(_worker(*sys.argv[1:]))
