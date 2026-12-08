"""Synthetic SDK stand-ins only; no archive, storage read, or provider traffic."""

import asyncio
import io
import json

import pytest

from ai_memory import rust_mcp_provider_worker as worker


def packet(sequence, op, **fields):
    return {"version": 1, "sequence": sequence, "op": op, **fields}


OPEN = packet(1, "open", notebook_id="synthetic-notebook", storage_path=None)
INVENTORY = packet(2, "inventory")
ASK = packet(3, "ask", question="already masked", source_ids=["s2", "s1"],
             configured_prompt=True)


class StandIn:
    def __init__(self, notebook, storage, events, fail=False):
        self.events = events
        self.fail = fail
        self.events.append(("open", notebook, storage))

    async def list_sources(self):
        self.events.append("inventory")
        return [{"id": "s1", "title": "one", "ready": True},
                {"id": "s2", "title": "two", "ready": True, "drive_document_id": "d2"}]

    async def ask(self, question, *, source_ids):
        self.events.append(("ask", question, source_ids, self.use_configured_prompt))
        if self.fail:
            raise RuntimeError("synthetic secret must not cross wire")
        return {"answer": "untrusted", "references": [{"source_id": "s1", "cited_text": None,
                                                        "citation_number": 1}]}

    async def close(self):
        self.events.append("close")


def run(*frames, fail=False):
    events = []
    raw = b"".join(f if isinstance(f, bytes) else json.dumps(f).encode() + b"\n" for f in frames)
    writer = io.BytesIO()
    asyncio.run(worker.serve(io.BytesIO(raw), writer,
                             factory=lambda n, s: StandIn(n, s, events, fail),
                             error_code=lambda _: "auth_required"))
    return events, [json.loads(line) for line in writer.getvalue().splitlines()]


def test_one_adapter_exact_sdk_arguments_and_receipts():
    events, replies = run(OPEN, INVENTORY, ASK, ASK)
    assert events == [("open", "synthetic-notebook", None), "inventory",
                      ("ask", "already masked", ["s2", "s1"], True), "close"]
    assert [r["sequence"] for r in replies] == [1, 2, 3]
    assert replies[1]["payload"][1]["drive_document_id"] == "d2"
    assert replies[2]["payload"]["references"][0]["citation_number"] == 1


def test_inventory_only_closes_without_ask():
    events, replies = run(OPEN, INVENTORY, packet(3, "close"))
    assert events == [("open", "synthetic-notebook", None), "inventory", "close"]
    assert replies[-1] == {**packet(3, "close"), "payload": True, "error": None}


@pytest.mark.parametrize("invalid", [
    {**ASK, "source_ids": []}, {**ASK, "source_ids": ["s1", "s1"]},
    {**ASK, "question": " "}, {**ASK, "configured_prompt": 1},
    {**ASK, "op": "delete"}, {**ASK, "sequence": 2},
    {**ASK, "notebook_id": "foreign"},
])
def test_invalid_ask_never_reaches_sdk(invalid):
    events, replies = run(OPEN, INVENTORY, invalid)
    assert events == [("open", "synthetic-notebook", None), "inventory", "close"]
    assert len(replies) == 2


def test_error_is_fixed_and_no_retry():
    events, replies = run(OPEN, INVENTORY, ASK, ASK, fail=True)
    assert sum(isinstance(e, tuple) and e[0] == "ask" for e in events) == 1
    assert events[-1] == "close"
    assert replies[-1] == {**packet(3, "ask"), "payload": None, "error": "auth_required"}
    assert "synthetic secret" not in str(replies)


def test_bad_frame_never_connects():
    with pytest.raises(ValueError):
        run(b'{"version":1,"version":1}\n')
    with pytest.raises(ValueError):
        run(b"x" * (worker.MAX_REQUEST + 1))
    events, replies = run({**OPEN, "extra": True})
    assert events == replies == []


def test_isolated_installed_module_stdio(tmp_path):
    """Run the real entrypoint in a private venv with no installed provider SDK."""
    import shutil
    import subprocess
    import venv
    from pathlib import Path

    env = tmp_path / "venv"
    venv.EnvBuilder(with_pip=False).create(env)
    python = env / "bin" / "python"
    if not python.is_file():
        pytest.skip("POSIX isolated interpreter fixture")
    site = Path(subprocess.check_output(
        [python, "-I", "-c", "import sysconfig; print(sysconfig.get_path('purelib'))"],
        text=True, timeout=10,
    ).strip())
    package = site / "ai_memory"
    package.mkdir()
    (package / "__init__.py").write_text("")
    shutil.copyfile(worker.__file__, package / "rust_mcp_provider_worker.py")
    (package / "diagnostics.py").write_text('def failure_code(exc): return "auth_required"\n')
    (package / "notebook.py").write_text('''
import os
class NotebookLMAdapter:
    def __init__(self, notebook, storage):
        assert notebook == "synthetic-notebook" and storage is None
        os.write(1, b"untrusted sdk stdout\\n")
        os.write(2, b"untrusted sdk stderr\\n")
    async def list_sources(self):
        return [{"id": "s1", "title": "one", "ready": True}]
    async def ask(self, question, *, source_ids):
        assert question == "already masked" and source_ids == ["s2", "s1"]
        assert self.use_configured_prompt is True
        return {"answer": "untrusted", "references": []}
    async def close(self):
        pass
''')
    result = subprocess.run(
        [str(python), "-I", "-m", "ai_memory.rust_mcp_provider_worker"],
        input=b"".join(json.dumps(f).encode() + b"\n" for f in (OPEN, INVENTORY, ASK)),
        capture_output=True, timeout=10, check=True,
    )
    replies = [json.loads(line) for line in result.stdout.splitlines()]
    assert [r["op"] for r in replies] == ["open", "inventory", "ask"]
    assert replies[-1]["payload"] == {"answer": "untrusted", "references": []}
    assert result.stderr == b""
