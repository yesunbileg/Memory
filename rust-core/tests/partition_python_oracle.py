"""Regenerate the synthetic partition fixture: PYTHONPATH=src python <this file>."""

import json
import tempfile
from pathlib import Path

from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store

CASES = [
    (
        "backfilled_slots",
        [5, 7, 3],
        [(1, 2, 2), (2, 1, 1), (1, 1, 2), (3, 1, 2), (1, 3, 4), (2, 2, 1)],
    ),
    ("full_budget_deferred_tail", [3, 4, 2], [(1, 1, 3), (2, 1, 3), (1, 2, 3)]),
]


def case(name, limits, inputs):
    with (
        tempfile.TemporaryDirectory() as directory,
        Store(Path(directory) / "archive.sqlite") as owner,
    ):
        models = {}
        expected_sequences = {}
        for i, (chat, sequence, words) in enumerate(inputs):
            body = f"[fixture-{i}]" + (
                "\r\nСайн\u2003уу" if words == 3 else "\u2003demo" * (words - 1)
            )
            key = owner.ingest(
                {
                    "platform": "codex",
                    "account": "synthetic",
                    "external_id": f"fixture-{chat}",
                    "title": "Synthetic",
                    "messages": [
                        {
                            "native_id": f"message-{i}",
                            "role": "user",
                            "kind": "text",
                            "sequence": sequence,
                            "text": body,
                        }
                    ],
                }
            )
            models[key] = chat
            expected_sequences[f"message-{i}"] = sequence
        # Explicitly reproduce the valid state of a legacy out-of-order
        # archive, regardless of any ingest-time sequence repair.
        db = owner.connection
        with db:
            db.execute("UPDATE messages SET sequence=sequence+100")
            db.executemany(
                "UPDATE messages SET sequence=? WHERE native_id=?",
                [(sequence, native_id) for native_id, sequence in expected_sequences.items()],
            )
        rows = db.execute("SELECT rowid,* FROM messages ORDER BY rowid").fetchall()
        rows_by_id = {row["id"]: i for i, row in enumerate(rows)}
        builder = SegmentBuilder(owner, *limits)
        builder.build()
        result = []
        for segment in db.execute("SELECT * FROM segments ORDER BY rowid").fetchall():
            sid = segment["id"]
            positions = [
                rows_by_id[row[0]]
                for row in db.execute(
                    "SELECT message_id FROM segment_messages WHERE segment_id=? ORDER BY position",
                    (sid,),
                )
            ]
            rendered = builder.render_outbound(sid, schema=2)
            result.append(
                {
                    "membership": positions,
                    "render_order": sorted(
                        positions, key=lambda i: rendered.index(f"[fixture-{i}]")
                    ),
                    "words": segment["word_count"],
                    "sealed": segment["state"] == "sealed",
                }
            )
        return {
            "name": name,
            "limits": limits,
            "inputs": [
                [r["rowid"], models[r["conversation_id"]], r["sequence"], len(r["text"].split())]
                for r in rows
            ],
            "parts": result,
            "deferred": list(range(sum(len(item["membership"]) for item in result), len(rows))),
        }


print(json.dumps([case(*data) for data in CASES], indent=2))
