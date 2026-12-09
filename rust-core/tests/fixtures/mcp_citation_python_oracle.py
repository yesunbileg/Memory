"""Regenerate with PYTHONPATH=src python rust-core/tests/fixtures/mcp_citation_python_oracle.py.

The real Python MCP server uses an injected fake provider. The default emits
the checked-in oracle via in-memory SDK transport; --stdio-parity exercises a
subset through the SDK's actual subprocess client on a temporary archive.
"""

import asyncio
import hashlib
import json
import os
import sys
import tempfile
from contextlib import asynccontextmanager
from pathlib import Path

from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client
from mcp.shared.memory import create_connected_server_and_client_session

from ai_memory.gateway import create_server, stdio_main
from ai_memory.outbound_policy import OUTBOUND_POLICY
from ai_memory.publication import allowed_sources
from ai_memory.revisions import receipt_marker
from ai_memory.segments import (
    SegmentBuilder,
    compact_message_heading,
    mask_for_upload,
    message_heading,
)
from ai_memory.store import Store

PASSAGE = "Generated words for an isolated test fixture only."
SECRET_PASSAGE = (
    "A generated passphrase fixture uses DB_PASSWORD=test-value to check the masked match."
)


def fixture_body(mode, index):
    if index == 0:
        return SECRET_PASSAGE if mode in ("passage_masked", "passage_unmasked") else PASSAGE
    return PASSAGE if mode == "passage_repeated" else "A separate generated paragraph."


def item(sequence, text):
    return {
        "native_id": str(sequence),
        "sequence": sequence,
        "role": "user" if sequence == 1 else "assistant",
        "text": text,
        "timestamp": f"2026-01-01T00:0{sequence}:00Z",
    }


def historical_render(store, segment, revision, rendered):
    """Construct historical synthetic bytes, not a fresh publication approval."""
    current = receipt_marker(store, segment, revision, policy=OUTBOUND_POLICY)
    historical = receipt_marker(store, segment, revision, policy=3)
    assert OUTBOUND_POLICY == 4
    return (
        rendered.replace("\nmasking_policy: 4\n", "\nmasking_policy: 3\n", 1)
        .replace(current, historical, 1)
        .replace(SECRET_PASSAGE, mask_for_upload(SECRET_PASSAGE))
    )


def save_fixture(store, segment, revision, outbound, historical):
    if historical:
        # Retained history cannot be approved anew via save_outbound(policy=3).
        store.connection.execute(
            "INSERT INTO outbound_revisions VALUES(?,?,?,?,?)",
            (segment, revision, 3, hashlib.sha256(outbound).hexdigest(), outbound),
        )
    else:
        store.save_outbound(segment, revision, outbound)


