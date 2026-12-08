"""Regenerate the ordinary Markdown append fixture from the real Python builder."""

import argparse
import json
import re
import tempfile
from pathlib import Path

from ai_memory.segments import SegmentBuilder, SourceBudgetError
from ai_memory.store import Store

OUTPUT = Path(__file__).parent / "fixtures" / "partition_append_python_oracle.json"
HEADING = re.compile(r"^### ([A-Z]{2}-[A-F0-9]{16}) · (\d+) · ", re.MULTILINE)
CASES = [
    (
        "backfill_keeps_old_slots_and_creates_fresh_part",
        (8, 10, 3),
        3,
        [(1, 3, 2), (2, 1, 1), (1, 2, 2), (1, 1, 1), (2, 2, 2), (3, 1, 2)],
    ),
    (
        "budget_exhausted_seals_existing_without_an_assignment",
        (3, 5, 2),
        2,
        [(1, 1, 3), (2, 1, 3), (3, 1, 2)],
    ),
    (
        "capacity_defers_only_the_tail_after_an_existing_append",
        (6, 8, 2),
        2,
        [(1, 1, 6), (2, 3, 4), (2, 2, 2), (2, 1, 1)],
    ),
    (
        "zero_word_open_accepts_one_over_target_body",
        (3, 6, 3),
        1,
        [(1, 2, 0), (1, 1, 4), (2, 1, 1), (3, 1, 3)],
    ),
    (
        "zero_pending_keeps_the_existing_open",
        (4, 6, 3),
        2,
        [(1, 1, 3), (2, 1, 2)],
    ),
    (
        "fresh_slot_after_old_seal_can_be_sealed_on_exhaustion",
        (3, 6, 3),
        1,
        [(1, 1, 3), (2, 1, 3), (2, 2, 3), (1, 2, 2)],
    ),
]


def case(name, limits, seeds, input_rows):
    with (
        tempfile.TemporaryDirectory() as directory,
        Store(Path(directory) / "archive.sqlite") as owner,
    ):
        conversations = {}
        native_sequences = {}
        for index, (chat, sequence, words) in enumerate(input_rows):
            body = (
                "\r\n\t\u2003\u001c"
                if not words
                else f"fixture-{index}\u200b" + "\r\n\u2003\u001c\u0085\vМонгол" * (words - 1)
            )
            native = f"message-{index}"
            identity = owner.ingest(
                {
                    "platform": "codex",
                    "account": "synthetic",
                    "external_id": f"chat-{chat}",
                    "title": "Synthetic partition fixture",
                    "messages": [
                        {
                            "native_id": native,
                            "sequence": sequence,
                            "role": "user",
                            "kind": "text",
                            "text": body,
                        }
                    ],
                }
            )
            native_sequences[native] = sequence
            conversations[identity] = chat
        db = owner.connection
        # Exercise a historically valid out-of-arrival-order archive, independent
        # of the current ingester's sequence normalization.
        with db:
            db.execute("UPDATE messages SET sequence=sequence+100")
            db.executemany(
                "UPDATE messages SET sequence=? WHERE native_id=?",
                [(sequence, native) for native, sequence in native_sequences.items()],
            )
        rows = db.execute("SELECT rowid,* FROM messages ORDER BY rowid").fetchall()
        index_by_id = {row["id"]: index for index, row in enumerate(rows)}
        by_heading = {(row["conversation_id"], row["sequence"]): i for i, row in enumerate(rows)}
        builder = SegmentBuilder(owner, *limits)
        for row in rows[:seeds]:
            builder._build(only_message_id=row["id"])

        def membership(sid):
            return [
                index_by_id[row[0]]
                for row in db.execute(
                    "SELECT message_id FROM segment_messages WHERE segment_id=? ORDER BY position",
                    (sid,),
                )
            ]

        active = db.execute(
            "SELECT id,state,content_hash FROM segments WHERE state!='retired' ORDER BY id"
        ).fetchall()
        assert all(row["content_hash"] for row in active)
        (previous,) = (row["id"] for row in active if row["state"] == "open")
        existing = membership(previous)
        pending = list(range(seeds, len(rows)))
        old_ids = {row["id"] for row in active}
        existing_slot = {index: index_in_open for index_in_open, index in enumerate(existing)}
        pending_slot = {index: index_in_pending for index_in_pending, index in enumerate(pending)}
        budget_error = False
        try:
            builder.build()
        except SourceBudgetError:
            budget_error = True
        parts = []
        assigned = set()
        for seg in db.execute("SELECT * FROM segments ORDER BY rowid"):
            sid = seg["id"]
            if sid in old_ids and sid != previous:
                continue
            members = membership(sid)
            assigned.update(members)
            render_order = [
                by_heading[(chat, int(sequence))]
                for chat, sequence in HEADING.findall(builder.render(sid))
            ]
            assert sorted(render_order) == sorted(members)
            base = {"words": seg["word_count"], "sealed": seg["state"] == "sealed"}
            if sid == previous:
                assert members[: len(existing)] == existing
                continued = base | {
                    "append": [pending_slot[i] for i in members[len(existing) :]],
                    "render_order": [
                        ["existing", existing_slot[i]]
                        if i in existing_slot
                        else ["pending", pending_slot[i]]
                        for i in render_order
                    ],
                }
            else:
                parts.append(
                    base
                    | {
                        "membership": [pending_slot[i] for i in members],
                        "render_order": [pending_slot[i] for i in render_order],
                    }
                )

        def row_spec(i):
            row = rows[i]
            return [
                row["rowid"],
                conversations[row["conversation_id"]],
                row["sequence"],
                len(row["text"].split()),
                row["text"],
            ]

        deferred = [pending_slot[i] for i in pending if i not in assigned]
        return {
            "name": name,
            "limits": limits,
            "active": len(active),
            "existing": [row_spec(i) for i in existing],
            "pending": [row_spec(i) for i in pending],
            "result": {
                "continued": continued,
                "fresh": parts,
                "deferred": deferred,
                "budget_exhausted": bool(deferred),
                "budget_error_after_zero_assignments": budget_error,
            },
        }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true")
    args = parser.parse_args()
    expected = json.dumps([case(*fixture) for fixture in CASES], indent=2) + "\n"
    if args.check:
        if OUTPUT.read_text(encoding="utf-8") != expected:
            parser.error("The checked-in fixture differs from the real Python builder")
    else:
        OUTPUT.write_text(expected, encoding="utf-8")


if __name__ == "__main__":
    main()
