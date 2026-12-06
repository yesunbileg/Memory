"""Transactional source archive. This module performs no AI retrieval."""

import hashlib
import json
import os
import sqlite3
import tempfile
import uuid
from contextlib import closing, contextmanager, nullcontext
from dataclasses import dataclass
from datetime import datetime
from pathlib import Path

from . import revisions
from .archive_files import workspace_for
from .archive_lock import archive_lock
from .diagnostics import SAFE_FAILURES, PublicInputError
from .sync_activity import observed_archive_file_identity

# Accepted only by the verified Dot browser ingest adapter. Use the exact
# namespace in every publication path; local read/backup totals keep these rows.
DOT_EXTERNAL_PREFIX = "dot:"
LOCAL_ONLY_DOT_SQL = "(c.platform='chatgpt' AND substr(c.external_id,1,4)='dot:')"
LOCAL_ONLY_DOT_SEGMENTS_SQL = f"""SELECT DISTINCT sm.segment_id FROM main.segment_messages sm
    JOIN main.messages m ON m.id=sm.message_id
    JOIN main.conversations c ON c.id=m.conversation_id WHERE {LOCAL_ONLY_DOT_SQL}"""


def digest(value) -> str:
    return hashlib.sha256(
        json.dumps(value, ensure_ascii=False, sort_keys=True).encode()
    ).hexdigest()


def _time_order(left: str | None, right: str | None) -> int | None:
    if not left or not right:
        return None
    try:
        a = datetime.fromisoformat(left.replace("Z", "+00:00"))
        b = datetime.fromisoformat(right.replace("Z", "+00:00"))
    except ValueError:
        return (left > right) - (left < right)
    if a.tzinfo is None and b.tzinfo is not None:
        a = a.replace(tzinfo=b.tzinfo)
    elif b.tzinfo is None and a.tzinfo is not None:
        b = b.replace(tzinfo=a.tzinfo)
    return (a > b) - (a < b)


SCHEMA = """
CREATE TABLE IF NOT EXISTS conversations (
 id TEXT PRIMARY KEY, external_id TEXT NOT NULL, platform TEXT NOT NULL,
 account TEXT NOT NULL, title TEXT, project TEXT, models TEXT NOT NULL,
 created_at TEXT, updated_at TEXT, source_url TEXT,
 revision INTEGER NOT NULL DEFAULT 1, UNIQUE(platform,account,external_id)
);
CREATE TABLE IF NOT EXISTS messages (
 id TEXT PRIMARY KEY, conversation_id TEXT NOT NULL REFERENCES conversations(id),
 native_id TEXT NOT NULL, sequence INTEGER NOT NULL CHECK(sequence>0),
 role TEXT NOT NULL CHECK(role IN ('user','assistant')),
 kind TEXT NOT NULL CHECK(kind IN ('text','progress','thinking_summary')),
 text TEXT NOT NULL, timestamp TEXT, model TEXT, content_hash TEXT NOT NULL,
 UNIQUE(conversation_id,native_id), UNIQUE(conversation_id,sequence)
);
CREATE TABLE IF NOT EXISTS segments (
 id TEXT PRIMARY KEY, state TEXT NOT NULL CHECK(state IN ('open','sealed','retired')),
 revision INTEGER NOT NULL DEFAULT 0, created_at TEXT NOT NULL,
 content_hash TEXT NOT NULL DEFAULT '', word_count INTEGER NOT NULL DEFAULT 0
);
CREATE UNIQUE INDEX IF NOT EXISTS one_open_segment ON segments(state) WHERE state='open';
CREATE TABLE IF NOT EXISTS segment_messages (
 segment_id TEXT NOT NULL REFERENCES segments(id), message_id TEXT NOT NULL REFERENCES messages(id),
 position INTEGER NOT NULL, PRIMARY KEY(segment_id,message_id), UNIQUE(segment_id,position)
);
CREATE INDEX IF NOT EXISTS segment_message_lookup ON segment_messages(message_id);
CREATE TABLE IF NOT EXISTS segment_metadata (
 segment_id TEXT NOT NULL REFERENCES segments(id), conversation_id TEXT NOT NULL REFERENCES conversations(id),
 metadata TEXT NOT NULL, PRIMARY KEY(segment_id,conversation_id)
);
CREATE TABLE IF NOT EXISTS segment_parents (
 segment_id TEXT NOT NULL REFERENCES segments(id), parent_id TEXT NOT NULL REFERENCES segments(id),
 PRIMARY KEY(segment_id,parent_id)
);
CREATE TABLE IF NOT EXISTS source_map (
 segment_id TEXT PRIMARY KEY REFERENCES segments(id), source_id TEXT NOT NULL UNIQUE,
 revision INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS sync_jobs (
 id INTEGER PRIMARY KEY, segment_id TEXT NOT NULL REFERENCES segments(id), revision INTEGER NOT NULL,
 title TEXT NOT NULL, stage TEXT NOT NULL DEFAULT 'pending', new_source_id TEXT,
 old_source_ids TEXT NOT NULL DEFAULT '[]', attempts INTEGER NOT NULL DEFAULT 0,
 next_attempt REAL NOT NULL DEFAULT 0, error TEXT, UNIQUE(segment_id,revision)
);
CREATE TABLE IF NOT EXISTS checkpoints (key TEXT PRIMARY KEY,value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY,value TEXT NOT NULL);
PRAGMA user_version=1;
"""


