"""Exercise awaited provider callbacks through real local MCP stdio."""

import os
import sys
from pathlib import Path

import pytest
from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client
from test_gateway import seed_archive

from ai_memory.store import Store


@pytest.mark.parametrize("window", ["inventory", "answer", "status"])
async def test_mcp_ignores_callback_from_previous_login_binding(tmp_path, window):
    db = tmp_path / "archive.sqlite"
    seed_archive(db)
    role = """
import sys
from ai_memory import cli, gateway
from ai_memory.store import Store
from test_gateway import SimulatedNotebook

class Remote(SimulatedNotebook):
    def __init__(self, notebook_id, storage_path):
        super().__init__()
        self.notebook_id = notebook_id
    def rebind(self):
        with Store(sys.argv[1], existing=True) as store:
            store.set_setting("notebook_identity", {"account": "different-account", "checked_at": "now"})
    async def list_sources(self):
        if sys.argv[2] in {"inventory", "status"}:
            self.rebind()
            return []
        return await super().list_sources()
    async def ask(self, question, source_ids=None):
        assert source_ids == ["owned-source"]
        if sys.argv[2] == "answer":
            self.rebind()
        return {
            "answer": "SYNTHETIC_OLD_CALLBACK",
            "references": [{"source_id": "owned-source", "cited_text": "SYNTHETIC_OLD_PASSAGE"}],
        }

gateway.NotebookLMAdapter = Remote
raise SystemExit(cli.main(["--db", sys.argv[1], "mcp"]))
"""
    test_dir = str(Path(__file__).resolve().parent)
    parameters = StdioServerParameters(
        command=sys.executable,
        args=["-c", role, str(db), window],
        env={"PYTHONPATH": os.pathsep.join(filter(None, [test_dir, os.environ.get("PYTHONPATH")]))},
    )
    async with stdio_client(parameters) as streams, ClientSession(*streams) as client:
        await client.initialize()
        if window == "status":
            result = await client.call_tool("memory_status", {})
            notebook = result.structuredContent["notebook"]
            assert not notebook["connected"]
            assert notebook["error"]["code"] == "unverified_sources"
        else:
            result = await client.call_tool("memory_ask", {"question": "Earlier decisions?"})
            assert result.isError
            assert result.structuredContent["error"]["code"] == "unverified_sources"
            assert "SYNTHETIC_OLD_" not in result.model_dump_json()
    with Store(db, existing=True) as store:
        assert store.get_setting("notebook_identity") == {
            "account": "different-account",
            "checked_at": "now",
        }
        assert (
            store.connection.execute("SELECT remote_state FROM source_receipts").fetchone()[0]
            == "ready"
        )
        assert not store.connection.execute("SELECT 1 FROM sync_jobs").fetchone()
