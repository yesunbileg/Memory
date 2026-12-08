"""Publish raw archive snapshots through Google Docs web sync."""

import json
from functools import partial
from itertools import batched
from uuid import uuid4

from . import source_names
from .diagnostics import PublicInputError, failure_code
from .notebook import validate_source_inventory
from .outbound_policy import OUTBOUND_POLICY
from .privacy import MASKING_POLICY, snapshot_sha256
from .rust_docs_claim_endpoint import claim_docs_endpoint
from .rust_docs_finish_create import finish_docs_create
from .rust_docs_finish_link import finish_docs_link
from .rust_docs_index_checkpoint import capture_index_checkpoint, finish_index_checkpoint
from .rust_docs_mirror_plan import classify_committed_journal, classify_source
from .rust_docs_repair_model import capture_repair_generation, reserve_repair_model
from .rust_docs_written_checkpoint import capture_written_checkpoint, finish_written_checkpoint
from .sync_timing import provider_timing
from .web_docs_background import BACKGROUND_SESSION
from .web_docs_journal import INDEX_RECEIPT_PREFIX, DocumentJournal, split_document
from .web_docs_transport import MAX_INSPECT_BATCH, DocsReconciliationRequired, DocsWebError

DOCS_SETTING = "docs_web_session"
_LINK_OWNERSHIP = "docs-link-ownership:"


def enable_web_docs(store, session, *, expected_binding=None):
    """Stage the cutover while the existing NotebookLM sources remain available."""
    if session != BACKGROUND_SESSION and (type(session) is not int or session < 1):
        raise ValueError("Invalid legacy Docs setting")
    session = BACKGROUND_SESSION
    db = store.connection
    if not store.get_setting("notebook_id"):
        raise PublicInputError("Bind the existing NotebookLM notebook before enabling Google Docs")
    if expected_binding is not None:
        from .rust_docs_enable import check_binding, commit_docs_enable

        native = commit_docs_enable(store, expected_binding)
        if native == "committed":
            return
        if native == "uncertain":
            raise PublicInputError(
                "Reconcile the uncertain Markdown upload in the existing sync route "
                "before enabling Google Docs. The original attempt is retained."
            )
        if native == "in-progress":
            raise PublicInputError("Finish in-progress Markdown jobs before switching publication")
    with db:
        db.execute("BEGIN IMMEDIATE")
        if expected_binding is not None:
            check_binding(db, expected_binding)
        configured = store.get_setting(DOCS_SETTING)
        if configured == session:
            return
        if db.execute("""SELECT 1 FROM sync_jobs
            WHERE stage IN ('uploading','uncertain')
               OR (stage='superseded' AND failure_phase='google_docs_cutover'
                   AND new_source_id IS NULL)
               OR (stage IN ('pending','blocked') AND
                   (prior_source_ids IS NOT NULL OR new_source_id IS NOT NULL))
            LIMIT 1""").fetchone():
            raise PublicInputError(
                "Reconcile the uncertain Markdown upload in the existing sync route "
                "before enabling Google Docs. The original attempt is retained."
            )
        if db.execute("""SELECT 1 FROM sync_jobs
            WHERE stage IN ('registered','processing','ready','cleanup')
            LIMIT 1""").fetchone():
            raise PublicInputError("Finish in-progress Markdown jobs before switching publication")
        if configured:
            db.execute(
                "UPDATE settings SET value=? WHERE key=?", (json.dumps(session), DOCS_SETTING)
            )
            return
        db.execute("""CREATE TABLE IF NOT EXISTS google_docs_parts (
            segment_id TEXT NOT NULL REFERENCES segments(id), part INTEGER NOT NULL,
            document_id TEXT UNIQUE, source_id TEXT UNIQUE,
            creating INTEGER NOT NULL DEFAULT 0, linking INTEGER NOT NULL DEFAULT 0,
            written_hash TEXT, indexed_hash TEXT,
            PRIMARY KEY(segment_id, part))""")
        db.execute("""CREATE TABLE IF NOT EXISTS google_docs_publications (
            segment_id TEXT PRIMARY KEY REFERENCES segments(id),
            ready_revision INTEGER, updating INTEGER NOT NULL DEFAULT 0,
            part_count INTEGER NOT NULL DEFAULT 0)""")
        db.execute("""UPDATE segments SET revision=revision+1 WHERE state!='retired'
            AND EXISTS (SELECT 1 FROM source_map sm WHERE sm.segment_id=segments.id)
            AND NOT EXISTS (SELECT 1 FROM sync_jobs j WHERE j.segment_id=segments.id
                AND j.stage='missing')""")
        db.execute("INSERT INTO settings VALUES(?,?)", (DOCS_SETTING, json.dumps(session)))


