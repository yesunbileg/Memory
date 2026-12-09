"""Build content-free witnesses for bounded compact outbound passage proofs."""

from .outbound_policy import OUTBOUND_POLICY
from .privacy import snapshot_sha256
from .segments import compact_message_heading, message_heading, outbound_schema

_MAX_SNAPSHOT = 64 * 1024
_MAX_PASSAGE_ROWS = 64


def _positions(haystack, needle):
    first = haystack.find(needle)
    if first < 0:
        return []
    second = haystack.find(needle, first + len(needle))
    return [first] if second < 0 else [first, second]


class PassageArchive:
    """Retain bounded canonical reads only inside the existing trusted parent."""

    def __init__(self, store, index, mapping, digest, *, narrow=False):
        self.digest = digest
        self.snapshot = None
        self.sha = None
        self.rows = []
        self.blocks = {}
        self.revision = mapping["source_revision"]
        headings, messages = index
        limit = _MAX_SNAPSHOT // 2 if narrow else _MAX_SNAPSHOT
        row_limit = _MAX_PASSAGE_ROWS // 2 if narrow else _MAX_PASSAGE_ROWS
        if OUTBOUND_POLICY != 4 or len(messages) > row_limit:
            return
        row = store.connection.execute(
            """SELECT CASE WHEN typeof(snapshot)='blob' AND length(snapshot)<=?
                      THEN snapshot END
               FROM outbound_revisions WHERE segment_id=? AND revision=? AND masking_policy=?""",
            (limit, mapping["segment_id"], self.revision, OUTBOUND_POLICY),
        ).fetchone()
        if not row or row[0] is None or outbound_schema(row[0]) != 2:
            return
        checksum = snapshot_sha256(row[0])
        if checksum != mapping["sha256"]:
            return
        # Canonical fallback owns malformed UTF-8 and all other uncertain cases.
        self.snapshot = row[0].decode("utf-8")
        self.normalized = " " + " ".join(self.snapshot.split()) + " "
        self.sha = digest(checksum, "immutable-snapshot")
        for message in messages:
            heading = message_heading(message)
            if heading in headings:
                self.rows.append((message, digest(heading), " ".join(message["text"].split())))

    def proof(self, passage):
        if self.snapshot is None:
            return None
        quote = " ".join(passage.split())
        quote_hash = self.digest(quote, "passage-quote")
        hits = []
        candidates = []
        if len(quote) >= 24 and len(quote.split()) >= 4:
            hits = [
                (start, self.digest(self.normalized[start : start + len(quote)], "passage-quote"))
                for start in _positions(self.normalized, quote)
            ]
        if len(hits) == 1:
            for message, heading, raw in self.rows:
                if quote not in raw:
                    continue
                mid = message["id"]
                if mid not in self.blocks:
                    text = message["text"]
                    compact = compact_message_heading(message, message["platform"])
                    self.blocks[mid] = (" ".join(text.split()), f"\n{compact}\n\n{text}\n")
                normalized_body, block = self.blocks[mid]
                start = normalized_body.find(quote)
                if start < 0:
                    continue
                spans = []
                for block_start in _positions(self.snapshot, block):
                    end = block_start + len(block)
                    tail = self.snapshot[end:]
                    boundary = (
                        "section"
                        if tail.startswith("\n##")
                        else "end"
                        if not tail.strip()
                        else "none"
                    )
                    spans.append((block_start, end, boundary))
                if spans:
                    candidates.append(
                        (
                            heading,
                            len(normalized_body),
                            start,
                            self.digest(
                                normalized_body[start : start + len(quote)], "passage-quote"
                            ),
                            spans,
                        )
                    )
        # Preserve the exact list of candidates the child can promote; it
        # independently checks first-match order, uniqueness and boundaries.
        allowed = [
            heading
            for heading, _, _, _, spans in candidates
            if len(spans) == 1 and spans[0][2] != "none"
        ]
        return (
            {
                "snapshot": self.sha,
                "quote": quote_hash,
                "length": len(quote),
                "words": len(quote.split()),
                "normalized_length": len(self.normalized),
                "snapshot_length": len(self.snapshot),
                "matches": hits,
                "candidates": candidates,
            },
            allowed,
        )
