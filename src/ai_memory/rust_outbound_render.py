"""Render owner-masked fields or independently prove plain bodies in the same Rust batch."""

import os
import re
import subprocess

from ._native_helpers import bundled_helper

_MAX_BYTES = 16 * 1024 * 1024
_MIN_MESSAGES = 16
_BODY_FIELDS = ("platform", "title", "created_at", "updated_at")
_SEGMENT = re.compile(r"SEG-[0-9]{3,20}\Z")
_RECEIPT = re.compile(r"[0-9a-f]{64}\Z")


# These are routing hints, not a clear verdict. The Rust envelope rejects
# any proof-tagged field it cannot certify and returns no Markdown at all.
_PLAIN_BODY_SHAPE = re.compile(
    r"""[A-Za-z0-9А-Яа-яЁёӨөҮү \t\r\n\u00a0\u2002\u2003\u2009#*+.,;!?'"…—–“”‘’:\-]+"""
)
_PLAIN_BODY_INDENT = re.compile(r"(?m)^[ \t\u00a0\u2002\u2003\u2009]")
_PLAIN_BODY_BAD_COLON = re.compile(r":[^\r\n]*:|:[^ \t\r\n\u00a0\u2002\u2003\u2009]")
_PLAIN_BODY_LONG_ASCII = re.compile(r"[A-Za-z0-9-]{28}")
_PLAIN_RAW_HINTS = (
    "AKIA",
    "AIza",
    "sk-",
    "xox",
    "ya29.",
    "SG.",
    "hvs.",
    "glpat-",
    "eyJ",
    "-----",
    "mysql",
    "mariadb",
)
_PLAIN_FOLDED_HINTS = (
    "key",
    "pass",
    "secret",
    "token",
    "auth",
    "api",
    "cookie",
    "curl",
    "нууц",
    "нэвтрэх",
    "түлхүүр",
    "токен",
)
_MIN_PROOF_CHARS = 64
_MAX_PROOF_CHARS = 16_384


def _route_plain_body(body):
    if (
        type(body) is not str
        or not _MIN_PROOF_CHARS <= len(body) <= _MAX_PROOF_CHARS
        or not _PLAIN_BODY_SHAPE.fullmatch(body)
        or _PLAIN_BODY_INDENT.search(body)
        or ("\r" in body and "\r" in body.replace("\r\n", ""))
        or (":" in body and _PLAIN_BODY_BAD_COLON.search(body))
        or _PLAIN_BODY_LONG_ASCII.search(body)
        or any(hint in body for hint in _PLAIN_RAW_HINTS)
    ):
        return False
    folded = body.lower()
    return not any(hint in folded for hint in _PLAIN_FOLDED_HINTS)


def native_render(schema, segment_id, receipt, rows, metadata_for, heading_for, mask):
    if (
        len(rows) < _MIN_MESSAGES
        or len(rows) > 500_000
        or schema not in (1, 2)
        or not _SEGMENT.fullmatch(segment_id)
        or not _RECEIPT.fullmatch(receipt)
    ):
        return None
    try:
        binary = bundled_helper("memory-rust-cli")
    except ValueError:
        return None
    if binary is None:
        return None

    from . import privacy, rust_residual_proof

    proof_allowed = (
        privacy.MASKING_POLICY == rust_residual_proof.MASKING_POLICY
        and privacy._residual_proof_grammar() == rust_residual_proof.POLICY_GRAMMAR
    )
    metadata = {}
    messages = []
    proven_rows = []
    used = 0
    for row in rows:
        key = row["conversation_id"]
        if key not in metadata:
            stored = metadata_for(key)
            try:
                values = [stored[f] for f in _BODY_FIELDS]
                models = stored["models"]
                structural_id = stored["id"]
            except KeyError:
                return None
            if (
                structural_id != key
                or any(v is not None and type(v) is not str for v in values)
                or type(models) is not list
                or any(type(v) is not str for v in models)
            ):
                return None
            checked = [None if v is None else mask(v) for v in values]
            checked_models = [mask(v) for v in models]
            used += sum(len((v or "").encode()) for v in checked + checked_models)
            if used > _MAX_BYTES:
                return None
            metadata[key] = (
                {
                    "id": key,
                    **dict(zip(_BODY_FIELDS, checked, strict=True)),
                    "models": checked_models,
                },
                stored["platform"],
            )
        _, platform = metadata[key]
        heading = mask(heading_for(row, platform))
        body = row["text"]
        wants_proof = bool(proof_allowed and _route_plain_body(body))
        if not wants_proof:
            body = mask(body)
        proven_rows.append(wants_proof)
        used += len(heading.encode()) + len(body.encode())
        if used > _MAX_BYTES:
            return None
        messages.append(
            {"conversation_id": key, "sequence": row["sequence"], "heading": heading, "body": body}
        )
    packet = {
        "version": 1,
        "schema": schema,
        "segment_id": segment_id,
        "receipt": receipt,
        "metadata": [v[0] for v in metadata.values()],
        "messages": messages,
    }
    if any(proven_rows):
        packet["version"] = 2
        packet["proof_policy"] = rust_residual_proof.POLICY_GRAMMAR.hex()
        for message, wants_proof in zip(messages, proven_rows, strict=True):
            message["body_admission"] = "prove_plain" if wants_proof else "owner_masked"
    import json

    encoded = json.dumps(packet, ensure_ascii=False, separators=(",", ":")).encode()
    if len(encoded) > _MAX_BYTES:
        return None
    try:
        result = subprocess.run(
            [binary, "--render-masked-outbound"],
            input=encoded,
            capture_output=True,
            check=False,
            env={"PATH": os.defpath, "LC_ALL": "C.UTF-8"},
            timeout=3,
        )
    except (OSError, subprocess.TimeoutExpired):
        return None
    prefix = (
        f"---\nschema: {schema}\nsegment_id: {segment_id}\nmasking_policy: 3\n"
        f"archive_receipt: {receipt}\ntimezone: Asia/Ulaanbaatar\n---\n\n# {segment_id}\n"
    ).encode()
    if (
        result.returncode
        or result.stderr
        or not 0 < len(result.stdout) <= _MAX_BYTES
        or not result.stdout.startswith(prefix)
    ):
        return None
    try:
        return result.stdout.decode()
    except UnicodeError:
        return None
