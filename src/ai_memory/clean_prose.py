"""A narrow policy-3 lexical proof for uncomplicated Markdown prose.

This does not interpret general Markdown or approve publication. It proves
that all non-entropy credential grammars are inapplicable; when a long
ASCII token may remain, the complete original entropy policy still runs.
"""

import re

MASKING_POLICY = 3
_MIN_CHARS = 4 * 1024
_MAX_CHARS = 2 * 1024 * 1024
# No quotes, backticks, underscore, slash, backslash, colon, equals, ampersand
# or at-sign. Those are mandatory syntax for most explicit credential forms.
_ALPHABET = re.compile(r"[A-Za-z0-9А-Яа-яЁёӨөҮү \t\r\n#*+.,;!?\[\]()\-]*")
# Exceptions to the forbidden-syntax proof: explicit provider formats using
# alphanumerics/dots/dashes, JWTs, PEM markers, and database password flags.
_MARKERS = (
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
_SQL_PASSWORD = re.compile(r"password", re.ASCII | re.IGNORECASE)
_DIGIT = re.compile(r"[0-9]")
# Every UTF-8 byte outside the ASCII entropy alphabet is a separator, just
# as every corresponding non-ASCII decoded scalar is to the legacy regex.
_TOKEN_TABLE = bytes(
    0 if code in b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_-" else 1
    for code in range(256)
)
_LONG_RUN = b"\0" * 28
_BYTE_LETTER = re.compile(rb"[A-Za-z]")
_BYTE_DIGIT = re.compile(rb"[0-9]")
_MAX_PROVED_RUNS = 10_000


def entropy_only(text: str) -> bool | None:
    """None = not proved; False = clean; True = run only legacy entropy."""
    if not _MIN_CHARS <= len(text) <= _MAX_CHARS:
        return None
    if not _ALPHABET.fullmatch(text) or _SQL_PASSWORD.search(text):
        return None
    if any(marker in text for marker in _MARKERS):
        return None
    if not _DIGIT.search(text):
        return False
    raw = text.encode("utf-8")
    classes = raw.translate(_TOKEN_TABLE)
    cursor = 0
    # C-level byte searches certify every maximal ASCII token run without
    # starting a process for already-proved clean text.
    for _ in range(_MAX_PROVED_RUNS):
        start = classes.find(_LONG_RUN, cursor)
        if start < 0:
            return False
        end = classes.find(b"\1", start + len(_LONG_RUN))
        if end < 0:
            end = len(classes)
        if _BYTE_DIGIT.search(raw, start, end) and _BYTE_LETTER.search(raw, start, end):
            return True
        cursor = end
    return True
