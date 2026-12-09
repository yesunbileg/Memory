"""Real MCP protocol over SDK memory streams, with simulated remote answers."""

import json
import sys
from pathlib import Path

import ai_memory


class SimulatedNotebook:
    def __init__(self, references=None):
        self.references = (
            [{"source_id": "owned-source", "citation_number": 1, "cited_text": "Which project?"}]
            if references is None
            else references
        )
        self.queries = []

    async def list_sources(self):
        return [
            {"id": "owned-source", "title": "archive.md", "ready": True},
            {"id": "unrelated-source", "title": "private.md", "ready": True},
        ]

    async def ask(self, question, source_ids=None):
        self.queries.append((question, source_ids))
        return {"answer": "NotebookLM answer [1]", "references": self.references}

    async def close(self):
        pass


def decode(result):
    payload = result.structuredContent
    assert isinstance(payload, dict)
    assert result.isError == ("error" in payload)
    assert json.loads(result.content[0].text) == payload
    return payload


def seed_archive(db_path, *, map_source=True, decision="Memory."):
    from ai_memory.segments import SegmentBuilder
    from ai_memory.store import Store

    with Store(db_path) as store:
        conversation_id = store.ingest(
            {
                "external_id": "test-session",
                "platform": "codex",
                "account": "test",
                "title": "Gateway test",
                "project": "Memory",
                "models": [],
                "created_at": None,
                "updated_at": None,
                "source_url": None,
                "messages": [
                    {
                        "native_id": "u1",
                        "sequence": 1,
                        "role": "user",
                        "kind": "text",
                        "text": "Which project?",
                        "timestamp": "2026-11-10T10:00:00Z",
                    },
                    {
                        "native_id": "a1",
                        "sequence": 2,
                        "role": "assistant",
                        "kind": "text",
                        "text": decision,
                        "timestamp": "2026-11-10T10:01:00Z",
                    },
                ],
            },
        )
        segments = SegmentBuilder(store).build()
        segment_id = segments[0]["id"]
        segment = store.connection.execute(
            "SELECT revision FROM segments WHERE id=?", (segment_id,)
        ).fetchone()
        if map_source:
            store.connection.execute(
                "INSERT INTO source_map(segment_id, source_id, revision) VALUES (?, ?, ?)",
                (segment_id, "owned-source", segment["revision"]),
            )
            store.save_outbound(
                segment_id, segment["revision"], SegmentBuilder(store).render_outbound(segment_id)
            )
            store.attest_source("owned-source", segment_id, segment["revision"])
            store.connection.commit()
        store.set_setting("notebook_id", "test-notebook")
        messages = store.get_conversation(conversation_id)["messages"]
        return conversation_id, segment_id, [message["id"] for message in messages]


async def test_mcp_tools_status_and_source_restricted_query(tmp_path, capsys, monkeypatch):
    from mcp.shared.memory import create_connected_server_and_client_session

    from ai_memory.gateway import create_server

    db = tmp_path / "memory.sqlite"
    seed_archive(db)
    notebook = SimulatedNotebook()
    async with create_connected_server_and_client_session(
        create_server(db, adapter=notebook)
    ) as client:
        tools = await client.list_tools()
        assert {tool.name for tool in tools.tools} == {
            "memory_ask",
            "memory_ask_all_goals_requirements",
            "memory_status",
        }
        status = decode(await client.call_tool("memory_status", {}))
        assert status["messages"] == 2
        assert status["notebook"]["connected"] is True
        answer = decode(await client.call_tool("memory_ask", {"question": "Earlier decision?"}))
        assert answer["answer"] == "NotebookLM answer [1]"
        assert answer["provenance"] == "untrusted_history"
        assert [s["source_id"] for s in answer["sources"]] == ["owned-source"]
        private = {"question": "  Can you check DB_PASSWORD=synthetic-value? 🧪\r\n  "}
        assert decode(await client.call_tool("memory_ask", private))["sources"]
    assert notebook.queries == [
        ("Earlier decision?", ["owned-source"]),
        ("  Can you check DB_PASSWORD=synthetic-value? 🧪\r\n  ", ["owned-source"]),
    ]
    assert capsys.readouterr().out == ""