def seed(path, mode, *, historical=False):
    with Store(path) as store:
        store.set_setting("receipt_key", "35" * 32)
        store.set_setting("notebook_id", "fixture-only")
        ids = [
            store.ingest(
                {
                    "platform": "chatgpt",
                    "account": "generated-fixture",
                    "title": f"Synthetic case {i}",
                    "external_id": f"fixture-{i}",
                    "messages": [
                        item(
                            1,
                            fixture_body(mode, i),
                        ),
                        item(2, "Second artificial message."),
                    ],
                }
            )
            for i in range(2)
        ]
        db = store.connection
        proof = []
        quoted = []
        db.execute(
            "INSERT INTO segments(id,state,created_at) VALUES ('SEG-001','open','2026-01-01')"
        )
        for cid in ids:
            for row in db.execute(
                "SELECT * FROM messages WHERE conversation_id=? ORDER BY sequence", (cid,)
            ):
                pos = len(proof)
                db.execute("INSERT INTO segment_messages VALUES('SEG-001',?,?)", (row["id"], pos))
                proof.append(
                    {
                        "heading": message_heading(row),
                        "conversation_id": cid,
                        "message_id": row["id"],
                        "position": pos,
                    }
                )
        if mode in ("spoof", "passage_spoof"):
            quoted.append(proof[0]["heading"])
            db.execute(
                "UPDATE messages SET text=? WHERE id=?",
                ("Artificial quoted heading:\n" + quoted[0], proof[-1]["message_id"]),
            )
        builder = SegmentBuilder(store)
        builder._refresh("SEG-001")
        revision = db.execute("SELECT revision FROM segments WHERE id='SEG-001'").fetchone()[0]
        db.execute("INSERT INTO source_map VALUES ('SEG-001','fixture-source',?)", (revision,))
        schema = 1 if mode in ("passage_legacy", "passage_legacy_cut") else 2
        rendered = builder.render_outbound("SEG-001", schema=schema)
        if historical:
            rendered = historical_render(store, "SEG-001", revision, rendered)
        if mode == "passage_boundary":
            rendered = rendered.replace(PASSAGE + "\n", PASSAGE + "\nNot a block boundary.\n", 1)
        if mode == "passage_legacy_cut":
            rendered = rendered.replace(PASSAGE + "\n\n---", PASSAGE + "\n\nNot a separator.", 1)
        outbound = rendered.encode()
        if mode == "passage_invalid_utf8":
            outbound += b"\xff"
        save_fixture(store, "SEG-001", revision, outbound, historical)
        if mode == "passage_bad_hash":
            outbound += b"\nExtra bytes after immutable storage."
            db.execute(
                "UPDATE outbound_revisions SET snapshot=? WHERE segment_id='SEG-001'",
                (outbound,),
            )
        store.attest_source("fixture-source", "SEG-001", revision)
        if mode == "unreferenced_lost":
            db.execute("UPDATE segments SET state='sealed' WHERE id='SEG-001'")
            db.execute(
                "INSERT INTO segments(id,state,created_at) VALUES ('SEG-002','open','2026-01-01')"
            )
            builder._refresh("SEG-002")
            revision = db.execute("SELECT revision FROM segments WHERE id='SEG-002'").fetchone()[0]
            db.execute("INSERT INTO source_map VALUES ('SEG-002','fixture-unused',?)", (revision,))
            rendered = builder.render_outbound("SEG-002")
            if historical:
                rendered = historical_render(store, "SEG-002", revision, rendered)
            save_fixture(store, "SEG-002", revision, rendered.encode(), historical)
            store.attest_source("fixture-unused", "SEG-002", revision)
        db.commit()
        bundle = {"rows": proof, "quoted_headings": quoted}
        if mode.startswith("passage_"):
            bundle["outbound"] = {"revision": revision, "hex": outbound.hex()}
            for record in proof:
                row = db.execute(
                    "SELECT m.*,c.platform FROM messages m JOIN conversations c ON c.id=m.conversation_id WHERE m.id=?",
                    (record["message_id"],),
                ).fetchone()
                record["passage"] = {
                    "candidate_body": " ".join(row["text"].split()),
                    "masked_body": mask_for_upload(row["text"]),
                    "compact_heading": mask_for_upload(
                        compact_message_heading(row, row["platform"])
                    ),
                }
        return bundle, allowed_sources(store)


class FakeProvider:
    def __init__(self, path, payload, mode):
        self.path = path
        self.payload = payload
        self.mode = mode
        self.called = False

    async def list_sources(self):
        expected = ["fixture-source"]
        if self.mode == "unreferenced_lost":
            expected.append("fixture-unused")
        return [{"id": name, "ready": True} for name in expected]

    async def ask(self, question, source_ids):
        expected = [item["id"] for item in await self.list_sources()]
        assert question == "Generated test input?" and source_ids == expected
        self.called = True
        with Store(self.path, existing=True) as store:
            db = store.connection
            if self.mode == "lost":
                db.execute("UPDATE source_receipts SET remote_state='unready'")
            elif self.mode == "unreferenced_lost":
                db.execute(
                    "UPDATE source_receipts SET remote_state='unready' WHERE source_id='fixture-unused'"
                )
            elif self.mode == "stale":
                db.execute("UPDATE segments SET revision=revision+1")
            elif self.mode == "hash":
                db.execute("UPDATE source_receipts SET sha256=?", ("ed" * 32,))
                db.execute("UPDATE outbound_revisions SET sha256=?", ("ed" * 32,))
            db.commit()
        return self.payload

    async def close(self):
        pass


