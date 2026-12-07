"""Independent proof of the bounded v10 colon-authorization header plan."""

import re

MASKING_POLICY = 3
_MAX_SPANS = 10_000
# Exact pinned general-assignment pattern; the candidate gate remains owned by
# privacy._assignment_patterns, and the caller checks _AUTH_VALUE separately.
_PATTERN = (
    r"(?i)(?<![\w.-])(?P<name>[A-Za-z0-9][A-Za-z0-9_.-]{0,79})[\"']?[ \t]*"
    r"(?P<sep>:=|=>|=(?!=)|:(?!=))[ \t]*"
    r"(?:(?P<scheme>bearer|basic|token)[ \t]+)?"
)
_VALUE_PATTERN = r"[A-Za-z0-9_~+/.=*-]+"
_VALUE = re.compile(_VALUE_PATTERN)
# ASCII headers/schemes only. The actual global canonical match must still
# have the same start and end before privacy.py consumes a plan entry.
_CUE = re.compile(
    r"(?aim)^[ \t]*(?P<header>(?:proxy-)?authorization)[ \t]*:[ \t]*"
    r"(?:bearer|basic|token)[ \t]+(?=[A-Za-z0-9_~+/.=*-])"
)


def _expected(text):
    for cue in _CUE.finditer(text):
        start = cue.end()
        match = _VALUE.match(text, start)
        if match is None:
            continue
        end = start + len(match.group().rstrip("."))
        if end > start:
            yield cue.start("header"), start, end


def verified_assignment_plan(text, records, requires_mask):
    """Return canonical assignment identities -> applied span or exemption.

    The parent verifies the request digest and family order. Prove every
    admitted prefix, maximal value end, and policy bit, including exemptions.
    The returned dictionary cannot authorize skipping any other assignment.
    An omitted, malformed, or incorrect record discards the entire family.
    """
    if type(records) is not list or len(records) > _MAX_SPANS:
        return None
    expected = _expected(text)
    plan = {}
    cursor = 0
    for record in records:
        if type(record) is not list or len(record) != 3:
            return None
        start, end, applied = record
        if (
            type(start) is not int
            or type(end) is not int
            or type(applied) is not bool
            or not cursor <= start < end <= len(text)
        ):
            return None
        witness = next(expected, None)
        if witness is None or witness[1:] != (start, end):
            return None
        if requires_mask(text, (start, end)) is not applied:
            return None
        plan[(witness[0], start)] = (start, end) if applied else None
        cursor = end
    if next(expected, None) is not None:
        return None
    return plan