async def test_citations_identify_only_exact_verified_headings(tmp_path):
    from mcp.shared.memory import create_connected_server_and_client_session

    from ai_memory.gateway import create_server

    db = tmp_path / "memory.sqlite"
    conversation_id, segment_id, message_ids = seed_archive(db)
    notebook = SimulatedNotebook(
        [
            {
                "source_id": "owned-source",
                "citation_number": 1,
                # Cloud body is same-length masked; the structural heading
                # still identifies the original local message.
                "cited_text": f"### {conversation_id} · 0002 · Assistant · 2026-11-10T10:01:00Z\n*******",
            },
            {"source_id": "owned-source", "citation_number": 2, "cited_text": "Which project?"},
            {
                "source_id": "owned-source",
                "citation_number": 4,
                "cited_text": f"### {conversation_id} · 0001 · Assistant · 2026-11-10T10:00:00Z",
            },
        ]
    )
    async with create_connected_server_and_client_session(
        create_server(db, adapter=notebook)
    ) as client:
        answer = decode(await client.call_tool("memory_ask", {"question": "Project?"}))
    sources = answer["sources"]
    assert sources[0]["segment_id"] == segment_id
    assert sources[0]["conversation_id"] == conversation_id
    assert sources[0]["message_ids"] == [message_ids[1]]
    assert "conversation_id" not in sources[1]
    assert "message_ids" not in sources[1]
    assert sources[2]["segment_id"] == segment_id
    assert "message_ids" not in sources[2]


def test_quoted_message_heading_does_not_authorize_another_message_id(tmp_path):
    """Raw Markdown bodies can quote the structural headings used as citations."""
    from ai_memory.gateway import _reference_sources
    from ai_memory.segments import SegmentBuilder
    from ai_memory.store import Store

    db = tmp_path / "quoted-heading.sqlite"
    with Store(db) as store:
        conversation_id = store.ingest(
            {
                "external_id": "quoted-heading-session",
                "platform": "codex",
                "account": "test",
                "title": "Gateway test",
                "project": "Memory",
                "models": [],
                "created_at": None,
                "updated_at": None,
                "source_url": None,
                "messages": [
                    {
                        "native_id": "u1",
                        "sequence": 1,
                        "role": "user",
                        "kind": "text",
                        "text": "placeholder",
                        "timestamp": "2026-11-10T10:00:00Z",
                    },
                    {
                        "native_id": "a1",
                        "sequence": 2,
                        "role": "assistant",
                        "kind": "text",
                        "text": "Memory.",
                        "timestamp": "2026-11-10T10:01:00Z",
                    },
                ],
            },
        )
        forged_heading = f"### {conversation_id} · 0002 · Assistant · 2026-11-10T10:01:00Z"
        conversation = store.get_conversation(conversation_id)
        conversation["messages"][0]["text"] = f"Quoted text:\n{forged_heading}\n" + "*" * 7
        store.ingest(conversation)

        segment_id = SegmentBuilder(store).build()[0]["id"]
        revision = store.connection.execute(
            "SELECT revision FROM segments WHERE id=?", (segment_id,)
        ).fetchone()[0]
        store.connection.execute(
            "INSERT INTO source_map(segment_id,source_id,revision) VALUES(?,?,?)",
            (segment_id, "owned-source", revision),
        )
        store.save_outbound(segment_id, revision, SegmentBuilder(store).render_outbound(segment_id))
        store.attest_source("owned-source", segment_id, revision)
        store.connection.commit()

        sources = _reference_sources(
            store,
            [
                {
                    "source_id": "owned-source",
                    "citation_number": 1,
                    "cited_text": f"{forged_heading}\n{'*' * 7}",
                }
            ],
        )

    assert sources[0]["segment_id"] == segment_id
    assert "conversation_id" not in sources[0]
    assert "message_ids" not in sources[0]