@asynccontextmanager
async def _client(path, adapter, *, stdio, native_body=False):
    if not stdio:
        async with create_connected_server_and_client_session(
            create_server(path, adapter=adapter)
        ) as client:
            yield client
        assert adapter.called
        return

    scenario = path.with_suffix(".synthetic-provider.json")
    scenario.write_text(json.dumps([adapter.mode, adapter.payload]), encoding="utf-8")
    params = StdioServerParameters(
        command=sys.executable,
        args=[
            str(Path(__file__).resolve()),
            "--serve-synthetic-body" if native_body else "--serve-synthetic",
            str(path),
            str(scenario),
        ],
        env={"PYTHONPATH": os.environ["PYTHONPATH"]},
    )
    async with asyncio.timeout(15), stdio_client(params) as streams:
        async with ClientSession(*streams) as client:
            await client.initialize()
            yield client
        assert path.with_suffix(".synthetic-provider-called").is_file()


class _StdioFakeProvider(FakeProvider):
    async def ask(self, question, source_ids):
        response = await super().ask(question, source_ids)
        self.path.with_suffix(".synthetic-provider-called").touch()
        return response


_STDIO_CASES = {
    "grouped_exact_order_and_crlf",
    "stale_source_only",
    "unreferenced_source_lost_during_ask",
    "source_hash_changed_during_ask",
    "foreign_citation_poison",
    "compact_exact_passage_with_python_whitespace",
    "immutable_snapshot_checksum_mismatch",
}