def docs_status(store):
    db = store.connection
    counts = db.execute("""SELECT count(p.document_id),count(p.written_hash),
        count(CASE WHEN p.written_hash=p.indexed_hash THEN 1 END)
        FROM google_docs_parts p JOIN segments s ON s.id=p.segment_id
        WHERE s.state!='retired'""").fetchone()
    updating = db.execute(
        "SELECT count(*) FROM google_docs_publications WHERE updating=1"
    ).fetchone()[0]
    held = db.execute(
        "SELECT count(*) FROM sync_jobs WHERE failure_phase='google_docs_cutover'"
    ).fetchone()[0]
    return dict(
        zip(
            (
                "documents",
                "written_parts",
                "indexed_parts",
                "updating_segments",
                "unconfirmed_legacy_uploads",
            ),
            (*counts, updating, held),
            strict=True,
        )
    )


def docs_recovery(store, segment_id=None):
    """Explain interrupted operations without mutating local or provider state."""
    pending = []
    if not store.get_setting(DOCS_SETTING):
        return {"docs_recovery": pending}
    rows = store.connection.execute(
        """WITH recovery AS (
               SELECT p.segment_id,p.part,p.document_id,p.creating,p.linking,
                   CASE
                     WHEN j.key IS NULL THEN NULL
                     WHEN NOT json_valid(j.value) THEN 'journal_unreadable'
                     WHEN json_type(j.value)!='object' OR json_type(j.value,'$.text') IS NOT 'text'
                         THEN 'journal_unreadable'
                     WHEN json_type(j.value,'$.pending') IS NOT NULL THEN
                         CASE WHEN json_type(j.value,'$.pending')='object'
                                   AND json_type(j.value,'$.pending.id')='text'
                                   AND json_type(j.value,'$.pending.text')='text'
                                   AND json_type(j.value,'$.repair') IS NULL
                              THEN 'write_unconfirmed' ELSE 'journal_unreadable' END
                     WHEN json_type(j.value,'$.repair') IS NOT NULL THEN
                         CASE WHEN json_type(j.value,'$.repair')='true'
                              THEN 'repair_unconfirmed' ELSE 'journal_unreadable' END
                   END AS journal_state,
                   (SELECT j.failure_phase FROM sync_jobs j WHERE j.segment_id=p.segment_id
                    AND j.error='docs_web_reconciliation_required'
                    AND j.stage NOT IN ('done','superseded','missing')
                    ORDER BY j.id DESC LIMIT 1) AS last_reconciliation_observation
               FROM google_docs_parts p JOIN segments s ON s.id=p.segment_id
               LEFT JOIN checkpoints j ON j.key='docs-web:' || p.document_id
               WHERE s.state!='retired' AND (? IS NULL OR p.segment_id=?)
           )
           SELECT * FROM recovery WHERE creating=1 OR linking=1 OR journal_state IS NOT NULL
           ORDER BY segment_id,part""",
        (segment_id, segment_id),
    ).fetchall()
    for row in rows:
        document_id = row["document_id"]
        segment, part = row["segment_id"], row["part"]
        operation = {"segment_id": segment, "part": part + 1}
        if row["creating"] and not document_id:
            name = store.connection.execute(
                "SELECT value FROM checkpoints WHERE key=?",
                (f"docs-create-name:{segment}:{part}",),
            ).fetchone()
            archive_id = store.get_setting("archive_instance_id")
            title = (
                json.loads(name[0])
                if name
                else f"AI Memory {archive_id[:12]} {segment} part {part + 1}"
                if archive_id
                else None
            )
            operation.update(
                state="create_uncertain",
                drive_creation_title=title,
                next_step="Check the exact title in the bound Drive account. Sync adopts one matching Doc; "
                "if Drive confirms no such Doc exists, you can create one blank Doc with that exact title "
                "and then run sync. Do not create another copy if the outcome is still unclear.",
            )
        elif row["journal_state"] is not None:
            state = row["journal_state"]
            if state == "journal_unreadable":
                next_step = (
                    "Retain the local archive and existing Doc for review. "
                    "Do not recreate the document or clear its journal."
                )
            else:
                next_step = (
                    "Run manual sync to check the existing Doc against the retained write. "
                    "The pending packet is never resent. If the saved target cannot be proved, "
                    "keep the Doc and journal; do not recreate, relink, or clear them."
                )
            operation.update(state=state, next_step=next_step)
            observation = row["last_reconciliation_observation"]
            if observation in DocsReconciliationRequired.observations:
                operation["reconciliation_observation"] = observation
        elif row["creating"]:
            operation.update(
                state="title_unconfirmed",
                document_id=document_id,
                next_step="Run sync to verify the existing document title, without creating another Doc.",
            )
        elif row["linking"]:
            operation.update(
                state="link_uncertain",
                document_id=document_id,
                next_step="Check the exact Drive document in the bound NotebookLM notebook. If it is already linked, "
                "run sync to verify that link. Only if you confirm that no link exists, attach this same Doc "
                "once in NotebookLM and run sync; an adopted link is not eligible for automatic deletion.",
            )
        pending.append(operation)
    return {"docs_recovery": pending}