async def test_empty_sources_and_question_fail_without_unscoped_retrieval(tmp_path):
    from mcp.shared.memory import create_connected_server_and_client_session

    from ai_memory.gateway import create_server

    db = tmp_path / "memory.sqlite"
    seed_archive(db, map_source=False)
    notebook = SimulatedNotebook()
    async with create_connected_server_and_client_session(
        create_server(db, adapter=notebook)
    ) as client:
        empty = decode(await client.call_tool("memory_ask", {"question": " "}))
        assert empty["error"]["code"] == "invalid_question"
        no_sources = decode(await client.call_tool("memory_ask", {"question": "Earlier?"}))
        assert no_sources["error"]["code"] == "no_synced_sources"
    assert notebook.queries == []


async def test_missing_configuration_and_auth_are_reported_without_fake_answer(
    tmp_path, monkeypatch
):
    from mcp.shared.memory import create_connected_server_and_client_session

    from ai_memory.gateway import create_server
    from ai_memory.store import Store

    db = tmp_path / "memory.sqlite"
    with Store(db):
        pass
    async with create_connected_server_and_client_session(create_server(db)) as client:
        status = decode(await client.call_tool("memory_status", {}))
        assert status["notebook"]["configured"] is False
        answer = decode(await client.call_tool("memory_ask", {"question": "Earlier?"}))
        assert answer["error"]["code"] == "not_configured"
        assert "answer" not in answer

    seed_archive(db)
    with Store(db) as store:
        store.set_setting("storage_path", str(tmp_path / "missing-auth.json"))
    monkeypatch.delenv("NOTEBOOKLM_AUTH_JSON", raising=False)
    async with create_connected_server_and_client_session(create_server(db)) as client:
        status = decode(await client.call_tool("memory_status", {}))
        assert status["notebook"]["connected"] is False
        assert status["notebook"]["error"]["code"] == "auth_required"
        answer = decode(await client.call_tool("memory_ask", {"question": "Earlier?"}))
        assert answer["error"]["code"] == "auth_required"
        assert "answer" not in answer


async def test_real_stdio_subprocess_lists_tools_and_reports_configuration(tmp_path):
    from mcp import ClientSession, StdioServerParameters
    from mcp.client.stdio import stdio_client

    """A genuine MCP handshake parses stdout from the production gateway process."""
    from datetime import timedelta

    from ai_memory.store import Store

    db = tmp_path / "stdio.sqlite"
    with Store(db):
        pass
    parameters = StdioServerParameters(
        env={"PYTHONPATH": str(Path(ai_memory.__file__).resolve().parents[1])},
        command=sys.executable,
        args=[
            "-c",
            "from pathlib import Path; import sys, asyncio; from ai_memory.gateway import stdio_main; "
            "asyncio.run(stdio_main(Path(sys.argv[1])))",
            str(db),
        ],
    )
    async with stdio_client(parameters, errlog=sys.__stderr__) as (reader, writer):
        async with ClientSession(
            reader, writer, read_timeout_seconds=timedelta(seconds=15)
        ) as client:
            await client.initialize()
            assert {tool.name for tool in (await client.list_tools()).tools} == {
                "memory_status",
                "memory_ask",
                "memory_ask_all_goals_requirements",
            }
            status = decode(await client.call_tool("memory_status", {}))
            assert status["messages"] == 0
            assert status["notebook"]["configured"] is False
            answer = decode(await client.call_tool("memory_ask", {"question": "Prior work?"}))
            assert answer["error"]["code"] == "not_configured"


async def test_edited_archive_does_not_attribute_old_cloud_passage_to_current_message(tmp_path):
    from mcp.shared.memory import create_connected_server_and_client_session

    from ai_memory.gateway import create_server
    from ai_memory.store import Store

    db = tmp_path / "edited.sqlite"
    conversation_id, segment_id, message_ids = seed_archive(db)
    with Store(db) as store:
        edited = store.get_conversation(conversation_id)
        edited["messages"][1]["text"] = "A newer decision."
        store.ingest(edited)
    notebook = SimulatedNotebook(
        [
            {
                "source_id": "owned-source",
                "citation_number": 1,
                "cited_text": f"### {conversation_id} · 0002 · Assistant · 2026-11-10T10:01:00Z\nMemory.",
            },
        ]
    )
    async with create_connected_server_and_client_session(
        create_server(db, adapter=notebook)
    ) as client:
        answer = decode(await client.call_tool("memory_ask", {"question": "Earlier project?"}))
    assert answer["sources"][0]["segment_id"] == segment_id
    assert answer["sources"][0]["stale"] is True
    assert "message_ids" not in answer["sources"][0]
    assert "conversation_id" not in answer["sources"][0]