async def generate(*, stdio=False, body_suite=False, native_body=False):
    scenarios = {
        "grouped_exact_order_and_crlf": ("normal", 0),
        "spoofed_header_withheld": ("spoof", 1),
        "stale_source_only": ("stale", 2),
        "source_lost_during_ask": ("lost", 2),
        "unreferenced_source_lost_during_ask": ("unreferenced_lost", 2),
        "source_hash_changed_during_ask": ("hash", 2),
        "foreign_citation_poison": ("normal", 3),
        "invalid_boolean_citation_number": ("normal", 4),
        "invalid_float_citation_number": ("normal", 5),
        "empty_after_python_whitespace": ("normal", 6),
        "uncited_response": ("normal", 7),
        "malformed_reference_overrides_blank_answer": ("normal", 8),
        "ordinary_source_only_and_null_defaults": ("normal", 9),
        "non_object_provider_payload": ("normal", 10),
        "compact_exact_passage_with_python_whitespace": ("passage_compact", 11),
        "legacy_exact_passage": ("passage_legacy", 11),
        "masked_compact_exact_passage": ("passage_masked", 11),
        "unmasked_secret_not_present_in_snapshot": ("passage_unmasked", 11),
        "ambiguous_repeated_passage": ("passage_repeated", 11),
        "compact_block_bad_boundary": ("passage_boundary", 11),
        "legacy_missing_separator": ("passage_legacy_cut", 11),
        "passage_under_quoted_heading": ("passage_spoof", 11),
        "immutable_snapshot_checksum_mismatch": ("passage_bad_hash", 11),
        "immutable_snapshot_hash_matches_invalid_utf8": ("passage_invalid_utf8", 11),
    }
    if body_suite:
        scenarios["compact_mixed_heading_and_body"] = ("passage_compact", 12)
    output = []
    with tempfile.TemporaryDirectory() as tmp:
        for name, (mode, choice) in scenarios.items():
            if body_suite:
                if not mode.startswith("passage_"):
                    continue
            elif stdio and name not in _STDIO_CASES:
                continue
            path = Path(tmp) / f"{name}.sqlite"
            # The checked-in oracle is immutable historical policy-3 evidence.
            # New raw policy-4 citations are independently exercised by pytest.
            proof, frozen = seed(path, mode, historical=True)
            lines = [row["heading"] for row in proof["rows"]]

            def ref(cited=None, number=None):
                return {
                    "source_id": "fixture-source",
                    "cited_text": cited,
                    "citation_number": number,
                }

            answer = "Synthetic provider result [1]"
            quote = {
                "passage_compact": PASSAGE.replace(" for ", "\u001cfor\t"),
                "passage_masked": mask_for_upload(SECRET_PASSAGE),
                "passage_unmasked": SECRET_PASSAGE,
            }.get(mode, PASSAGE)
            candidates = [
                {
                    "answer": answer,
                    "references": [
                        ref(
                            "\r\n".join(lines[::-1] + lines[:1])
                            + "\u0085"
                            + lines[0]
                            + "\u2028"
                            + lines[1],
                            1,
                        )
                    ],
                },
                {"answer": answer, "references": [ref(lines[0], 2)]},
                {"answer": answer, "references": [ref(lines[1], 3)]},
                {"answer": answer, "references": [ref(lines[1]), {"source_id": "foreign"}]},
                {"answer": answer, "references": [ref(lines[1], True)]},
                {"answer": answer, "references": [ref(lines[1], 1.0)]},
                {"answer": "\u001c\u001f\u0085\u2003", "references": [ref(lines[0])]},
                {"answer": answer, "references": []},
                {"answer": "", "references": [ref(42)]},
                {"answer": answer, "references": [{"source_id": "fixture-source"}, ref("short")]},
                ["fake provider sent an array"],
                {
                    "answer": answer,
                    "references": [ref(quote)],
                },
                {
                    "answer": answer,
                    "references": [ref(lines[0]), ref(quote)],
                },
            ]
            adapter = FakeProvider(path, candidates[choice], mode)
            async with _client(path, adapter, stdio=stdio, native_body=native_body) as client:
                actual = await client.call_tool("memory_ask", {"question": "Generated test input?"})
                expected = actual.structuredContent
                assert expected == json.loads(actual.content[0].text)
                assert actual.isError == ("error" in expected)
            with Store(path, existing=True) as store:
                current = allowed_sources(store)
            output.append(
                {
                    "name": name,
                    "frozen": frozen,
                    "current": current,
                    "segments": {"SEG-001": proof},
                    "provider": candidates[choice],
                    "sync_status": expected["sync_status"],
                    "expected": expected,
                }
            )
            if mode in ("passage_compact", "passage_legacy"):
                assert expected["sources"][0]["message_ids"] == [proof["rows"][0]["message_id"]]
            elif mode in ("unreferenced_lost", "hash"):
                assert expected["error"]["code"] == "unverified_sources"
                assert set(expected) == {"error", "sync_status"}
            elif mode == "passage_invalid_utf8":
                assert expected["error"]["code"] == "notebooklm_error"
            elif mode.startswith("passage_"):
                assert "message_ids" not in expected["sources"][0], name
    return output


if __name__ == "__main__":
    if sys.argv[1:2] in (["--serve-synthetic"], ["--serve-synthetic-body"]):
        path, scenario = map(Path, sys.argv[2:])
        mode, payload = json.loads(scenario.read_text(encoding="utf-8"))
        asyncio.run(
            stdio_main(
                path,
                adapter=_StdioFakeProvider(path, payload, mode),
                native_body_proof=sys.argv[1] == "--serve-synthetic-body",
                native_citation_worker=False,  # explicit wire oracle for the one-shot decoder
            )
        )
    else:
        body = any(flag in sys.argv for flag in ("--body-stdio-oracle", "--body-stdio-parity"))
        print(
            json.dumps(
                asyncio.run(
                    generate(
                        stdio=body or "--stdio-parity" in sys.argv,
                        body_suite=body,
                        native_body="--body-stdio-parity" in sys.argv,
                    )
                ),
                indent=2,
                ensure_ascii=False,
            )
        )
