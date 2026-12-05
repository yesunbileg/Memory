"""Regenerate the checked-in synthetic fixture using the actual Python Store."""

import copy
import json
from pathlib import Path
from tempfile import TemporaryDirectory

from ai_memory.cli import execute, parser
from ai_memory.store import Store


def main():
    updated = "2026-02-01T13:15:00+02:00"
    primary = {
        "platform": "chatgpt",
        "external_id": "synthetic-thread-1",
        "account": "synthetic-local",
        "title": "Synthetic Монгол title",
        "project": "Synthetic project",
        "created_at": "2026-01-01T01:00:00Z",
        "updated_at": updated,
        "source_url": "https://example.invalid/synthetic/1",
        "models": ["Synthetic model", "Синтетик model"],
        "messages": [
            {
                "native_id": "synthetic-user",
                "sequence": 1,
                "role": "user",
                "text": 'Synthetic raw \n "quoted" <>& \x00 unicode Хөвсгөл',
                "timestamp": "2026-01-01T01:01:00Z",
                "updated_at": updated,
            },
            {
                "native_id": "synthetic-assistant",
                "sequence": 2,
                "role": "assistant",
                "kind": "thinking_summary",
                "text": "Synthetic assistant visible summary",
                "timestamp": "2026-01-01T01:02:00Z",
                "model": "Synthetic model",
            },
        ],
    }
    with (
        TemporaryDirectory(prefix="memory-show-python-oracle-") as temp,
        Store(Path(temp) / "synthetic.sqlite") as store,
    ):
        first = store.ingest(primary)
        for label in ("synthetic alternate B", "synthetic alternate A"):
            alternate = copy.deepcopy(primary)
            alternate["title"] = label
            alternate["messages"][0]["text"] = label
            assert store.ingest(alternate) == first
        other = store.ingest(
            {
                "platform": "opencode",
                "external_id": "synthetic-empty",
                "account": "synthetic-local",
                "models": [],
                "messages": [],
            }
        )
        db = store.connection
        db.execute("ALTER TABLE conversations ADD COLUMN synthetic_annotation TEXT")
        db.execute("ALTER TABLE messages ADD COLUMN synthetic_rank INTEGER")
        db.execute(
            "UPDATE conversations SET synthetic_annotation=? WHERE id=?",
            ("Synthetic extra v3 column", first),
        )
        db.execute(
            "UPDATE messages SET synthetic_rank=? WHERE conversation_id=? AND sequence=1",
            (9_007_199_254_740_993, first),
        )
        db.execute(
            "INSERT INTO checkpoints VALUES (?,?)",
            ("unrelated:snapshot", json.dumps({"note": "synthetic, never projected"})),
        )
        db.commit()
        expected = {cid: store.get_conversation(cid) for cid in (first, other)}
        for cid, show in expected.items():
            assert execute(parser().parse_args(["--db", str(store.path), "show", cid])) == show
        assert len(expected[first]["snapshot_conflicts"]) == 2
        assert "snapshot_conflicts" not in expected[other]
        content = {
            "first": first,
            "other": other,
            "tables": {
                name: [dict(row) for row in db.execute(f"SELECT * FROM {name} ORDER BY 1")]
                for name in ("conversations", "messages", "checkpoints")
            },
            "expected": expected,
        }
    output = Path(__file__).with_name("live_show_python_oracle.json")
    output.write_text(json.dumps(content, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()