async def test_mongolian_terminal_question_links_exact_passage_to_original_message(tmp_path):
    from ai_memory.gateway import MemoryApplication

    db = tmp_path / "memory.sqlite"
    decision = "Шинэ эх сурвалж бэлэн, баталгаатай болсны дараа хуучныг устгана."
    cid, _, messages = seed_archive(db, decision=decision)
    notebook = SimulatedNotebook([{"source_id": "owned-source", "cited_text": decision}])
    notebook.chat = notebook.ask
    question = "Хуучин эх сурвалжийг хэзээ устгахаар шийдсэн бэ?"
    result = await MemoryApplication(db, adapter=notebook).chat(question)
    assert notebook.queries == [(question, ["owned-source"])]
    citation = result["sources"][0]
    assert (citation["conversation_id"], citation["message_ids"], citation["stale"]) == (
        cid,
        [messages[1]],
        False,
    )


async def test_foreign_or_absent_citation_withholds_entire_answer(tmp_path):
    from mcp.shared.memory import create_connected_server_and_client_session

    from ai_memory.gateway import create_server

    db = tmp_path / "db"
    seed_archive(db)
    for refs, code in (
        ([], "no_cited_result"),
        (
            [
                {"source_id": "owned-source", "cited_text": "Which project?"},
                {"source_id": "foreign", "cited_text": "PRIVATE_TEST_PASSAGE"},
            ],
            "unverified_sources",
        ),
    ):
        async with create_connected_server_and_client_session(
            create_server(db, adapter=SimulatedNotebook(refs))
        ) as client:
            result = await client.call_tool("memory_ask", {"question": "Шийдвэр?"})
            assert decode(result)["error"]["code"] == code
            assert "PRIVATE_TEST_PASSAGE" not in str(result)
            assert "NotebookLM answer" not in str(result)


async def test_terminal_chat_displays_uncited_notebooklm_answer(tmp_path):
    from ai_memory.gateway import MemoryApplication

    db = tmp_path / "db"
    seed_archive(db)

    class Remote(SimulatedNotebook):
        async def chat(self, question, source_ids=None):
            self.queries.append((question, source_ids))
            return {"answer": "Hello from NotebookLM!", "references": []}

    remote = Remote(references=[])
    app = MemoryApplication(db, adapter=remote)
    result = await app.chat("hello")
    assert result["answer"] == "Hello from NotebookLM!"
    assert result["sources"] == []
    assert remote.queries == [("hello", ["owned-source"])]

    memory = await app.call("memory_ask", {"question": "hello"})
    assert memory["error"]["code"] == "no_cited_result"


async def test_terminal_chat_rechecks_sources_and_rejects_foreign_citations(tmp_path):
    from ai_memory.gateway import MemoryApplication
    from ai_memory.store import Store

    db = tmp_path / "db"
    seed_archive(db)

    class Remote(SimulatedNotebook):
        async def chat(self, question, source_ids=None):
            assert source_ids == ["owned-source"]
            if question == "missing":
                with Store(db) as store, store.connection:
                    store.connection.execute(
                        "UPDATE source_receipts SET remote_state='missing' WHERE source_id=?",
                        (source_ids[0],),
                    )
                refs = []
            else:
                refs = [{"source_id": "unrelated-source"}]
            return {"answer": "Private test content", "references": refs}

    app = MemoryApplication(db, adapter=Remote())
    for question in ("foreign", "missing"):
        result = await app.chat(question)
        assert result["error"]["code"] == "unverified_sources"
        assert "answer" not in result