_BASE_TABLES = {
    "conversations",
    "messages",
    "segments",
    "segment_messages",
    "segment_metadata",
    "segment_parents",
    "source_map",
    "sync_jobs",
    "checkpoints",
    "settings",
}
_CAPTURE_PLATFORMS = {"chatgpt", "claude", "gemini"}
_CONVERSATION_METADATA = ("title", "project", "created_at", "updated_at", "source_url")


def _validate_archive(db):
    """Inspect an existing file before allowing chmod, WAL, or migration."""
    try:
        tables = {row[0] for row in db.execute("SELECT name FROM sqlite_master WHERE type='table'")}
        version = db.execute("PRAGMA user_version").fetchone()[0]
    except sqlite3.DatabaseError:
        raise PublicInputError(
            "The selected file is not a Memory archive; original file retained"
        ) from None
    if not _BASE_TABLES <= tables or version == 0:
        raise PublicInputError("The selected file is not a Memory archive; original file retained")
    if version > revisions.SCHEMA_VERSION:
        raise PublicInputError("Archive schema is newer than this application")


@dataclass(frozen=True)
class IngestOutcome:
    conversation_id: str
    created: bool
    updated: bool
    capture_conflict: bool


class Store:
    def __init__(self, path: Path | str, *, existing: bool = False):
        self.path = Path(path).expanduser().resolve()
        self.workspace = workspace_for(self.path)
        if not self.path.exists():
            if existing:
                raise FileNotFoundError("Archive does not exist")
            self._create_archive()
        uri = self.path.as_uri()
        if not self.path.is_file():
            raise PublicInputError(
                "The selected file is not a Memory archive; original file retained"
            )
        with closing(sqlite3.connect(uri + "?mode=ro", uri=True, timeout=30)) as probe:
            _validate_archive(probe)
        before_connect = observed_archive_file_identity(self.path)
        self.connection = sqlite3.connect(uri + "?mode=rw", uri=True, timeout=30)
        try:
            # Recheck on the connection we will use: the read-only probe
            # cannot establish ownership across an intervening schema change.
            _validate_archive(self.connection)
            self.path.chmod(0o600)
            self.connection.row_factory = sqlite3.Row
            self.connection.execute("PRAGMA foreign_keys=ON")
            self.connection.execute("PRAGMA journal_mode=WAL")
            revisions.initialize(self, SCHEMA)
            # This path observation can suppress mislabeled progress; it is
            # not a writer fence or an assertion about SQLite's internal FD.
            after_connect = observed_archive_file_identity(self.path)
            self.telemetry_file_identity = (
                before_connect if before_connect == after_connect else None
            )
        except BaseException:
            self.close()
            raise

    def _create_archive(self):
        """Publish a complete private schema without clobbering another creator."""
        self.path.parent.mkdir(parents=True, mode=0o700, exist_ok=True)
        fd, name = tempfile.mkstemp(prefix=".memory-init-", dir=self.path.parent)
        os.close(fd)
        stage = Path(name)
        try:
            with closing(sqlite3.connect(stage, timeout=30)) as db:
                self.connection = db
                db.row_factory = sqlite3.Row
                db.execute("PRAGMA foreign_keys=ON")
                db.execute("PRAGMA journal_mode=WAL")
                revisions.initialize(self, SCHEMA)
                # Close after commit and checkpoint, so the visible file needs
                # no sidecars from its temporary name to open correctly.
                if db.execute("PRAGMA wal_checkpoint(TRUNCATE)").fetchone()[0]:
                    raise RuntimeError("Could not finalize new archive schema")
            try:
                os.link(stage, self.path)
            except FileExistsError:
                # The winning creator has published its complete schema; the
                # caller will validate it read-only before any other change.
                pass
        finally:
            stage.unlink(missing_ok=True)

    def save_outbound(self, segment_id, revision, text):
        return revisions.save_outbound(self, segment_id, revision, text)

    def attest_source(self, source_id, segment_id, revision):
        return revisions.attest_source(self, source_id, segment_id, revision)

    def archive_instance_id(self) -> str:
        """Persist a logical archive identity, independent of its filesystem location."""
        instance = self.get_setting("archive_instance_id")
        if instance is not None:
            return instance
        with self.import_transaction():
            self.connection.execute(
                "INSERT OR IGNORE INTO settings(key,value) VALUES('archive_instance_id',?)",
                (json.dumps(uuid.uuid4().hex),),
            )
            return self.get_setting("archive_instance_id")

    def close(self):
        self.connection.close()

    def __enter__(self):
        return self

    def __exit__(self, *args):
        self.close()

    def _resolve_aliases(self, key: str, messages: list[dict]):
        """Resolve only source-proven aliases, scoped to one conversation."""
        db = self.connection
        known = {
            row[0]
            for row in db.execute("SELECT native_id FROM messages WHERE conversation_id=?", (key,))
        }
        resolved = set()
        assignments = {}
        claimed = {}
        for message in messages:
            aliases = {message["native_id"], *message.get("native_aliases", [])}
            matches = aliases & known
            saved_aliases = {}
            for alias in aliases:
                alias_key = "message-alias:" + digest([key, alias])
                row = db.execute(
                    "SELECT value FROM checkpoints WHERE key=?", (alias_key,)
                ).fetchone()
                if row:
                    saved_aliases[alias] = row[0]
                    matches.add(row[0])
            if message["native_id"] in known:
                # Pre-fix archives may already contain both mirror rows. Keep
                # the observed primary without deleting or relinking history.
                target = message["native_id"]
            elif len(matches) > 1:
                raise ValueError("Message aliases identify multiple archived messages")
            else:
                hint = message.get("first_record_id")
                target = next(iter(matches), hint if hint in aliases else message["native_id"])
            if target in resolved:
                raise ValueError("Message aliases identify duplicate snapshot messages")
            resolved.add(target)
            for alias in aliases:
                if (alias in known and alias != target) or saved_aliases.get(alias) not in (
                    None,
                    target,
                ):
                    continue
                if alias in claimed and claimed[alias] != target:
                    raise ValueError("Message aliases conflict within the snapshot")
                claimed[alias] = target
                if alias == target:
                    continue
                alias_key = "message-alias:" + digest([key, alias])
                if alias_key in assignments and assignments[alias_key] != target:
                    raise ValueError("Message aliases conflict within the snapshot")
                assignments[alias_key] = target
            message["native_id"] = target
        db.executemany(
            "INSERT OR REPLACE INTO checkpoints(key,value) VALUES(?,?)", assignments.items()
        )

    @contextmanager
    def import_transaction(self):
        """Write one atomic archive packet, including its receipt or checkpoint."""
        db = self.connection
        if db.in_transaction:
            # Importers can catch a packet failure and continue inside a caller's
            # transaction. Roll back only that packet, not the caller's writes.
            db.execute("SAVEPOINT archive_import_packet")
            try:
                yield
            except BaseException:
                # SQLite can already have rolled back the entire transaction
                # (for example, on a ROLLBACK conflict). Preserve that error.
                if db.in_transaction:
                    db.execute("ROLLBACK TO SAVEPOINT archive_import_packet")
                    db.execute("RELEASE SAVEPOINT archive_import_packet")
                raise
            else:
                db.execute("RELEASE SAVEPOINT archive_import_packet")
            return
        with db:
            db.execute("BEGIN IMMEDIATE")
            yield

    @contextmanager
    def read_snapshot(self):
        """Use one read snapshot, without owning a caller's transaction."""
        db = self.connection
        with nullcontext() if db.in_transaction else db:
            if not db.in_transaction:
                db.execute("BEGIN")
            yield

    def _capture_tied_edits(self, key, old, incoming, messages):
        """Identify only the fields whose equally ranked versions disagree."""
        update = incoming.get("updated_at")
        fields = {
            field
            for field in _CONVERSATION_METADATA
            if field != "updated_at"
            and _time_order(update, old["updated_at"]) == 0
            and incoming.get(field) is not None
            and old[field] is not None
            and incoming[field] != old[field]
        }
        tied_ids = set()
        proposed = {m["native_id"]: m for m in messages if m.get("updated_at") or update}
        if not proposed:
            return fields, tied_ids
        for row in self.connection.execute(
            """SELECT m.native_id,m.role,m.kind,m.text,m.timestamp,v.value AS version
               FROM messages m LEFT JOIN checkpoints v ON v.key='message-version:' || m.id
               WHERE m.conversation_id=?""",
            (key,),
        ):
            message = proposed.get(row["native_id"])
            if message is None:
                continue
            clock = message.get("updated_at") or update
            prior = row["version"] or old["updated_at"] or row["timestamp"]
            if _time_order(clock, prior) == 0 and (
                message["role"],
                message.get("kind", "text"),
                message["text"],
            ) != (row["role"], row["kind"], row["text"]):
                tied_ids.add(row["native_id"])
        return fields, tied_ids

    def _retain_capture_conflict(self, key, incoming, messages):
        # A private alternate, never a published message or an implicit winner.
        # Keep repeat receipts idempotent and store only validated source fields.
        snapshot = {field: incoming.get(field) for field in (*_CONVERSATION_METADATA, "models")}
        message_fields = (
            "native_id",
            "sequence",
            "role",
            "kind",
            "text",
            "timestamp",
            "updated_at",
            "model",
        )
        snapshot["messages"] = [
            {field: message[field] for field in message_fields if field in message}
            for message in messages
        ]
        identity = digest(snapshot)
        inserted = self.connection.execute(
            "INSERT OR IGNORE INTO checkpoints(key,value) VALUES(?,?)",
            (f"capture-conflict:{key}:{identity}", json.dumps(snapshot, ensure_ascii=False)),
        ).rowcount
        return bool(inserted)

    def _codex_order(self, key, incoming, rank, existing, old_update):
        # Keep only native IDs and rank, not duplicate transcripts. A newer
        # snapshot containing all the same IDs makes the older ordering redundant.
        from .collectors import _insert_missing_ids

        checkpoint = "codex-order:" + key
        data = self.connection.execute(
            "SELECT value FROM checkpoints WHERE key=?", (checkpoint,)
        ).fetchone()
        orders = json.loads(data[0]) if data else []
        if not orders and existing:
            orders.append([[old_update or "", 0, ""], list(existing)])
        if incoming:
            orders.append([list(rank), list(incoming)])
        orders.sort(key=lambda item: item[0], reverse=True)
        result, keep = [], []
        present = set()
        for version, ids in orders:
            if all(mid in present for mid in ids):
                continue
            result = _insert_missing_ids(result, ids)
            present.update(ids)
            keep.append([version, ids])
        self.connection.execute(
            "INSERT OR REPLACE INTO checkpoints VALUES(?,?)",
            (checkpoint, json.dumps(keep, separators=(",", ":"))),
        )
        return result

    def _reconcile_order(
        self, key: str, messages: list[dict], *, codex_rank=None, old_update=None
    ) -> bool:
        """Insert unseen chunks at consistent native-ID anchors without dropping history.

        Existing IDs retain their relative order. Contradictory snapshots and
        chunks without a following known anchor append instead of guessing.
        Sequence updates do not change message content or its version clock.
        The caller holds the same write transaction used for ingestion.
        """
        db = self.connection
        rows = db.execute(
            "SELECT * FROM messages WHERE conversation_id=? ORDER BY sequence", (key,)
        ).fetchall()
        known = {row["native_id"]: row["sequence"] for row in rows}
        incoming = sorted(messages, key=lambda message: message["sequence"])
        anchors = [known[m["native_id"]] for m in incoming if m["native_id"] in known]
        consistent = anchors == sorted(anchors)
        before, pending = {}, []
        for message in incoming:
            native_id = message["native_id"]
            if native_id not in known:
                pending.append(native_id)
            elif consistent:
                before[native_id] = pending
                pending = []
        ordered = []
        for row in rows:
            ordered.extend(before.get(row["native_id"], []))
            ordered.append(row["native_id"])
        ordered.extend(pending)
        if codex_rank is not None:
            ordered = self._codex_order(
                key, [m["native_id"] for m in incoming], codex_rank, known, old_update
            )
        sequences = {native_id: seq for seq, native_id in enumerate(ordered, 1)}
        moved = [row for row in rows if row["sequence"] != sequences[row["native_id"]]]
        # Move changed rows out of the final range before assigning new slots,
        # preserving the positive and unique sequence constraints throughout.
        offset = max(known.values(), default=0) + len(ordered)
        db.executemany(
            "UPDATE messages SET sequence=sequence+? WHERE id=?",
            [(offset, row["id"]) for row in moved],
        )
        for row in moved:
            sequence = sequences[row["native_id"]]
            content_hash = digest(
                [sequence, row["role"], row["kind"], row["text"], row["timestamp"], row["model"]]
            )
            db.execute(
                "UPDATE messages SET sequence=?,content_hash=? WHERE id=?",
                (sequence, content_hash, row["id"]),
            )
            db.execute(
                """UPDATE segments SET content_hash='' WHERE id IN (
                SELECT segment_id FROM segment_messages WHERE message_id=?)""",
                (row["id"],),
            )
        for message in messages:
            message["sequence"] = sequences[message["native_id"]]
        return bool(moved)

    def ingest(
        self,
        conversation: dict,
        *,
        reconcile_order: bool = False,
        codex_snapshot: bool = False,
    ) -> str:
        return self.ingest_outcome(
            conversation, reconcile_order=reconcile_order, codex_snapshot=codex_snapshot
        ).conversation_id

    def ingest_outcome(
        self,
        conversation: dict,
        *,
        reconcile_order: bool = False,
        codex_snapshot: bool = False,
    ) -> IngestOutcome:
        c = dict(conversation)
        platform = str(c.get("platform", "")).lower()
        external = c.get("external_id")
        account = c.get("account", "local")
        if (
            not platform
            or not isinstance(external, str)
            or not external
            or not isinstance(account, str)
        ):
            raise ValueError("platform, account, and native conversation ID are required")
        if not isinstance(c.get("models", []), list) or any(
            not isinstance(m, str) for m in c.get("models", [])
        ):
            raise ValueError("models must be a list of source-provided strings")
        for field in ("title", "project", "created_at", "updated_at", "source_url"):
            if c.get(field) is not None and not isinstance(c[field], str):
                raise ValueError(f"{field} must be source text or null")
        messages = c.get("messages", [])
        if not isinstance(messages, list):
            raise ValueError("messages must be a list")
        seen_ids, seen_sequences = set(), set()
        for m in messages:
            if not isinstance(m, dict):
                raise ValueError("messages must contain objects")
            if m.get("role") not in {"user", "assistant"} or m.get("kind", "text") not in {
                "text",
                "progress",
                "thinking_summary",
            }:
                raise ValueError("Only user-visible conversation text is accepted")
            if (
                not isinstance(m.get("text"), str)
                or not isinstance(m.get("native_id"), str)
                or not m["native_id"]
            ):
                raise ValueError("A stable native_id and exact text are required")
            seq = m.get("sequence")
            if (
                type(seq) is not int
                or seq < 1
                or seq in seen_sequences
                or m["native_id"] in seen_ids
            ):
                raise ValueError("Message identities and positive sequence numbers must be unique")
            for field in ("timestamp", "updated_at", "model"):
                if m.get(field) is not None and not isinstance(m[field], str):
                    raise ValueError(f"message {field} must be source text or null")
            aliases = m.get("native_aliases", [])
            if not isinstance(aliases, list) or any(
                not isinstance(alias, str) or not alias for alias in aliases
            ):
                raise ValueError("Message aliases must be nonempty source-proven IDs")
            seen_ids.add(m["native_id"])
            seen_sequences.add(seq)
        messages = [dict(message) for message in messages]
        prefix = {
            "codex": "CX",
            "opencode": "OC",
            "chatgpt": "CG",
            "claude": "CL",
            "gemini": "GM",
        }.get(platform, "CV")
        key = prefix + "-" + digest([platform, account, external])[:16].upper()
        db = self.connection
        with self.import_transaction():
            old = db.execute("SELECT * FROM conversations WHERE id=?", (key,)).fetchone()
            tied_fields, tied_ids = set(), set()
            alternate_added = False
            if old is not None and platform in _CAPTURE_PLATFORMS:
                tied_fields, tied_ids = self._capture_tied_edits(key, old, c, messages)
                if tied_fields or tied_ids:
                    alternate_added = self._retain_capture_conflict(key, c, messages)
            if platform == "codex":
                self._resolve_aliases(key, messages)
            codex_rank = None
            if platform == "codex" and codex_snapshot and messages:
                from .collectors import _snapshot_rank

                codex_rank = _snapshot_rank(c)
            reordered = (
                self._reconcile_order(
                    key,
                    messages,
                    codex_rank=codex_rank,
                    old_update=old["updated_at"] if old else None,
                )
                if reconcile_order or tied_fields or tied_ids
                else False
            )
            incoming_update = c.get("updated_at")
            old_update = old["updated_at"] if old else None
            metadata_stale = bool(
                old
                and old_update
                and (not incoming_update or _time_order(incoming_update, old_update) == -1)
            )
            if codex_rank:
                rank_key = "codex-meta-rank:" + key
                saved = db.execute(
                    "SELECT value FROM checkpoints WHERE key=?", (rank_key,)
                ).fetchone()
                if saved and tuple(json.loads(saved[0])) > codex_rank:
                    metadata_stale = True
                elif not metadata_stale:
                    db.execute(
                        "INSERT OR REPLACE INTO checkpoints VALUES(?,?)",
                        (rank_key, json.dumps(codex_rank)),
                    )
            models = list(
                dict.fromkeys((json.loads(old["models"]) if old else []) + c.get("models", []))
            )
            fields = [
                old[f]
                if old
                and (f in tied_fields or metadata_stale or (f == "updated_at" and not c.get(f)))
                else c.get(f)
                if c.get(f) is not None
                else (old[f] if old else None)
                for f in _CONVERSATION_METADATA
            ]
            metadata = [*fields, json.dumps(models, ensure_ascii=False)]
            changed = (
                reordered
                or old is None
                or metadata
                != [old[f] for f in ("title", "project", "created_at", "updated_at", "source_url")]
                + [old["models"]]
            )
            db.execute(
                """INSERT INTO conversations(id,external_id,platform,account,title,project,
                created_at,updated_at,source_url,models) VALUES(?,?,?,?,?,?,?,?,?,?)
                ON CONFLICT(id) DO UPDATE SET title=excluded.title,project=excluded.project,
                created_at=excluded.created_at,updated_at=excluded.updated_at,source_url=excluded.source_url,
                models=excluded.models""",
                (
                    key,
                    external,
                    platform,
                    account,
                    *fields,
                    metadata[-1],
                ),
            )
            for m in messages:
                # Its ID still anchors insertion, but the tied body stays local as an alternate.
                if m["native_id"] in tied_ids:
                    continue
                mid = digest([key, m["native_id"]])
                values = [
                    m["sequence"],
                    m["role"],
                    m.get("kind", "text"),
                    m["text"],
                    m.get("timestamp"),
                    m.get("model"),
                ]
                previous = db.execute(
                    "SELECT content_hash,timestamp,model FROM messages WHERE id=?", (mid,)
                ).fetchone()
                if previous and values[-1] is None:
                    values[-1] = previous["model"]
                content_hash = digest(values)
                version_key = f"message-version:{mid}"
                saved_version = db.execute(
                    "SELECT value FROM checkpoints WHERE key=?", (version_key,)
                ).fetchone()
                incoming_version = m.get("updated_at") or c.get("updated_at") or m.get("timestamp")
                existing_version = (
                    saved_version[0]
                    if saved_version
                    else (
                        old["updated_at"]
                        if old and old["updated_at"]
                        else previous["timestamp"]
                        if previous
                        else None
                    )
                )
                if (
                    previous is not None
                    and existing_version
                    and (
                        not incoming_version
                        or _time_order(incoming_version, existing_version) == -1
                    )
                ):
                    continue
                if codex_rank:
                    rank_key = "codex-message-rank:" + mid
                    saved = db.execute(
                        "SELECT value FROM checkpoints WHERE key=?", (rank_key,)
                    ).fetchone()
                    if saved and tuple(json.loads(saved[0])) > codex_rank:
                        continue
                    db.execute(
                        "INSERT OR REPLACE INTO checkpoints VALUES(?,?)",
                        (rank_key, json.dumps(codex_rank)),
                    )
                if previous is None or previous[0] != content_hash:
                    changed = True
                    db.execute(
                        """INSERT INTO messages(id,conversation_id,native_id,sequence,role,kind,
                        text,timestamp,model,content_hash) VALUES(?,?,?,?,?,?,?,?,?,?)
                        ON CONFLICT(id) DO UPDATE SET sequence=excluded.sequence,role=excluded.role,
                        kind=excluded.kind,text=excluded.text,timestamp=excluded.timestamp,
                        model=excluded.model,content_hash=excluded.content_hash""",
                        (mid, key, m["native_id"], *values, content_hash),
                    )
                    if previous is not None:
                        db.execute(
                            """UPDATE segments SET content_hash='' WHERE id IN (
                            SELECT segment_id FROM segment_messages WHERE message_id=?)""",
                            (mid,),
                        )
                if incoming_version and (
                    previous is None
                    or not existing_version
                    or _time_order(incoming_version, existing_version) != -1
                ):
                    db.execute(
                        "INSERT OR REPLACE INTO checkpoints(key,value) VALUES(?,?)",
                        (version_key, incoming_version),
                    )
            if (changed or alternate_added) and old:
                db.execute("UPDATE conversations SET revision=revision+1 WHERE id=?", (key,))
            if changed and old:
                db.execute(
                    """UPDATE segments SET content_hash='' WHERE state='open' AND id IN (
                    SELECT sm.segment_id FROM segment_messages sm JOIN messages m ON m.id=sm.message_id
                    WHERE m.conversation_id=?)""",
                    (key,),
                )
        return IngestOutcome(
            conversation_id=key,
            created=old is None,
            updated=old is not None and (changed or alternate_added),
            capture_conflict=bool(tied_fields or tied_ids),
        )

    def conversation_metadata(self, conversation_id: str) -> dict:
        """Return the archive fields without loading any message bodies."""
        row = self.connection.execute(
            "SELECT * FROM conversations WHERE id=?", (conversation_id,)
        ).fetchone()
        if row is None:
            raise ValueError("Conversation does not exist")
        result = dict(row)
        result["models"] = json.loads(result["models"])
        return result

    def get_conversation(self, conversation_id: str) -> dict:
        db = self.connection
        # SELECT does not implicitly start a transaction in SQLite's default
        # Python mode. Pin all parts to the same WAL snapshot for local review.
        with self.read_snapshot():
            result = self.conversation_metadata(conversation_id)
            result["messages"] = [
                dict(r)
                for r in db.execute(
                    "SELECT * FROM messages WHERE conversation_id=? ORDER BY sequence",
                    (conversation_id,),
                )
            ]
            prefix = f"capture-conflict:{conversation_id}:"
            alternate = [
                json.loads(row[0])
                for row in db.execute(
                    "SELECT value FROM checkpoints WHERE key>=? AND key<? ORDER BY key",
                    (prefix, prefix + "~"),
                )
            ]
            if alternate:
                result["snapshot_conflicts"] = alternate
        return result

    def get_setting(self, key: str, default=None):
        row = self.connection.execute("SELECT value FROM settings WHERE key=?", (key,)).fetchone()
        return json.loads(row[0]) if row else default

    def set_setting(self, key: str, value):
        with archive_lock(self.path) if key == "notebook_id" else nullcontext():
            if key == "notebook_id" and self.get_setting(key) not in (None, value):
                mapped = self.connection.execute("SELECT COUNT(*) FROM source_map").fetchone()[0]
                unresolved = self.connection.execute(
                    "SELECT COUNT(*) FROM sync_jobs WHERE stage NOT IN ('done','superseded')"
                ).fetchone()[0]
                if mapped or unresolved:
                    raise ValueError(
                        "Use a separate archive for a different notebook; sources or unresolved uploads already exist"
                    )
            with self.connection:
                self.connection.execute(
                    """INSERT INTO settings(key,value) VALUES(?,?)
                    ON CONFLICT(key) DO UPDATE SET value=excluded.value
                    WHERE settings.value IS NOT excluded.value""",
                    (key, json.dumps(value)),
                )

    def _has_mapped_masking_replacement(self) -> bool:
        """Find current mappings that the queue must replace under today's policy."""
        from .privacy import MASKING_POLICY

        db = self.connection
        return (
            db.execute("PRAGMA user_version").fetchone()[0] >= 2
            and db.execute(
                """
                SELECT 1 FROM segments s JOIN source_map sm
                    ON sm.segment_id=s.id AND sm.revision=s.revision
                WHERE s.state!='retired'
                    AND NOT EXISTS (SELECT 1 FROM sync_jobs j
                        WHERE j.segment_id=s.id AND j.stage='missing')
                    AND NOT EXISTS (SELECT 1 FROM source_receipts r
                        WHERE r.source_id=sm.source_id AND r.masking_policy=?)
                LIMIT 1
                """,
                (MASKING_POLICY,),
            ).fetchone()
            is not None
        )

    def auto_sync_due(self) -> float | None:
        """Return immediate work or the earliest runnable retry for an opted-in archive."""
        from .rust_live_sync_clock import live_auto_due

        available, due = live_auto_due(self)
        return due if available else self._auto_sync_due_python()

    def _auto_sync_due_python(self) -> float | None:
        from . import cold_archive
        from .sync_schedule import queue_clock
        from .web_docs_publication import DOCS_SETTING

        with self.read_snapshot():
            if self.get_setting("tui_auto_sync", False) is not True or not self.get_setting(
                "notebook_id"
            ):
                return None
            hybrid = self.get_setting(cold_archive.ENABLED) and self.get_setting(DOCS_SETTING)
            plan = self.get_setting(cold_archive.PLAN) if hybrid else None
            immediate, due, _ = queue_clock(self, plan=plan)
            if immediate:
                return 0
            if not hybrid:
                return due
            if not plan:
                archive_due = self.get_setting(cold_archive.NEXT_CHECK, 0)
                return archive_due if due is None else min(due, archive_due)
            if "cleanup" not in plan and cold_archive.ready_replacements(self, plan):
                return 0
            return due

    def status(self, *, sources=None, published=None) -> dict:
        with self.read_snapshot():
            return self._status(sources=sources, published=published)

    def _status(self, *, sources, published) -> dict:
        from .publication import allowed_sources, publication_status, published_message_counts
        from .web_docs_publication import DOCS_SETTING, docs_status

        db = self.connection

        def count(query):
            return db.execute(query).fetchone()[0]

        sources = allowed_sources(self) if sources is None else sources
        if published is None:
            published = published_message_counts(self, sources)
        ready = waiting = 0
        for chat_id, total in db.execute(
            f"""SELECT c.id,(SELECT count(*) FROM messages m WHERE m.conversation_id=c.id)
            FROM conversations c
            WHERE NOT {LOCAL_ONLY_DOT_SQL}
              AND EXISTS(SELECT 1 FROM messages m WHERE m.conversation_id=c.id)""",
        ):
            if published.get(chat_id, 0) == total:
                ready += 1
            else:
                waiting += 1
        pending = count("""SELECT COUNT(*) FROM segments s LEFT JOIN source_map sm ON s.id=sm.segment_id
            WHERE s.state!='retired' AND (sm.source_id IS NULL OR sm.revision!=s.revision OR s.content_hash='')""")
        # CASE skips the membership query for all-local history without changing
        # the common query plan for archives containing publishable messages.
        unassigned = count(f"""SELECT CASE
            WHEN EXISTS(SELECT 1 FROM conversations c WHERE NOT {LOCAL_ONLY_DOT_SQL})
            THEN (SELECT COUNT(*) FROM messages m
                  JOIN conversations c ON c.id=m.conversation_id
                  WHERE NOT {LOCAL_ONLY_DOT_SQL}
                  AND NOT EXISTS(SELECT 1 FROM segment_messages sm JOIN segments s ON s.id=sm.segment_id
                    WHERE sm.message_id=m.id AND s.state!='retired'))
            ELSE 0 END""")
        cleanup = count("SELECT COUNT(*) FROM sync_jobs WHERE stage NOT IN ('done','superseded')")
        sync_errors = [
            {
                "segment_id": row["segment_id"],
                "reason": row["error"] if row["error"] in SAFE_FAILURES else "operation_failed",
                "attempts": row["attempts"],
                "next_attempt": row["next_attempt"],
                "stage": row["stage"],
            }
            for row in db.execute("""SELECT segment_id,error,attempts,next_attempt,stage
                FROM sync_jobs WHERE error IS NOT NULL AND stage NOT IN ('done','superseded')
                ORDER BY next_attempt,segment_id""")
        ]
        import_failures = self.get_setting("import_failures", [])
        sync_preflight_errors = [
            {
                "reason": error["reason"]
                if error.get("reason") in SAFE_FAILURES
                else "operation_failed"
            }
            for error in self.get_setting("sync_preflight_errors", [])
            if isinstance(error, dict)
        ]
        docs = {}
        if self.get_setting(DOCS_SETTING):
            docs["google_docs"] = docs_status(self)
        return {
            "conversations": count("SELECT COUNT(*) FROM conversations"),
            "messages": count("SELECT COUNT(*) FROM messages"),
            "capture_conflicts": count(
                "SELECT COUNT(*) FROM checkpoints WHERE key GLOB 'capture-conflict:*'"
            ),
            "segments": count("SELECT COUNT(*) FROM segments WHERE state!='retired'"),
            "sources": count("SELECT COUNT(*) FROM source_map"),
            "last_verified_remote": publication_status(self, sources=sources),
            "ready_conversations": ready,
            "pending_conversations": waiting,
            "pending_segments": pending,
            "unassigned_messages": unassigned,
            "pending_jobs": cleanup,
            "sync_errors": sync_errors,
            "sync_preflight_errors": sync_preflight_errors,
            "import_failures": import_failures,
            "sync_status": (
                "pending"
                if pending or waiting or cleanup
                else "up_to_date"
                if sources
                else "no_sources"
            ),
            "notebook_configured": bool(self.get_setting("notebook_id")),
            **docs,
        }
