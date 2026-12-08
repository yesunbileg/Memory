"""Independent proof of the database-flag applied policy-3 batch receipt."""

import re

MASKING_POLICY = 3
_MAX_SPANS = 10_000
# Exact existing policy grammar. A changed pattern/flags is not admitted.
_PREFIX = r"(?m)^[ \t]*(?:\$[ \t]+)?(?:mysql|mysqldump|mariadb)[ \t]+[^\r\n;|]*?[ \t]-p"
_FIRST = r"[^\s$'\"`;&|]"
_PATTERN = _PREFIX + r"(?P<value>" + _FIRST + r"[^\s;&|]*)"
# The lookahead is the exact existing first-value constraint. Each complete
# lexical match has exactly one cue on its LF-delimited command line. A cue
# cannot run into the following line. Preserve the greedy command whitespace
# and lazy option-prefix order of the canonical regex.
_CUE = re.compile(_PREFIX + "(?=" + _FIRST + ")")
_VALUE_END = re.compile(r"[\s;&|]")


def verified_applied_spans(text, records, requires_mask):
    """Accept only complete, exact native spans and exact policy decisions.

    The v10 owner already checked the packet digest, family order, bounds and
    rule grammar. No native value is returned as text. Verify each code-point
    coordinate with the cue and maximal value end, including exempt values;
    a missing or incorrect decision cannot silently reduce masking coverage.
    The canonical requires_mask callback is independent of Rust's policy bit.
    """
    if type(records) is not list or len(records) > _MAX_SPANS:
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
        stop = _VALUE_END.search(text, start)
        if end != (len(text) if stop is None else stop.start()):
            return None
        if requires_mask(text, (start, end)) is not applied:
            return None
        if applied:
            spans.append((start, end))
        cursor = end
    if next(cues, None) is not None:
        return None
    return spans
