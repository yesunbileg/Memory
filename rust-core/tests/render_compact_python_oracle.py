"""Print deterministic synthetic fixture; run: PYTHONPATH=src python <this file>."""

import hashlib
import json
import tempfile
from datetime import datetime
from pathlib import Path
from unittest.mock import patch
from zoneinfo import ZoneInfo

from ai_memory import privacy, segments
from ai_memory.revisions import receipt_marker
from ai_memory.segments import SegmentBuilder, message_heading
from ai_memory.store import Store

FIXTURES = (
    ("chatgpt", "user", "text", "2026-01-31T17:59:00Z", "Сайн байна уу? 🙂\r\nHello"),
    ("claude", "assistant", "progress", "2026-02-01T00:33:30+05:30", "Progress 🙂\r\npassword = 'fixture-only-далд'\r\nnotes"),
    ("gemini", "assistant", "thinking_summary", "2015-07-01T15:00:00Z", "Historical timezone"),
    ("codex", "assistant", "text", None, "No timestamp available"),
    ("opencode", "assistant", "text", "2026-02-01T03:04:00", "Local time without an offset"),
    ("fixture", "assistant", "text", None, "Tabs\t CRLF\r\n NEL\x85 LS\u2028 ZWSP\u200b 🙂"),
)


def mask_trace(text):
    """Record the real Python oracle's inputs and decisions, not a second classifier."""
    spans = []
    checks = []
    apply_spans = privacy._mask_spans
    find_sensitive = segments.find_sensitive

    def capture_spans(raw, pairs):
        assert raw == text
        spans.extend(pairs)
        return apply_spans(raw, pairs)

    def capture_check(candidate):
        result = find_sensitive(candidate)
        checks.append([hashlib.sha256(candidate.encode()).hexdigest(), bool(result)])
        return result

    with patch.object(privacy, "_mask_spans", capture_spans), patch.object(
        segments, "find_sensitive", capture_check
    ):
        masked = segments.mask_for_upload(text)
    return {"input": text, "spans": spans, "checks": checks, "masked": masked}


def local_minute(stamp):
    if stamp:
        date = datetime.fromisoformat(stamp.replace("Z", "+00:00"))
        if date.tzinfo is not None:
            date = date.astimezone(ZoneInfo("Asia/Ulaanbaatar"))
            return [date.month, date.day, date.hour, date.minute]
    return None


with tempfile.TemporaryDirectory() as directory, Store(Path(directory) / "archive.sqlite") as owner:
    owner.set_setting("receipt_key", "ab" * 32)
    for i, (platform, role, kind, timestamp, text) in enumerate(FIXTURES, start=1):
        owner.ingest(
            {
                "platform": platform,
                "account": "synthetic",
                "external_id": f"fixture-{i}",
                "title": f'Нэр {i} "🙂"\t\b\f\x00 password="fixture-title-{i}"',
                "models": ["fixture", "password = 'fixture-model-утга'"],
                "messages": [
                    {
                        "native_id": "m",
                        "sequence": 1,
                        "role": role,
                        "kind": kind,
                        "timestamp": timestamp,
                        "text": text,
                    }
                ],
            }
        )
    builder = SegmentBuilder(owner)
    segment_id = builder.build()[0]["id"]
    messages = []
    metadata = {}
    for row in owner.connection.execute(
        """SELECT m.* FROM segment_messages sm JOIN messages m ON m.id=sm.message_id
           WHERE sm.segment_id=? ORDER BY sm.position""",
        (segment_id,),
    ):
        c = metadata.setdefault(
            row["conversation_id"], owner.conversation_metadata(row["conversation_id"])
        )
        messages.append(
            {
                "conversation_id": c["id"],
                "role": row["role"],
                "kind": row["kind"],
                "sequence": row["sequence"],
                "clock": local_minute(row["timestamp"]),
                "legacy_heading": message_heading(row),
                "body": mask_trace(row["text"]),
            }
        )
    snapshots = {}
    for schema in (1, 2):
        rendered = builder.render_outbound(segment_id, schema=schema)
        snapshots[str(schema)] = {
            "markdown": rendered,
            "sha256": hashlib.sha256(rendered.encode()).hexdigest(),
        }
    revision = owner.connection.execute(
        "SELECT revision FROM segments WHERE id=?", (segment_id,)
    ).fetchone()[0]
    print(
        json.dumps(
            {
                "segment_id": segment_id,
                "receipt": receipt_marker(owner, segment_id, revision),
                "metadata": [
                    {
                        k: (
                            mask_trace(row[k]) if k == "title"
                            else [mask_trace(model) for model in row[k]] if k == "models"
                            else row[k]
                        )
                        for k in ("id", "platform", "title", "models", "created_at", "updated_at")
                    }
                    for row in metadata.values()
                ],
                "messages": messages,
                "snapshots": snapshots,
            },
            ensure_ascii=False,
            indent=2,
        )
    )