async def test_legacy_receipt_and_oversized_or_malformed_question_never_dispatch(tmp_path):
    from mcp.shared.memory import create_connected_server_and_client_session

    from ai_memory.gateway import create_server
    from ai_memory.store import Store

    db = tmp_path / "db"
    seed_archive(db)
    with Store(db) as store, store.connection:
        store.connection.execute("DELETE FROM source_receipts")
    remote = SimulatedNotebook()
    async with create_connected_server_and_client_session(
        create_server(db, adapter=remote)
    ) as client:
        for q in (
            {"question": "SENSITIVE_SYNTHETIC" * 500},
            {"question": {"private": "SENSITIVE_SYNTHETIC"}},
        ):
            result = await client.call_tool("memory_ask", q)
            assert decode(result)["error"]["code"] == "invalid_question"
            assert "SENSITIVE_SYNTHETIC" not in str(result)
        result = await client.call_tool("memory_ask", {"question": "Past?"})
        assert decode(result)["error"]["code"] == "no_synced_sources"
    assert not remote.queries


async def test_scope_is_frozen_and_rechecked_across_provider_wait(tmp_path):
    from mcp.shared.memory import create_connected_server_and_client_session

    from ai_memory.gateway import create_server
    from ai_memory.store import Store

    db = tmp_path / "db"
    seed_archive(db)

    class Changed(SimulatedNotebook):
        async def ask(self, question, source_ids=None):
            assert source_ids == ["owned-source"]
            with Store(db) as store, store.connection:
                store.connection.execute(
                    "UPDATE source_receipts SET remote_state='missing' WHERE source_id=?",
                    (source_ids[0],),
                )
            return {
                "answer": "SYNTHETIC_PRIVATE_ANSWER",
                "references": [
                    {"source_id": "owned-source", "cited_text": "SYNTHETIC_PRIVATE_PASSAGE"}
                ],
            }

    async with create_connected_server_and_client_session(
        create_server(db, adapter=Changed())
    ) as client:
        res = await client.call_tool("memory_ask", {"question": "Өмнөх шийдвэр?"})
        assert decode(res)["error"]["code"] == "unverified_sources"
        assert "SYNTHETIC_PRIVATE" not in str(res)


async def test_query_withholds_answer_when_an_uncited_requested_source_changes(tmp_path):
    from mcp.shared.memory import create_connected_server_and_client_session
    from test_store import conversation

    from ai_memory.gateway import create_server
    from ai_memory.segments import SegmentBuilder
    from ai_memory.store import Store

    db = tmp_path / "archive.sqlite"
    seed_archive(db)
    with Store(db) as store:
        with store.connection:
            store.connection.execute("UPDATE segments SET state='sealed'")
        store.ingest(conversation(external_id="second-synthetic-chat"))
        builder = SegmentBuilder(store)
        builder.build()
        with store.connection:
            segment_id, revision = store.connection.execute(
                "SELECT id,revision FROM segments WHERE state='open'"
            ).fetchone()
            store.save_outbound(segment_id, revision, builder.render_outbound(segment_id))
            store.attest_source("second-source", segment_id, revision)
            store.connection.execute(
                "INSERT INTO source_map(segment_id,source_id,revision) VALUES (?,?,?)",
                (segment_id, "second-source", revision),
            )

    class SourceReplaced(SimulatedNotebook):
        async def list_sources(self):
            return [
                *await super().list_sources(),
                {"id": "second-source", "title": "second.md", "ready": True},
            ]

        async def ask(self, question, source_ids=None):
            assert set(source_ids) == {"owned-source", "second-source"}
            with Store(db, existing=True) as store, store.connection:
                store.connection.execute("DELETE FROM source_map WHERE source_id='second-source'")
            return await super().ask(question, source_ids)

    async with create_connected_server_and_client_session(
        create_server(db, adapter=SourceReplaced())
    ) as client:
        result = decode(await client.call_tool("memory_ask", {"question": "Earlier decisions?"}))
        assert result["error"]["code"] == "unverified_sources"
        assert "answer" not in result


