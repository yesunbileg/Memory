"""Independently certified native masks for a bounded union of credential families."""

import os
import re
import struct
import subprocess
import sys
from dataclasses import dataclass

from . import rust_assignment_guard as assignments
from . import rust_cookie_guard as values
from . import rust_provider_guard as providers
from ._native_helpers import bundled_helper

_MIN_CHARS = 256 * 1024
_TAIL_CHARS = 64 * 1024
_OFFSET = struct.Struct("<I")
MASKING_POLICY = 3
_COMMAND_HINTS = ("curl ", "sqlplus ", "curl\t", "sqlplus\t")
_SUBSCRIPT_CUE = re.compile(r"""\[\s*['"]""")
_QUERY_CUE = re.compile(r"(?i)[?&](?:token|access_token|auth_token|api_key|sig)=")


_FAMILY_HINTS = {
    "database_password_flag": ("mysql", "mariadb"),
    "pgpass": (":",),
    "sql_password": (),
    "command_password": (),
    "webhook": (
        "https://hooks.slack.com/services/",
        "https://discord.com/api/webhooks/",
        "https://discordapp.com/api/webhooks/",
    ),
    "jwt": ("eyJ",),
    "url_password": (),
    "credential_query": (),
    "credential_default": (),
}
TOKEN_LABELS = frozenset(_FAMILY_HINTS)


@dataclass(frozen=True)
class Plan:
    cut: int
    spans: list[tuple[int, int]]
    token_labels: frozenset[str] = frozenset()
    assignments: bool = False
    subscripts: bool = False
    mongolian_prose: bool = False
    english_prose: bool = False
    mongolian_direct: bool = False


def plan(
    text: str,
    expected_spans,
    patterns,
    requires_mask,
    folded: str,
    expected_subscripts=None,
    expected_mongolian_prose=None,
    expected_english_prose=None,
    expected_mongolian_direct=None,
) -> Plan | None:
    if len(text) < _MIN_CHARS:
        return None
    minimum = max(0, len(text) - _TAIL_CHARS)
    newline = text.find("\n", minimum, minimum + 1024)
    if newline < 0:
        return None
    cut = newline + 1
    tail = text[cut:]
    # Generic assignment values can extend beyond EOL. If this prefix
    # proof fails, leave only that family on the original Python path.
    assignments_present = (
        expected_spans is not None
        and text.find("=", 0, cut) < 0
        and text.find(":", 0, cut) < 0
        and bool(assignments._ROUTE.search(tail) or assignments._BEARER_ROUTE.search(tail))
    )
    spans = []
    if assignments_present:
        for left, right in expected_spans(text, cut):
            value = text[left:right]
            if (
                right - left in {4, 8}
                or len(spans) >= values._MAX_RECORDS
                or not value.isascii()
                or "\r" in value
                or "\n" in value
            ):
                return None
            spans.append((left, right))

    subscripts_present = False
    if expected_subscripts is not None:
        # Match the prefix cue against the whole document so even a bracket
        # followed by whitespace across the cut forces the exact fallback.
        cue = _SUBSCRIPT_CUE.search(text)
        if cue is not None and cue.start() >= cut:
            for left, right in expected_subscripts(text, cut):
                if right - left in {4, 8} or len(spans) >= values._MAX_RECORDS:
                    return None
                spans.append((left, right))
                subscripts_present = True

    mongolian_prose_present = mongolian_direct_present = False
    if expected_mongolian_prose is not None or expected_mongolian_direct is not None:
        # Every legacy name in these grammars contains a Cyrillic stem.
        # Prove both prefixes against the original folded document; a
        # multiline quoted value may otherwise have started before the cut.
        folded_cut = len(folded) - len(tail.casefold())
        if not any(
            folded.find(cue, 0, folded_cut) >= 0 for cue in ("нууц", "нэвтрэх", "түлхүүр", "токен")
        ):
            for is_prose, expected in (
                (True, expected_mongolian_prose),
                (False, expected_mongolian_direct),
            ):
                if expected is None:
                    continue
                for left, right in expected(text, cut):
                    if right - left in {4, 8} or len(spans) >= values._MAX_RECORDS:
                        return None
                    spans.append((left, right))
                    if is_prose:
                        mongolian_prose_present = True
                    else:
                        mongolian_direct_present = True

    english_prose_present = False
    if expected_english_prose is not None:
        folded_cut = len(folded) - len(tail.casefold())
        # Every admitted policy key contains one of these stems. Python's
        # special dotted/dotless I aliases aren't all preserved by fold.
        prefix_cues = ("password", "passwd", "passphrase", "secret", "api", "private", "token")
        if not any(folded.find(cue, 0, folded_cut) >= 0 for cue in prefix_cues) and not any(
            text.find(ch, 0, cut) >= 0 for ch in ("İ", "ı")
        ):
            for left, right in expected_english_prose(text, cut):
                if right - left in {4, 8} or len(spans) >= values._MAX_RECORDS:
                    return None
                spans.append((left, right))
                english_prose_present = True

    # The LF fence cannot split a command or explicit token. Require no
    # prefix cue, and verify all tail ranges with the original policy.
    token_labels = set()
    for label, hints in _FAMILY_HINTS.items():
        pattern = patterns.get(label)
        if pattern is None or any(text.find(hint, 0, cut) >= 0 for hint in hints):
            continue
        if label == "pgpass" and tail.count(":") < 4:
            continue
        if label == "sql_password":
            # Every credential requires PASSWORD under Python IGNORECASE
            # (long s casefolds to s). Its only potentially multiline part
            # before the statement is whitespace; the LF fence cannot split
            # the statement/comment carrying the actual password.
            folded_cut = len(folded) - len(tail.casefold())
            if folded.find("password", 0, folded_cut) >= 0:
                continue
        if label == "command_password":
            # The original grammar uses a global *case-sensitive* raw hint
            # and a case-insensitive line grammar. A lowercase hint in the
            # tail can activate uppercase / long-s SQLPLUS in the prefix.
            # Disallow both spellings at the prefix and independently ensure
            # the helper sees the same raw gate in its bounded input.
            folded_cut = len(folded) - len(tail.casefold())
            if any(folded.find(word, 0, folded_cut) >= 0 for word in ("curl", "sqlplus")):
                continue
            if not any(hint in tail for hint in _COMMAND_HINTS):
                continue
        if label == "credential_default":
            # Both alternatives require the credential suffix before the LF
            # fence. Casefold covers long s; Python IGNORECASE additionally
            # treats both dotted/dotless I as "i" in API, so disqualify either
            # anywhere in the prefix rather than assume an ASCII spelling.
            folded_cut = len(folded) - len(tail.casefold())
            if any(folded.find(word, 0, folded_cut) >= 0 for word in ("password", "secret", "api")):
                continue
            if any(text.find(ch, 0, cut) >= 0 for ch in ("İ", "ı")):
                continue
        if label in {"url_password", "credential_query"}:
            if sys.implementation.name != "cpython" or sys.version_info[:2] != (3, 12):
                continue
            if label == "url_password":
                # LF fences both components of userinfo and its trailing @.
                if text.find("://", 0, cut) >= 0 and text.find("@", 0, cut) >= 0:
                    continue
            elif _QUERY_CUE.search(text, 0, cut):
                continue
        for match in pattern.finditer(text, cut):
            left, right = match.span("value") if "value" in pattern.groupindex else match.span()
            if not requires_mask(text, (left, right)):
                continue
            if right - left in {4, 8} or len(spans) >= values._MAX_RECORDS:
                return None
            token_labels.add(label)
            spans.append((left, right))
    if not spans:
        return None
    # More than one candidate on a line/multiline, or any nested lexical
    # ambiguity, is checked against these exact original-source witnesses.
    merged = []
    for start, end in sorted(spans):
        if merged and start <= merged[-1][1]:
            left, right = merged[-1]
            merged[-1] = (left, max(right, end))
        else:
            merged.append((start, end))
    return Plan(
        cut,
        merged,
        frozenset(token_labels),
        assignments_present,
        subscripts_present,
        mongolian_prose_present,
        english_prose_present,
        mongolian_direct_present,
    )