def docs_source_ownership(store, source_id):
    """Return explicit Docs provenance, or protect a legacy Docs association."""
    db = store.connection
    marker = db.execute(
        "SELECT value FROM checkpoints WHERE key=?", (_LINK_OWNERSHIP + source_id,)
    ).fetchone()
    if marker:
        return marker[0]
    if (
        store.get_setting(DOCS_SETTING)
        and db.execute("SELECT 1 FROM google_docs_parts WHERE source_id=?", (source_id,)).fetchone()
    ):
        return "discovered"
    return None


def retain_docs_link_protection(store, source_id):
    """A legacy or adopted association must stay protected after local detach."""
    if docs_source_ownership(store, source_id) == "discovered":
        store.connection.execute(
            "INSERT OR IGNORE INTO checkpoints(key,value) VALUES(?, 'discovered')",
            (_LINK_OWNERSHIP + source_id,),
        )


class DocsPublisher:
    def __init__(
        self,
        store,
        notebook,
        client,
        progress,
        *,
        on_write=None,
        before_mutation=None,
        pending_claim=None,
    ):
        self.store = store
        self.db = store.connection
        self.notebook = notebook
        self.client = client
        self.progress = progress
        self.on_write = on_write
        self.before_mutation = before_mutation
        self.pending_claim = pending_claim
        self.write_payload_bytes = 0

    async def _list_notebook_sources(self):
        return validate_source_inventory(await self.notebook.list_sources())

    def _check_mutation(self):
        if self.before_mutation:
            self.before_mutation()

    def _part(self, segment_id, number):
        return self.db.execute(
            "SELECT * FROM google_docs_parts WHERE segment_id=? AND part=?",
            (segment_id, number),
        ).fetchone()

    def _receipt_state(self, document_id):
        row = self.db.execute(
            "SELECT value FROM checkpoints WHERE key=?", (f"docs-receipt:{document_id}",)
        ).fetchone()
        return json.loads(row[0]) if row else {}

    def _write_receipt_state(self, document_id, state):
        self.db.execute(
            "INSERT OR REPLACE INTO checkpoints VALUES(?,?)",
            (f"docs-receipt:{document_id}", json.dumps(state)),
        )

    def _receipt(self, document_id, part_hash):
        nonce = self._receipt_state(document_id).get("nonce")
        return (snapshot_sha256(f"{nonce}:{part_hash}") if nonce else part_hash)[:24]

    def _mark_repair(self, row):
        document_id = row["document_id"]
        if not self._receipt_state(document_id).get("pending"):
            self._write_receipt_state(document_id, {"nonce": uuid4().hex, "pending": True})
        self.db.execute(
            "UPDATE google_docs_parts SET indexed_hash=NULL WHERE document_id=?", (document_id,)
        )
        self.db.execute(
            "UPDATE google_docs_publications SET updating=1 WHERE segment_id=?",
            (row["segment_id"],),
        )

    def _repair_model(self, row, part, part_hash, generation):
        if not reserve_repair_model(
            self.store, self.pending_claim, row, self.before_mutation, generation
        ):
            with self.db:
                self._mark_repair(row)
        receipt = self._receipt(row["document_id"], part_hash)
        return f"{INDEX_RECEIPT_PREFIX}{receipt}\n{part}"

    def _stable_mirror_parts(self):
        return self.db.execute("""SELECT p.* FROM google_docs_parts p
            JOIN google_docs_publications d USING(segment_id)
            WHERE d.updating=0 AND p.part<d.part_count AND p.document_id IS NOT NULL
                AND p.written_hash=p.indexed_hash AND NOT EXISTS(
                    SELECT 1 FROM sync_jobs j WHERE j.segment_id=p.segment_id
                    AND j.stage NOT IN ('done','superseded','missing')
                    AND j.error='docs_web_reconciliation_required'
                ) ORDER BY p.segment_id,p.part""").fetchall()

    async def reconcile_mirrors(self, inventory):
        """Queue repairs to current managed copies even if SQLite content is unchanged."""
        from .publication import allowed_sources

        allowed = allowed_sources(self.store)
        rows = self._stable_mirror_parts()
        blocked = []
        candidates = self._reconciliation_candidates(rows, allowed, inventory, blocked)
        drift = {}
        inspect_many = getattr(self.client, "inspect_many", None)
        for batch in batched(candidates, MAX_INSPECT_BATCH if inspect_many else 1):
            matches = [None] * len(batch)
            if inspect_many and len(batch) > 1:
                try:
                    requests = [
                        (journal.document_id, snapshot_sha256(text))
                        for _, _, journal, text, _ in batch
                    ]
                    with provider_timing("docs_batch_export"):
                        proofs = await inspect_many(requests)
                except DocsWebError:
                    pass
                else:
                    if (
                        isinstance(proofs, list)
                        and len(proofs) == len(batch)
                        and all(type(proof) is bool for proof in proofs)
                    ):
                        matches = proofs
            for (row, mapping, journal, text, prefix), matched in zip(batch, matches, strict=True):
                if matched is True:
                    continue
                try:
                    # A negative export is not drift evidence. Skip only the
                    # duplicate export, never the authoritative editor read.
                    if await journal.matches_remote(text, editor_only=matched is False):
                        continue
                except DocsWebError as error:
                    blocked.append(
                        {"reason": failure_code(error), "document_segment": row["segment_id"]}
                    )
                    continue
                drift[row["segment_id"], row["part"]] = row, mapping, journal, text, prefix

        if drift:
            # Provider reads await outside SQLite. Recheck the exact local
            # evidence before queuing repair and prevent a concurrent writer
            # from changing it between the recheck and the state transition.
            with self.db:
                self.db.execute("BEGIN IMMEDIATE")
                current = {
                    (row["segment_id"], row["part"]): row
                    for row in self._stable_mirror_parts()
                    if (row["segment_id"], row["part"]) in drift
                }
                current_allowed = allowed_sources(self.store)
                revisions = {}
                for key, (row, mapping, journal, text, prefix) in drift.items():
                    segment_id, _ = key
                    # The classifier already admitted these exact values. Do
                    # not restart it under the write lock or reclassify newer
                    # evidence using an old provider observation.
                    if (
                        current.get(key) != row
                        or current_allowed.get(row["source_id"]) != mapping
                        or inventory.get(row["source_id"], {}).get("drive_document_id")
                        != row["document_id"]
                        or self._reconciliation_prefix(row) != prefix
                        or journal._load() != {"text": text}
                    ):
                        blocked.append(
                            {"reason": "docs_web_uncertain", "document_segment": segment_id}
                        )
                        continue
                    self._mark_repair(row)
                    revisions[segment_id] = mapping["revision"]
                self.db.executemany(
                    "UPDATE segments SET revision=revision+1 WHERE id=? AND revision=?",
                    revisions.items(),
                )
        return blocked

    def _reconciliation_prefix(self, row):
        receipt = self._receipt(row["document_id"], row["written_hash"])
        return f"{INDEX_RECEIPT_PREFIX}{receipt}\n"

    def _reconciliation_candidates(self, rows, allowed, inventory, blocked):
        for row in rows:
            source_id, document_id = row["source_id"], row["document_id"]
            mapping = allowed.get(source_id)
            decision = classify_source(row, mapping, inventory)
            if decision == "blocked":
                blocked.append(
                    {"reason": "docs_web_uncertain", "document_segment": row["segment_id"]}
                )
                continue
            if decision == "skip" or (
                decision is None
                and (
                    not mapping
                    or mapping["segment_id"] != row["segment_id"]
                    or not mapping["content_hash"]
                    or mapping["source_revision"] != mapping["revision"]
                    or inventory.get(source_id, {}).get("drive_document_id") != document_id
                )
            ):
                continue
            journal = DocumentJournal(self.store, self.client, document_id)
            prefix = self._reconciliation_prefix(row)
            recorded = journal._load()
            text = recorded["text"]
            # Pending and repair journals are ownership of the retained
            # write, not committed evidence. Never give them to the helper.
            proof = "blocked"
            if recorded.keys() == {"text"}:
                proof = classify_committed_journal(text, prefix, row["written_hash"])
                if proof is None:
                    proof = (
                        "candidate"
                        if text.startswith(prefix)
                        and snapshot_sha256(text[len(prefix) :]) == row["written_hash"]
                        else "blocked"
                    )
            if proof != "candidate":
                blocked.append(
                    {"reason": "docs_web_uncertain", "document_segment": row["segment_id"]}
                )
                continue
            yield row, mapping, journal, text, prefix

    async def _document(self, segment_id, number, title):
        row = self._part(segment_id, number)
        document_id = row["document_id"]
        if document_id and not row["creating"]:
            return document_id
        if not document_id:
            creation_title = source_names.drive_creation_name(
                self.store, segment_id, number, new=not row["creating"]
            )
            if row["creating"]:
                try:
                    result = await self.client.call("find", title=creation_title)
                except DocsWebError as error:
                    if error.code == "docs_web_auth_required":
                        raise
                    raise DocsWebError("docs_web_create_uncertain") from None
                candidates = result.get("ids", [])
                if (
                    type(candidates) is not list
                    or len(candidates) != 1
                    or type(candidates[0]) is not str
                    or not candidates[0]
                ):
                    raise DocsWebError("docs_web_create_uncertain")
                document_id = candidates[0]
            else:
                claimed = claim_docs_endpoint(
                    self.store,
                    self.pending_claim,
                    number,
                    "create",
                    before_claim=self._check_mutation,
                    creation_title=creation_title,
                )
                if claimed is False:
                    raise DocsWebError("docs_web_create_uncertain")
                if claimed is None:
                    with self.db:
                        self.db.execute("BEGIN IMMEDIATE")
                        self._check_mutation()
                        self.db.execute(
                            "UPDATE google_docs_parts SET creating=1 WHERE segment_id=? AND part=?",
                            (segment_id, number),
                        )
                else:
                    self._check_mutation()
                try:
                    document_id = await self.client.create(creation_title)
                except DocsWebError as error:
                    if error.definitely_not_sent:
                        with self.db:
                            self.db.execute(
                                "UPDATE google_docs_parts SET creating=0 WHERE segment_id=? AND part=?",
                                (segment_id, number),
                            )
                    raise
            recorded = finish_docs_create(
                self.store,
                self.pending_claim,
                number,
                document_id,
                before_claim=self._check_mutation,
                creation_title=creation_title,
            )
            if recorded is False:
                raise DocsWebError("docs_web_create_uncertain")
            if recorded is None:
                with self.db:
                    self.db.execute(
                        "UPDATE google_docs_parts SET document_id=? WHERE segment_id=? AND part=?",
                        (document_id, segment_id, number),
                    )
        # A lost rename response must leave a durable ID, so retry never allocates a second Doc.
        self._check_mutation()
        await self.client.confirm_title(document_id, title)
        confirmed = finish_docs_create(
            self.store,
            self.pending_claim,
            number,
            document_id,
            before_claim=self._check_mutation,
            verified_title=title,
        )
        if confirmed is False:
            raise DocsWebError("docs_web_title_unconfirmed")
        if confirmed is None:
            with self.db:
                self.db.execute(
                    "UPDATE google_docs_parts SET creating=0 WHERE segment_id=? AND part=?",
                    (segment_id, number),
                )
        return document_id

    async def _source(self, row, document_id, title, inventory):
        matches = [item for item in inventory if item.get("drive_document_id") == document_id]
        if row["source_id"]:
            registered = next((item for item in inventory if item["id"] == row["source_id"]), None)
            if registered is None:
                raise DocsWebError("remote_missing")
            # Some inventory responses omit Drive metadata. An explicit mismatch,
            # however, is never evidence for our registered document.
            if registered.get("drive_document_id", document_id) != document_id:
                raise DocsWebError("remote_missing")
            return row["source_id"], False
        if len(matches) > 1:
            raise DocsWebError("docs_web_link_uncertain")
        request_key = f"docs-link-result:{row['segment_id']}:{row['part']}"
        if matches:
            observed_identity = matches[0]
            source_id = observed_identity["id"]
        else:
            if row["linking"]:
                raise DocsWebError("docs_web_link_uncertain")
            claimed = claim_docs_endpoint(
                self.store,
                self.pending_claim,
                row["part"],
                "link",
                before_claim=self._check_mutation,
                document_id=document_id,
            )
            if claimed is False:
                raise DocsWebError("docs_web_link_uncertain")
            if claimed is None:
                with self.db:
                    self.db.execute("BEGIN IMMEDIATE")
                    self._check_mutation()
                    self.db.execute(
                        "UPDATE google_docs_parts SET linking=1 WHERE segment_id=? AND part=?",
                        (row["segment_id"], row["part"]),
                    )
            else:
                self._check_mutation()
            try:
                source_id = await self.notebook.add_document(document_id, title)
            except Exception as error:
                if getattr(error, "definitely_not_sent", False):
                    with self.db:
                        self.db.execute(
                            "UPDATE google_docs_parts SET linking=0 WHERE segment_id=? AND part=?",
                            (row["segment_id"], row["part"]),
                        )
                    raise
                # The source may be registered after the request loses its response.
                linked = [
                    item
                    for item in await self._list_notebook_sources()
                    if item.get("drive_document_id") == document_id
                ]
                if len(linked) != 1:
                    raise
                source_id = linked[0]["id"]
            else:
                # A returned ID is useful creation evidence only if that ID
                # was not recorded in the pre-request notebook inventory.
                # Preserve it before requiring an independent identity read.
                if (
                    isinstance(source_id, str)
                    and source_id
                    and not any(item["id"] == source_id for item in inventory)
                ):
                    with self.db:
                        self.db.execute(
                            "INSERT OR REPLACE INTO checkpoints(key,value) VALUES(?,?)",
                            (request_key, json.dumps([document_id, source_id])),
                        )
                # Do not manufacture Drive identity from the add response alone.
                # An ambiguous result stays in linking state; retry only adopts
                # an independently observed, uniquely matching Drive source.
                linked = [
                    item
                    for item in await self._list_notebook_sources()
                    if item.get("drive_document_id") == document_id
                ]
                if len(linked) != 1 or linked[0]["id"] != source_id:
                    raise DocsWebError("docs_web_link_uncertain")
            observed_identity = linked[0]
            if not any(item["id"] == source_id for item in inventory):
                inventory.append(observed_identity)
        finalized = finish_docs_link(
            self.store,
            self.pending_claim,
            row["part"],
            document_id,
            source_id,
            observed_identity,
            before_claim=self._check_mutation,
        )
        if finalized is False:
            raise DocsWebError("docs_web_link_uncertain")
        if finalized is True:
            return source_id, True
        with self.db:
            result = self.db.execute(
                "SELECT value FROM checkpoints WHERE key=?", (request_key,)
            ).fetchone()
            created = bool(result and json.loads(result[0]) == [document_id, source_id])
            self.db.execute(
                "UPDATE google_docs_parts SET source_id=?,linking=0 WHERE segment_id=? AND part=?",
                (source_id, row["segment_id"], row["part"]),
            )
            self.db.execute(
                "INSERT OR IGNORE INTO checkpoints(key,value) VALUES(?,?)",
                (_LINK_OWNERSHIP + source_id, "created" if created else "discovered"),
            )
            if created:
                self.db.execute("INSERT OR IGNORE INTO registered_sources VALUES(?)", (source_id,))
            self.db.execute("DELETE FROM checkpoints WHERE key=?", (request_key,))
        return source_id, True

    async def _verify_part(self, segment_id, number, journal, model, *, invalidate=None):
        try:
            return await journal.verify_remote(model)
        except DocsWebError as error:
            if error.code in {"docs_web_conflict", "docs_web_uncertain"}:
                # A previously indexed receipt cannot attest a now-mismatching
                # document. Force independent re-indexing after reconciliation.
                if invalidate is not None:
                    finish_written_checkpoint(
                        self.store, invalidate, None, self._check_mutation, rejected=error.code
                    )
                    raise
                with self.db:
                    self.db.execute(
                        """UPDATE google_docs_parts SET written_hash=NULL,indexed_hash=NULL
                        WHERE segment_id=? AND part=?""",
                        (segment_id, number),
                    )
            raise

    async def recheck_index(self, part):
        if not part["indexed_hash"]:
            raise DocsWebError("docs_web_uncertain")
        receipt = self._receipt(part["document_id"], part["indexed_hash"])
        await self.notebook.refresh_document(part["source_id"], receipt)

    async def publish(self, segment_id, text, *, replaceable=()):
        parts = split_document(text)
        inventory = await self._list_notebook_sources()
        self._check_mutation()
        existing = self.db.execute(
            "SELECT * FROM google_docs_parts WHERE segment_id=? ORDER BY part", (segment_id,)
        ).fetchall()
        active = [row for row in existing if row["part"] < len(parts)]
        if len(parts) > 1 or len(existing) > 1:
            # Do not update or register one part until we know that another
            # part's retained submission has a proved outcome. This includes
            # an old part that a new, smaller revision would otherwise drop.
            for row in existing:
                if row["document_id"]:
                    await DocumentJournal(
                        self.store, self.client, row["document_id"]
                    ).preflight_pending()
        registered = {item["id"]: item for item in inventory}
        attached = {item.get("drive_document_id") for item in inventory}
        covered = set()
        for row in active:
            document_id, source_id = row["document_id"], row["source_id"]
            if source_id:
                item = registered.get(source_id)
                if item is None or item.get("drive_document_id", document_id) != document_id:
                    # The link is already recorded, even if its first index
                    # hasn't completed. Inventory omission does not prove the
                    # link is gone; keep the association and do not add again.
                    raise DocsWebError("remote_missing")
                covered.add(source_id)
            elif document_id and document_id in attached:
                matches = [
                    item["id"] for item in inventory if item.get("drive_document_id") == document_id
                ]
                if len(matches) != 1:
                    raise DocsWebError("docs_web_link_uncertain")
                covered.add(matches[0])
        new_slots = len(parts) - len(covered)
        total = len(inventory) + new_slots
        if total > 50:
            raise DocsWebError("SourceQuota")
        if new_slots and total == 50:
            if not set(replaceable).intersection(registered).difference(covered):
                raise DocsWebError("SpareSlotNeeded")
        with self.db:
            self.db.execute(
                """INSERT INTO google_docs_publications(segment_id,updating) VALUES(?,1)
                ON CONFLICT(segment_id) DO UPDATE SET updating=1""",
                (segment_id,),
            )
            self.db.executemany(
                "INSERT OR IGNORE INTO google_docs_parts(segment_id,part) VALUES(?,?)",
                ((segment_id, number) for number in range(len(parts))),
            )
        sources = []
        verified_parts = []
        for number, part in enumerate(parts):
            title = source_names.docs_name(segment_id, number)
            document_id = await self._document(segment_id, number, title)
            delta = DocumentJournal(
                self.store,
                self.client,
                document_id,
                on_write=self.on_write,
                before_mutation=self.before_mutation,
                pending_claim=self.pending_claim,
            )
            wanted_hash = snapshot_sha256(part)
            row = self._part(segment_id, number)
            source_id = row["source_id"]
            owned = (
                source_id
                and registered.get(source_id, {}).get("drive_document_id") == document_id
                and self.db.execute(
                    """SELECT 1 FROM source_receipts r JOIN outbound_revisions o USING(segment_id,revision)
                       WHERE r.source_id=? AND r.segment_id=? AND r.masking_policy IN (?,?)
                         AND r.masking_policy=o.masking_policy AND r.sha256=o.sha256
                         AND r.remote_state='ready'""",
                    (source_id, segment_id, MASKING_POLICY, OUTBOUND_POLICY),
                ).fetchone()
            )
            self.progress("upload", segment_id)

            receipt = self._receipt(document_id, wanted_hash)
            model = f"{INDEX_RECEIPT_PREFIX}{receipt}\n{part}"
            try:
                if owned:
                    witness = capture_repair_generation(self.store, self.pending_claim, delta)
                    await delta.sync_mirror(
                        model,
                        repair_target=partial(self._repair_model, row, part, wanted_hash, witness),
                    )
                    receipt = self._receipt(document_id, wanted_hash)
                    model = f"{INDEX_RECEIPT_PREFIX}{receipt}\n{part}"
                else:
                    await delta.sync(model)
                # A save ACK is not independent evidence of the final document.
                # Also recheck when a prior attempt saved but failed before indexing.
                written = (
                    capture_written_checkpoint(
                        self.store,
                        self.pending_claim,
                        number,
                        document_id,
                        source_id,
                        wanted_hash,
                        model,
                    )
                    if owned and self.before_mutation is not None
                    else None
                )
                revision = await self._verify_part(segment_id, number, delta, model)
            finally:
                self.write_payload_bytes += delta.write_payload_bytes
            if written is not None:
                finish_written_checkpoint(self.store, written, revision, self._check_mutation)
            else:
                with self.db:
                    self.db.execute(
                        "UPDATE google_docs_parts SET written_hash=? WHERE segment_id=? AND part=?",
                        (wanted_hash, segment_id, number),
                    )
            row = self._part(segment_id, number)
            source_id, newly_linked = await self._source(row, document_id, title, inventory)
            if newly_linked or row["indexed_hash"] != wanted_hash:
                self.progress("readiness", segment_id)
                self._check_mutation()
                witness = capture_index_checkpoint(
                    self.store,
                    self.pending_claim,
                    number,
                    document_id,
                    source_id,
                    wanted_hash,
                    receipt,
                    model,
                )
                await self.notebook.refresh_document(
                    source_id,
                    receipt,
                    refresh=not newly_linked,
                )
                if witness is not None:
                    finish_index_checkpoint(self.store, witness, self._check_mutation)
                else:
                    with self.db:
                        self.db.execute(
                            "UPDATE google_docs_parts SET indexed_hash=? WHERE source_id=?",
                            (wanted_hash, source_id),
                        )
                        state = self._receipt_state(document_id)
                        if state.get("pending"):
                            state["pending"] = False
                            self._write_receipt_state(document_id, state)
            sources.append(source_id)
            verified_parts.append((number, delta, model, document_id, source_id, wanted_hash))
        # Indexing can take a long time; do not publish a multipart revision
        # if an already processed part changed while another part was indexed.
        # This is a second observation, not a server-side atomic write lock.
        for number, delta, model, document_id, source_id, wanted_hash in verified_parts:
            witness = (
                capture_written_checkpoint(
                    self.store,
                    self.pending_claim,
                    number,
                    document_id,
                    source_id,
                    wanted_hash,
                    model,
                    invalidate=True,
                )
                if self.before_mutation is not None
                else None
            )
            await self._verify_part(segment_id, number, delta, model, invalidate=witness)
        return sources
