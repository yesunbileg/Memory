"""Borrow a previously verified subject from the publisher, never from settings.

This is an internal trusted-provider boundary, not an identity verifier or a
new authentication flow. The pinned browser SDK does not supply this capability.
"""
import json
import re

from .archive_lock import current_archive_lock_fd
from .outbound_policy import OUTBOUND_POLICY
from .privacy import snapshot_sha256
from .rust_catalog import _invalid_constant, _unique_keys

_KEYS = ("archive_instance_id", "notebook_id", "notebook_identity")
_ID = re.compile(r"[A-Za-z0-9][A-Za-z0-9_-]{0,127}\Z")


def _decode(raw):
    return json.loads(raw, object_pairs_hook=_unique_keys, parse_constant=_invalid_constant)


def _settings(store):
    return dict(store.connection.execute(
        "SELECT key,value FROM main.settings WHERE key IN "
        "('archive_instance_id','notebook_id','notebook_identity')"
    ).fetchall())


def _identity(session, adapter):
    # The trusted owner must pin the SAME verified provider session used for
    # the claim inventory and subsequent tracked registration/body callbacks.
    # No network or authentication may occur in these synchronous methods.
    if session is None or adapter is None or session.owns_upload_adapter(adapter) is not True:
        return None
    value = session.identity()
    if type(value) is not dict or set(value) != {"issuer", "subject", "notebook", "account_email"}:
        return None
    if not all(type(v) is str and v and len(v) <= 256 and v.isprintable() for v in value.values()):
        return None
    if (value["issuer"] != "https://accounts.google.com"
        or not _ID.fullmatch(value["notebook"])
        or "@" not in value["account_email"] or len(value["account_email"]) > 254
        or "@" in value["subject"]):
        return None
    return dict(value)


class AttemptBinding:
    """In-process capability valid only inside its original owner/session scope."""
    def __init__(self, store, session, adapter, job, raw, sha, notebook_id, inventory):
        self._store, self._session, self._adapter = store, session, adapter
        self._fd = current_archive_lock_fd(store.path)
        if self._fd is None or store.connection.in_transaction or OUTBOUND_POLICY != 4:
            raise ValueError("missing owner")
        self._identity = _identity(session, adapter)
        if self._identity is None or self._identity["notebook"] != notebook_id:
            raise ValueError("missing verified subject")
        # The owner must return the complete listing from the same pinned
        # session. Reuse that listing; never query another session here.
        if (type(inventory) is not dict or inventory.get("complete") is not True
            or inventory.get("session") != self._identity
            or type(inventory.get("sources")) is not list or len(inventory["sources"]) >= 49):
            raise ValueError("unproved inventory")
        ids = []
        for source in inventory["sources"]:
            if (type(source) is not dict or type(source.get("id")) is not str
                or not _ID.fullmatch(source["id"]) or source["id"] in ids):
                raise ValueError("invalid inventory")
            ids.append(source["id"])
        self._prior = tuple(ids)
        self._settings = _settings(store)
        if set(self._settings) != set(_KEYS) or not all(type(v) is str and len(v) <= 8192 for v in self._settings.values()):
            raise ValueError("missing binding settings")
        instance, notebook, cached = (_decode(self._settings[k]) for k in _KEYS)
        if (type(instance) is not str or not instance or len(instance) > 256
            or notebook != notebook_id or type(cached) is not dict
            or cached.get("id") != notebook_id or cached.get("can_write") is not True
            or cached.get("account") != self._identity["account_email"]):
            raise ValueError("binding mismatch")
        if (type(job["id"]) is not int or job["id"] < 1
            or type(job["revision"]) is not int or job["revision"] < 1
            or job["stage"] != "pending" or job["old_source_ids"] != "[]"
            or type(raw) is not bytes or not raw or snapshot_sha256(raw) != sha
            or job["title"] != f'{job["segment_id"]}-r{job["revision"]}-{sha[:16]}.md'):
            raise ValueError("invalid fresh claim")
        self._job = (job["id"], job["segment_id"], job["revision"], job["title"], sha)
        self._raw = raw
        self._key = f'markdown-attempt-binding:{job["id"]}'
        self._marker = json.dumps(dict(version=1, archive_instance=instance,
            job_id=job["id"], segment=job["segment_id"], revision=job["revision"],
            title=job["title"], masking_policy=4, snapshot_sha256=sha,
            issuer=self._identity["issuer"], account_subject=self._identity["subject"],
            notebook_id=notebook_id), separators=(",", ":"), ensure_ascii=True)
        if not self.valid(committed=False):
            raise ValueError("stale owner or previous attempt")

    def packet(self, store, job, raw, sha, notebook_id, prior):
        if (store is not self._store or notebook_id != self._identity["notebook"]
            or self._job != (job["id"], job["segment_id"], job["revision"], job["title"], sha)
            or type(raw) is not bytes or snapshot_sha256(raw) != sha
            or tuple(prior) != self._prior or not self.valid(committed=False)):
            return None
        return dict(marker=self._marker, archive_instance_json=self._settings[_KEYS[0]],
            notebook_json=self._settings[_KEYS[1]], identity_json=self._settings[_KEYS[2]],
            account_email=self._identity["account_email"])

    def valid(self, *, committed):
        try:
            if (current_archive_lock_fd(self._store.path) != self._fd
                or self._store.connection.in_transaction
                or _identity(self._session, self._adapter) != self._identity
                or _settings(self._store) != self._settings):
                return False
            db = self._store.connection
            state = db.execute(
                """SELECT j.stage,j.old_source_ids,j.prior_source_ids,o.snapshot
                   FROM main.sync_jobs j JOIN main.segments s
                     ON s.id=j.segment_id AND s.revision=j.revision
                   JOIN main.outbound_revisions o
                     ON o.segment_id=j.segment_id AND o.revision=j.revision
                   WHERE j.id=? AND j.segment_id=? AND j.revision=? AND j.title=?
                     AND o.sha256=? AND o.masking_policy=4
                     AND s.state IN ('open','sealed') AND s.content_hash<>''""",
                self._job,
            ).fetchone()
            if state is None or state[1] != "[]" or state[3] != self._raw:
                return False
            row = db.execute(
                "SELECT value FROM main.checkpoints WHERE key=?", (self._key,)
            ).fetchone()
            if committed:
                return (state[0] in ("uploading", "registered", "processing")
                        and _decode(state[2]) == list(self._prior)
                        and row is not None and row[0] == self._marker)
            return state[0] == "pending" and state[2] is None and row is None
        except Exception:
            return False


def capture_attempt_binding(store, session, adapter, job, raw, sha, notebook_id, inventory):
    """None means HOLD, never permission to fall back to an unbound claim."""
    try:
        return AttemptBinding(store, session, adapter, job, raw, sha, notebook_id, inventory)
    except Exception:
        return None