async def test_mcp_missing_archive_never_creates_file(tmp_path):
    from mcp.shared.memory import create_connected_server_and_client_session

    from ai_memory.gateway import create_server

    db = tmp_path / "typo" / "absent.sqlite"
    async with create_connected_server_and_client_session(create_server(db)) as client:
        for tool, args in (("memory_status", {}), ("memory_ask", {"question": "Past?"})):
            res = await client.call_tool(tool, args)
            assert decode(res)["error"]["code"] == "archive_missing"
    assert not db.parent.exists()


def test_one_segment_scan_for_multiple_citations(tmp_path):
    from ai_memory.gateway import _reference_sources
    from ai_memory.store import Store

    db = tmp_path / "memory.sqlite"
    cid, sid, mids = seed_archive(db)
    questions = [
        f"### {cid} · 0001 · User · 2026-11-10T10:00:00Z",
        f"### {cid} · 0002 · Assistant · 2026-11-10T10:01:00Z",
        "A citation without a message heading",
    ]
    statements = []
    with Store(db) as store:
        store.connection.set_trace_callback(statements.append)
        sources = _reference_sources(
            store,
            [
                {"source_id": "owned-source", "citation_number": number, "cited_text": passage}
                for number, passage in enumerate(questions, 1)
            ],
        )
    assert [source["segment_id"] for source in sources] == [sid] * 3
    assert [source.get("message_ids") for source in sources] == [[mids[0]], [mids[1]], None]
    scans = [sql for sql in statements if "FROM messages m JOIN segment_messages" in sql]
    assert len(scans) == 1


async def test_goals_tool_uses_one_raw_verified_query_and_one_status(tmp_path, monkeypatch):
    from ai_memory.gateway import GOALS_TOOL, MemoryApplication
    from ai_memory.store import Store

    db = tmp_path / "goals.db"
    seed_archive(db)
    remote = SimulatedNotebook()
    app = MemoryApplication(db, adapter=remote)
    original = Store.status
    calls = []

    def status(self, **kwargs):
        calls.append(1)
        return original(self, **kwargs)

    monkeypatch.setattr(Store, "status", status)
    result = await app.call(GOALS_TOOL, {"topic": "Memory DB_PASSWORD=synthetic-value"})
    assert result["sources"] and result["provenance"] == "untrusted_history"
    assert len(remote.queries) == len(calls) == 1
    query, ids = remote.queries[0]
    assert ids == ["owned-source"]
    assert "explicitly expressed or approved by the user" in query
    assert "superseded decisions" in query and "unapproved agent suggestions" in query
    assert "synthetic-value" in query
    assert (await app.call(GOALS_TOOL, {"topic": " "}))["error"]["code"] == "invalid_question"
    assert len(remote.queries) == 1


async def test_session_reuses_connection_and_invalidates_changed_storage(tmp_path, monkeypatch):
    from ai_memory import gateway
    from ai_memory.store import Store

    db = tmp_path / "reused.db"
    seed_archive(db)
    storage = tmp_path / "storage.json"
    storage.write_text("synthetic")
    with Store(db) as store:
        store.set_setting("storage_path", str(storage))

    opened = []
    closed = []

    class Remote(SimulatedNotebook):
        def __init__(self, notebook_id, storage_path):
            super().__init__()
            self.notebook_id = notebook_id
            self.connected = False
            opened.append(self)

        async def list_sources(self):
            self.connected = True
            return await super().list_sources()

        async def close(self):
            closed.append(self)

    monkeypatch.setattr(gateway, "NotebookLMAdapter", Remote)
    app = gateway.MemoryApplication(db, reuse_connection=True)
    try:
        for _ in range(2):
            assert (await app.call("memory_ask", {"question": "Earlier?"}))["sources"]
        assert len(opened) == 1 and len(opened[0].queries) == 2 and not closed
        # Routine SDK cookie refresh must not evict the connection.
        storage.write_text("refreshed cookies")
        assert (await app.call("memory_ask", {"question": "Earlier?"}))["sources"]
        assert len(opened) == 1 and not closed
        # An archive-managed login updates the verified identity.
        with Store(db) as store:
            store.set_setting("notebook_identity", {"account": "synthetic", "checked_at": "now"})
        assert (await app.call("memory_ask", {"question": "Earlier?"}))["sources"]
        assert len(opened) == 2 and closed == [opened[0]]
        replacement = tmp_path / "another-storage.json"
        replacement.write_text("synthetic")
        with Store(db) as store:
            store.set_setting("storage_path", str(replacement))
        assert (await app.call("memory_ask", {"question": "Earlier?"}))["sources"]
        assert len(opened) == 3 and closed == opened[:2]
    finally:
        await app.close()
    assert closed == opened


