"""TEST FIXTURE ONLY: injected into a disposable venv, never into Memory."""

import asyncio
import hashlib
import json
import os
import sys
from pathlib import Path


def run():
    import httpx
    import pytest
    from notebooklm import NotebookLMClient
    from notebooklm.auth import AuthTokens
    from notebooklm.options import ClientConfig, WebBackendConfig
    from notebooklm.rpc import RPCMethod
    from test_notebook import offline_http
    from test_upload_registration import SOURCE_ID
    from ai_memory.notebook import NotebookLMAdapter
    from ai_memory.rust_sync_sdk_upload import _resident_exchange

    fixture = Path(os.environ["AI_MEMORY_TEST_RESIDENT_STATE"])
    data = b"synthetic approved resident bytes\n"
    title = f"SEG-001-r1-{hashlib.sha256(data).hexdigest()[:16]}.md"
    ready = False
    readbacks = 0

    def event(name):
        with (fixture / "sdk-events").open("a") as log:
            log.write(name + "\n")

    async def simulated_google(request):
        nonlocal ready, readbacks
        command = request.headers.get("x-goog-upload-command")
        if command == "start":
            archive = os.environ.get("AI_MEMORY_TEST_RESIDENT_ARCHIVE")
            if archive is None:
                assert (fixture / "grant").read_text() == SOURCE_ID
            else:
                import sqlite3
                from contextlib import closing

                try:
                    with closing(sqlite3.connect(Path(archive).as_uri() + "?mode=ro", uri=True)) as observer:
                        row = observer.execute(
                            "SELECT j.stage,j.new_source_id,j.title,o.snapshot FROM sync_jobs j "
                            "JOIN registered_sources r ON r.source_id=j.new_source_id "
                            "JOIN outbound_revisions o ON o.segment_id=j.segment_id AND o.revision=j.revision"
                        ).fetchone()
                    assert row == ("uploading", SOURCE_ID, title, data), row
                except Exception as error:
                    (fixture / "observer-error").write_text(repr(error))
                    raise
            event("start")
            return httpx.Response(200, headers={
                "x-goog-upload-url": "https://notebooklm.google.com/upload/_/?upload_id=test",
            })
        if command == "upload, finalize":
            assert await request.aread() == data
            event("body")
            ready = True
            return httpx.Response(200, content=b"OK")
        method = request.url.params.get("rpcids")
        descriptor = [[SOURCE_ID], title, [None, None, None, None, 0]]
        if method == RPCMethod.GET_NOTEBOOK.value:
            if ready:
                event("cleanup" if readbacks else "readiness")
            sources = [[*descriptor, [None, 2]]] if ready else []
            result = [["Synthetic notebook", sources, "notebook-1"]]
        elif method == RPCMethod.ADD_SOURCE_FILE.value:
            event("register")
            result = [[descriptor]]
        elif method == RPCMethod.GET_SOURCE.value:
            assert ready
            readbacks += 1
            event("readback")
            content = b"wrong indexed content" if (fixture / "wrong-content").exists() else data
            if (fixture / "wrong-source").exists():
                descriptor[0] = ["other-source"]
            result = [descriptor, None, None, [[content.decode()]]]
        else:
            raise AssertionError("unexpected synthetic RPC")
        chunk = json.dumps(["wrb.fr", method, json.dumps(result), None, None])
        return httpx.Response(200, content=f")]}}'\n{len(chunk)}\n{chunk}\n".encode())

    class ReplyWire:
        def write(self, data):
            if (fixture / "lose-registration").exists() and b'"kind":"registration"' in data:
                raise BrokenPipeError("synthetic lost registration message")
            return sys.stdout.buffer.write(data)

        def flush(self):
            sys.stdout.buffer.flush()

    async def exchange():
        with pytest.MonkeyPatch.context() as monkeypatch:
            offline_http(monkeypatch, simulated_google)
            auth = AuthTokens(cookies={"SID": "synthetic"}, csrf_token="offline", session_id="offline")
            sdk = NotebookLMClient(auth, config=ClientConfig(backend=WebBackendConfig()))
            adapter = NotebookLMAdapter("notebook-1", client_factory=lambda _: sdk)
            # All three operations still call the actual pinned SDK. Assert
            # instance continuity without replacing any of its HTTP methods.
            for name in ("upload_tracked", "wait_ready", "get_source_text"):
                def decorate(operation):
                    async def same_connected_sdk(*args):
                        assert adapter._client is sdk
                        return await operation(*args)
                    return same_connected_sdk
                monkeypatch.setattr(adapter, name, decorate(getattr(adapter, name)))
            await _resident_exchange(sys.stdin.buffer, ReplyWire(), lambda *_: adapter)

    try:
        asyncio.run(exchange())
        sys.stdout.flush()
    except (BrokenPipeError, ValueError):
        os._exit(2)
    os._exit(0)


if sys.orig_argv[1:] == [
    "-I", "-m", "ai_memory.rust_sync_sdk_upload", "--resident",
]:
    run()
