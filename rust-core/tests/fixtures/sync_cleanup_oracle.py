"""Record production SyncEngine cleanup effects with synthetic SQLite/NotebookLM."""

import asyncio
import json
import random
import tempfile
from pathlib import Path

from ai_memory.notebook import NotebookLMError
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine
from ai_memory.web_docs_publication import enable_web_docs

LEGACY = ("old-first", "old-second", "old-third")
REPLACEMENTS = ("new-primary", "new-secondary")


class FakeNotebook:
    def __init__(self, inventory):
        self.inventory = {item["id"]: dict(item) for item in inventory}
        self.deletions = []

    async def list_sources(self):
        return list(self.inventory.values())

    async def delete(self, source_id):
        self.deletions.append(source_id)
        del self.inventory[source_id]


async def observe(root, case):
    with Store(root / "archive.sqlite") as store:
        connection = store.connection
        store.set_setting("notebook_id", "synthetic")
        if case["links"]:
            enable_web_docs(store, 1)
        with connection:
            connection.execute(
                "INSERT INTO segments(id,state,revision,created_at) VALUES('SEG-001','sealed',2,'synthetic')"
            )
            connection.execute("INSERT INTO source_map VALUES('SEG-001',?,2)", (REPLACEMENTS[0],))
            for i, sid in enumerate(LEGACY, 2):
                segment = f"SEG-{i:03}"
                connection.execute(
                    "INSERT INTO segments(id,state,revision,created_at) VALUES(?,'retired',1,'synthetic')",
                    (segment,),
                )
                connection.execute("INSERT INTO source_map VALUES(?,?,1)", (segment, sid))
            connection.executemany(
                "INSERT INTO registered_sources VALUES(?)", ((sid,) for sid in case["owned"])
            )
            if case["links"]:
                connection.execute(
                    "INSERT INTO google_docs_publications VALUES('SEG-001',2,0,?)",
                    (len(case["links"]),),
                )
                connection.executemany(
                    """INSERT INTO google_docs_parts(segment_id,part,document_id,source_id)
                       VALUES('SEG-001',?,?,?)""",
                    ((n, document, sid) for n, (sid, document) in enumerate(case["links"])),
                )
            cursor = connection.execute(
                """INSERT INTO sync_jobs(segment_id,revision,title,stage,new_source_id,old_source_ids)
                   VALUES('SEG-001',2,'safe.md','cleanup',?,?)""",
                (REPLACEMENTS[0], json.dumps(case["old"])),
            )
        job = connection.execute(
            "SELECT * FROM sync_jobs WHERE id=?", (cursor.lastrowid,)
        ).fetchone()
        provider = FakeNotebook(case["inventory"])
        engine = SyncEngine(
            store,
            SegmentBuilder(store),
            provider,
            root / "outbound",
            docs_client=object() if case["links"] else None,
        )
        reason = None
        try:
            assert await engine._process(job) is True
        except NotebookLMError as error:
            reason = error.code
        remaining = {row[0] for row in connection.execute("SELECT source_id FROM source_map")}
        stage = connection.execute(
            "SELECT stage FROM sync_jobs WHERE id=?", (job["id"],)
        ).fetchone()[0]
        assert stage == ("cleanup" if reason else "done")
        return {
            "reason": reason,
            "deleted": provider.deletions,
            "unmapped": sorted(set(LEGACY) - remaining),
            "stage": stage,
        }


def cases():
    rng = random.Random(719)
    for docs_count in (0, 1, 2):
        for n in range(35):
            replacements = REPLACEMENTS[: max(docs_count, 1)]
            links = [(sid, f"doc-{i}") for i, sid in enumerate(replacements)] if docs_count else []
            inventory = [
                {
                    "id": sid,
                    "ready": True,
                    **(
                        {"drive_document_id": dict(links)[sid]}
                        if links and (n == 0 or rng.choice((True, False)))
                        else {}
                    ),
                }
                for sid in replacements
            ]
            present = [sid for sid in LEGACY if n == 0 or rng.choice((True, False))]
            inventory.extend({"id": sid, "ready": True} for sid in present)
            # Nominal first case forces reverse send order and a repeated ID.
            old = (
                [LEGACY[2], LEGACY[0], LEGACY[2], replacements[0], LEGACY[1]]
                if n == 0
                else rng.choices([*LEGACY, *replacements], k=n % 7)
            )
            owned = [sid for sid in [*LEGACY, *replacements] if n == 0 or rng.choice((True, False))]
            yield {
                "name": f"docs{docs_count}-case{n}",
                "old": old,
                "owned": owned,
                "replacement": replacements,
                "links": links,
                "inventory": inventory,
            }


async def main():
    records = []
    with tempfile.TemporaryDirectory(prefix="memory-cleanup-replay-") as directory:
        for case in cases():
            root = Path(directory) / case["name"]
            root.mkdir()
            records.append([case, await observe(root, case)])
    print(json.dumps(records, separators=(",", ":")))


if __name__ == "__main__":
    asyncio.run(main())
