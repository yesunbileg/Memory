"""Independent complete pgpass coverage for the policy-3 applied batch."""

import re

MASKING_POLICY = 3
_MAX_SPANS = 10_000
_PREFIX = r"(?m)^[\w.-]+:\d{2,5}:[\w.-]+:[\w.-]+:"
_PATTERN = _PREFIX + r"(?P<value>[^\s]+)$"
# The original grammar has LF-only line anchors and no whitespace in the
# value. This independent prefix witness reaches precisely the beginning of
# each complete lexical value. It deliberately rejects CRLF, empty values,
# invalid Unicode word/decimal fields, and trailing whitespace just as the
# pinned pattern does. Colons in the final field remain part of the value.
_CUE = re.compile(_PREFIX + r"(?=[^\s]+$)")


def verified_applied_spans(text, records, requires_mask):
    """Certify all native ranges and decisions against the unchanged policy.

    The parent has verified the v10 input digest, family order and grammar.
    An empty result is valid only when the independent witness is exhausted.
    Neither Rust's Unicode tables nor a native negative alone can suppress a
    canonical match. Unsupported or incomplete receipts take the legacy path.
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
        newline = text.find("\n", start)
        if end != (len(text) if newline < 0 else newline):
            return None
        if requires_mask(text, (start, end)) is not applied:
            return None
        if applied:
            spans.append((start, end))
        cursor = end
    if next(cues, None) is not None:
        return None
    return spans