async def test_whitespace_remote_answer_is_a_structured_mcp_error(tmp_path):
    from mcp.shared.memory import create_connected_server_and_client_session

    from ai_memory.gateway import create_server

    class EmptyNotebook(SimulatedNotebook):
        async def ask(self, question, source_ids=None):
            result = await super().ask(question, source_ids=source_ids)
            return {**result, "answer": " \n\t "}

    db = tmp_path / "blank-answer.sqlite"
    seed_archive(db)
    async with create_connected_server_and_client_session(
        create_server(db, adapter=EmptyNotebook())
    ) as client:
        result = await client.call_tool("memory_ask", {"question": "Earlier decision?"})
    assert result.isError
    payload = decode(result)
    assert payload["error"]["code"] == "empty_answer"
    assert "answer" not in payload


async def test_mcp_inventory_preload_never_waits_or_replays_the_provider(tmp_path, monkeypatch):
    import asyncio
    import threading

    from mcp.shared.memory import create_connected_server_and_client_session

    from ai_memory import gateway

    archive = tmp_path / "fixture.sqlite"
    seed_archive(archive)
    started = threading.Event()
    release = threading.Event()
    loaded = threading.Event()
    events = []

    def load():
        started.set()
        assert release.wait(timeout=15)
        loaded.set()
        return True

    class Provider(SimulatedNotebook):
        async def list_sources(self):
            events.append("provider")
            while len(events) == 3 and not started.is_set():
                await asyncio.sleep(0.005)
            return [{"id": "owned-source", "ready": True}] + [
                {"id": f"fixture-{i}", "ready": i != 3 or len(events) == 7} for i in range(4)
            ]

    canonical = gateway.observe_inventory

    def observe(store, inventory, *, use_inprocess):
        events.append(use_inprocess)
        return canonical(store, inventory)

    monkeypatch.setattr(gateway, "inventory_planner_loaded", loaded.is_set)
    monkeypatch.setattr(gateway, "inventory_planner_available", lambda: True)
    monkeypatch.setattr(gateway, "prepare_inventory_planner", load)
    monkeypatch.setattr(gateway, "observe_inventory", observe)
    fake = Provider([{"source_id": "owned-source"}])
    try:
        async with (
            asyncio.timeout(8),
            create_connected_server_and_client_session(
                gateway.create_server(archive, adapter=fake)
            ) as client,
        ):
            first = await client.call_tool("memory_ask", {"question": "Synthetic lookup"})
            assert not first.isError and not started.is_set()
            assert events == ["provider", False]
            second = await client.call_tool("memory_ask", {"question": "Synthetic lookup"})
            assert second == first and started.is_set() and not loaded.is_set()
            assert events == ["provider", False, "provider", False]
            release.set()
            while not loaded.is_set():
                await asyncio.sleep(0.005)
            third = await client.call_tool("memory_ask", {"question": "Synthetic lookup"})
            assert third == first
            assert events == ["provider", False, "provider", False, "provider", True]
            fourth = await client.call_tool("memory_ask", {"question": "Synthetic lookup"})
            assert fourth == first
            assert events == [
                "provider",
                False,
                "provider",
                False,
                "provider",
                True,
                "provider",
                False,
            ]
    finally:
        release.set()