def _run(binary, argument, data):
    result = subprocess.run(
        [binary, argument],
        input=data,
        capture_output=True,
        timeout=2,
        env={"PATH": os.defpath, "LC_ALL": "C.UTF-8"},
        check=False,
    )
    return result.stdout if not result.returncode and not result.stderr else None


def _verified(text, source, witness, assignment_pattern, requires_mask, packet):
    patches = values._verified_cookie_patches(
        text,
        text[witness.cut :],
        witness.cut,
        packet,
        assignment_pattern,
        requires_mask,
        expected=witness.spans,
        magic=b"ARM1",
    )
    return None if patches is None else values._overlay(source, patches)


def mask_standalone(text, source, witness, assignment_pattern, requires_mask):
    if witness is None or len(source) != len(text):
        return None
    try:
        binary = bundled_helper("memory-rust-sync-clock")
        if binary is not None:
            reply = _run(binary, "--mask-bounded-assignments", text[witness.cut :].encode("utf-8"))
            if reply is not None:
                return _verified(text, source, witness, assignment_pattern, requires_mask, reply)
    except (OSError, ValueError, subprocess.TimeoutExpired):
        pass
    return None


def mask_with_provider(
    text: str,
    hints: tuple[str, ...],
    provider_pattern: re.Pattern[bytes],
    witness: Plan,
    assignment_pattern: re.Pattern[str],
    requires_mask,
) -> str | None:
    cut = providers._provider_tail_start(text, hints)
    if cut is None or cut > witness.cut:
        return None
    try:
        binary = bundled_helper("memory-rust-sync-clock")
        if binary is None:
            return None
        offset = len(text[cut : witness.cut].encode("utf-8"))
        data = text[cut:].encode("utf-8")
        reply = _run(
            binary, "--mask-provider-assignment-tail", b"PAQ1" + _OFFSET.pack(offset) + data
        )
        if reply is None or len(reply) < 8 or not reply.startswith(b"PAM1"):
            return None
        start = 8 + _OFFSET.unpack_from(reply, 4)[0]
        if start > len(reply):
            return None
        provider = providers._checked_mask(data, reply[8:start], provider_pattern)
        if provider is None:
            return None
        return _verified(
            text, text[:cut] + provider, witness, assignment_pattern, requires_mask, reply[start:]
        )
    except (OSError, ValueError, subprocess.TimeoutExpired):
        return None
