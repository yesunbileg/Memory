"""Independent coverage check for native policy-3 ASCII command masks."""

import re

MASKING_POLICY = 3
_MAX_SPANS = 10_000
_PREFIX = (
    r"(?im)^[ \t]*(?:curl[ \t]+[^\r\n]*?(?:-u|--user)[ \t]+[^:\s]+:"
    r"|sqlplus[ \t]+[^/\s]+/)"
)
_VALUE = r"[^\s$@\"'`]+"
_PATTERN = _PREFIX + r"(?P<value>" + _VALUE + ")"
# Require a valid first character so the lazy curl prefix selects exactly
# the same first viable flag as the policy. Then certify the greedy extent
# independently with a delimiter search, rather than trusting a native negative.
_CUE = re.compile(_PREFIX + r"(?=[^\s$@\"'`])")
_STOP = re.compile(r"[\s$@\"'`]")
_HINTS = ("curl ", "sqlplus ", "curl\t", "sqlplus\t")


def admits(text):
    return text.isascii() and any(hint in text for hint in _HINTS) and _CUE.search(text) is not None


def verified_applied_spans(text, records, requires_mask):
    if not admits(text) or type(records) is not list or len(records) > _MAX_SPANS:
        return None
    cues = _CUE.finditer(text)
    spans = []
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
        cue = next(cues, None)
        if cue is None or cue.end() != start:
            return None
        stop = _STOP.search(text, start)
        if end != (stop.start() if stop else len(text)):
            return None
        if requires_mask(text, (start, end)) is not applied:
            return None
        if applied:
            spans.append((start, end))
        cursor = end
    if next(cues, None) is not None:
        return None
    return spans