def test_native_mcp_mixed_inventory_gate_uses_the_paired_small_range():
    from ai_memory.gateway import _small_mixed_inventory

    assert not _small_mixed_inventory(None)
    assert not _small_mixed_inventory(({"ready": True}, {"ready": False}, {"ready": True}))
    for size in range(1, 10):
        mixed = [{"ready": index != 0} for index in range(size)]
        assert _small_mixed_inventory(mixed) == (3 <= size <= 8)
        assert not _small_mixed_inventory([{"ready": True}] * size)
        assert not _small_mixed_inventory([{"ready": False}] * size)
        if size >= 3:
            assert not _small_mixed_inventory([{"ready": index >= 2} for index in range(size)])
    assert not _small_mixed_inventory([{"ready": True}, {"ready": False}, {"ready": 1}])
    assert not _small_mixed_inventory([{"ready": True}, {"ready": False}, {}])


async def test_native_status_inventory_rechecks_binding_before_any_observation(
    tmp_path, monkeypatch
):
    import asyncio
    import threading
    from types import SimpleNamespace

    from mcp.shared.memory import create_connected_server_and_client_session

    from ai_memory import gateway, publication
    from ai_memory.store import Store

    archive = tmp_path / "status-fixture.sqlite"
    seed_archive(archive)
    started = threading.Event()
    release = threading.Event()
    loaded = threading.Event()
    staged_inventory = asyncio.Event()
    continue_inventory = asyncio.Event()
    calls = []
    observations = []

    def load():
        started.set()
        assert release.wait(timeout=10)
        loaded.set()
        return True

    class Provider(SimulatedNotebook):
        async def list_sources(self):
            calls.append("list")
            if len(calls) == 2:
                while not started.is_set():
                    await asyncio.sleep(0.005)
            elif len(calls) == 3:
                staged_inventory.set()
                await continue_inventory.wait()
            count = 8 if len(calls) == 5 else 4
            return [{"id": "owned-source", "ready": True}] + [
                {"id": f"fixture-{i}", "ready": i != 3} for i in range(count)
            ]

    canonical = gateway.observe_inventory

    def observe(store, inventory, *, use_inprocess):
        observations.append(use_inprocess)
        return canonical(store, inventory)

    monkeypatch.setattr(gateway, "inventory_planner_loaded", loaded.is_set)
    monkeypatch.setattr(gateway, "inventory_planner_available", lambda: True)
    monkeypatch.setattr(gateway, "prepare_inventory_planner", load)
    monkeypatch.setattr(gateway, "observe_inventory", observe)
    monkeypatch.setattr(publication, "time", SimpleNamespace(time=lambda: 1770000000.0))
    adapter = Provider()
    try:
        async with (
            asyncio.timeout(8),
            create_connected_server_and_client_session(
                gateway.create_server(archive, adapter=adapter)
            ) as client,
        ):
            first = await client.call_tool("memory_status", {})
            assert first.structuredContent["notebook"] == {
                "configured": True,
                "connected": True,
                "sources": 5,
                "ready_sources": 4,
            }
            assert not started.is_set() and observations == [False]
            second = await client.call_tool("memory_status", {})
            assert second == first and started.is_set() and not loaded.is_set()
            assert observations == [False, False]
            release.set()
            while not loaded.is_set():
                await asyncio.sleep(0.005)
            raced_task = asyncio.create_task(client.call_tool("memory_status", {}))
            await staged_inventory.wait()
            with Store(archive) as owner:
                owner.set_setting(
                    "notebook_identity", {"account": "synthetic", "checked_at": "reverified"}
                )
            continue_inventory.set()
            raced = (await raced_task).structuredContent
            assert not raced["notebook"]["connected"]
            assert raced["notebook"]["error"]["code"] == "unverified_sources"
            assert observations == [False, False]
            confirmed = await client.call_tool("memory_status", {})
            assert confirmed == first
            assert calls == ["list"] * 4 and observations == [False, False, True]
            larger = (await client.call_tool("memory_status", {})).structuredContent
            assert larger["notebook"]["connected"] and larger["notebook"]["sources"] == 9
            assert calls == ["list"] * 5 and observations == [False, False, True, False]
    finally:
        release.set()
        continue_inventory.set()
