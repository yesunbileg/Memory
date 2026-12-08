"""Preview raw outbound segments using a private local copy of the archive."""

import tempfile
from pathlib import Path

from .diagnostics import PublicInputError
from .outbound_policy import OUTBOUND_POLICY
from .privacy import snapshot_sha256


def preview(store, key):
    """Build the same unfiltered output as sync without mutating the live archive."""
    from .segments import SegmentBuilder
    from .store import Store

    if not store.connection.execute("SELECT 1 FROM conversations WHERE id=?", (key,)).fetchone():
        raise PublicInputError("Conversation does not exist")
    with (
        tempfile.TemporaryDirectory(prefix="ai-memory-preview-") as temp,
        Store(Path(temp) / "preview.sqlite") as sim,
    ):
        store.connection.backup(sim.connection)
        builder = SegmentBuilder(sim)
        builder.build()
        segments = []
        for row in sim.connection.execute(
            """SELECT DISTINCT s.id,s.revision FROM segments s
            JOIN segment_messages sm ON sm.segment_id=s.id JOIN messages m ON m.id=sm.message_id
            WHERE s.state!='retired' AND m.conversation_id=? ORDER BY s.id""",
            (key,),
        ):
            text = builder.render_outbound(row["id"])
            segments.append(
                {
                    "segment_id": row["id"],
                    "revision": row["revision"],
                    "masking_policy": OUTBOUND_POLICY,
                    "sha256": snapshot_sha256(text),
                    "text": text,
                    "blocked": False,
                }
            )
    return {
        "conversation_id": key,
        "segments": segments,
        "note": "Local only. An edit or a new import can change these bytes.",
    }
