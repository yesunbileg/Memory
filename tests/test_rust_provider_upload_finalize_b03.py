"""Executable-backed finalize disposition with synthetic SDK seam only."""
import asyncio
import json
import os
import shutil
import subprocess
import sys
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory
from types import ModuleType, SimpleNamespace
from unittest.mock import patch

from ai_memory import notebook

REGISTERED = "synthetic-registered"
OTHER = "synthetic-unowned"
BODY = b"synthetic markdown body"


class SourceUploadPipeline:
    def __init__(self, events, outcome, *, bypass=False, after_body=None):
        self.events = events
        self.outcome = outcome
        self.bypass = bypass
        self.after_body = after_body

    async def _register_file_source_for_upload(self, target, name):
        self.events.append("register")
        return REGISTERED

    async def register_file_source(self, target, name):
        return await self._register_file_source_for_upload(target, name)

    async def add_file(self, target, path, *, title, wait):
        if not self.bypass:
            await self.register_file_source(target, title)
        self.events.append(Path(path).read_bytes())
        if self.after_body:
            self.after_body()
        if isinstance(self.outcome, BaseException):
            raise self.outcome
        return self.outcome


class SourcesAPI:
    async def add_file(self, target, path, *, title, wait):
        return await self._send_upload(target, path, title=title, wait=wait)


class WebSourcesAPI(SourcesAPI):
    def __init__(self, uploader):
        self._uploader = uploader

    async def _send_upload(self, target, path, *, title, wait):
        return await self._uploader.add_file(target, path, title=title, wait=wait)


class SDK:
    def __init__(self, uploader):
        self.sources = WebSourcesAPI(uploader)

    async def __aenter__(self):
        return self

    async def __aexit__(self, *args):
        pass


class FinalizeTests(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        binary = os.environ.get("B03_PROVIDER_BINARY")
        if not binary:
            self.skipTest("Set B03_PROVIDER_BINARY to the built executable")
        directory = TemporaryDirectory(prefix="b03-upload-")
        self.addCleanup(directory.cleanup)
        root = Path(directory.name)
        self.binary = root / notebook._INVENTORY_HELPER
        shutil.copyfile(binary, self.binary)
        self.binary.chmod(0o700)
        self.path = root / "fixture.md"
        self.path.write_bytes(BODY)
        module = patch.object(notebook, "__file__", str(root / "notebook.py"))
        module.start()
        self.addCleanup(module.stop)
        # Reproduce only the checked SDK class/instance seam; no auth or HTTP.
        modules = {name: ModuleType(name) for name in (
            "notebooklm", "notebooklm._sources", "notebooklm._web",
            "notebooklm._web.sources", "notebooklm._web.sources.upload",
        )}
        modules["notebooklm._sources"].SourcesAPI = SourcesAPI
        modules["notebooklm._web.sources"].WebSourcesAPI = WebSourcesAPI
        modules["notebooklm._web.sources.upload"].SourceUploadPipeline = SourceUploadPipeline
        injected = patch.dict(sys.modules, modules)
        injected.start()
        self.addCleanup(injected.stop)
        # Error type evidence supplied by the existing trusted SDK boundary.
        types = patch.object(notebook, "_error_type_facts", side_effect=lambda e: [
            False, False, False, False, False, False,
            isinstance(e, TimeoutError), isinstance(e, ConnectionError),
        ])
        types.start()
        self.addCleanup(types.stop)

    def adapter(self, outcome, **kwargs):
        events = []
        sdk = SDK(SourceUploadPipeline(events, outcome, **kwargs))
        adapter = notebook.NotebookLMAdapter("synthetic-notebook", client_factory=lambda _: sdk)
        self.addAsyncCleanup(adapter.close)
        return adapter, sdk, events

    async def upload(self, adapter, events):
        return await adapter.upload_tracked(self.path, self.path.name, events.append)

    def assert_uncertain(self, error, source=REGISTERED):
        self.assertEqual(error.code, "UploadUncertain")
        self.assertEqual(error.source_id, source)
        self.assertFalse(error.definitely_not_sent)
        self.assertNotIn(OTHER, str(error))

    async def test_confirmed_default_call_and_content_free_receipt(self):
        adapter, sdk, events = self.adapter(SimpleNamespace(id=REGISTERED))
        with patch.object(notebook.subprocess, "run", wraps=subprocess.run) as native:
            self.assertEqual(await self.upload(adapter, events), REGISTERED)
        self.assertEqual(events, ["register", REGISTERED, BODY])
        self.assertNotIn("register_file_source", vars(sdk.sources._uploader))
        packets = [json.loads(c.kwargs["input"]) for c in native.call_args_list]
        self.assertEqual(packets, [
            {"kind": "registration", "started": False, "matches": True},
            {"kind": "upload_finalize", "request": {
                "recorded": True, "valid_return": True, "same_source": True,
            }},
        ])
        for call in native.call_args_list:
            self.assertNotIn(REGISTERED.encode(), call.kwargs["input"])
            self.assertNotIn(BODY, call.kwargs["input"])

    async def test_mismatched_or_invalid_final_id_never_replays(self):
        for result in [SimpleNamespace(id=OTHER), SimpleNamespace(id=None),
                       SimpleNamespace(id=42), SimpleNamespace()]:
            with self.subTest(result=result):
                adapter, sdk, events = self.adapter(result)
                with self.assertRaises(notebook.NotebookLMError) as caught:
                    await self.upload(adapter, events)
                self.assert_uncertain(caught.exception)
                self.assertEqual(events, ["register", REGISTERED, BODY])
                self.assertNotIn("register_file_source", vars(sdk.sources._uploader))

    async def test_missing_registration_cannot_be_adopted(self):
        adapter, _, events = self.adapter(SimpleNamespace(id=OTHER), bypass=True)
        with self.assertRaises(notebook.NotebookLMError) as caught:
            await self.upload(adapter, events)
        self.assert_uncertain(caught.exception, None)
        self.assertEqual(events, [BODY])

    async def test_helper_disappears_after_body(self):
        adapter, _, events = self.adapter(SimpleNamespace(id=REGISTERED),
                                          after_body=self.binary.unlink)
        with self.assertRaises(notebook.NotebookLMError) as caught:
            await self.upload(adapter, events)
        self.assert_uncertain(caught.exception)
        self.assertEqual(events, ["register", REGISTERED, BODY])

    async def test_bad_finalize_policy_never_replays(self):
        real_run = subprocess.run
        for mode in ["exit", "stderr", "garbage", "forged", "timeout"]:
            with self.subTest(mode=mode):
                def run(args, **kwargs):
                    if json.loads(kwargs["input"])["kind"] != "upload_finalize":
                        return real_run(args, **kwargs)
                    if mode == "timeout":
                        raise subprocess.TimeoutExpired(args, 2)
                    return SimpleNamespace(
                        returncode=2 if mode == "exit" else 0,
                        stderr=b"private" if mode == "stderr" else b"",
                        stdout=b"garbage\n" if mode == "garbage" else b"confirmed\n",
                    )
                adapter, _, events = self.adapter(SimpleNamespace(
                    id=OTHER if mode == "forged" else REGISTERED))
                with patch.object(notebook.subprocess, "run", side_effect=run):
                    with self.assertRaises(notebook.NotebookLMError) as caught:
                        await self.upload(adapter, events)
                self.assert_uncertain(caught.exception)
                self.assertEqual(events, ["register", REGISTERED, BODY])

    async def test_timeout_and_network_failure_after_body_no_replay(self):
        for error, code in [(TimeoutError("private"), "timeout"),
                            (ConnectionError("private"), "network_error")]:
            error.source_id = REGISTERED
            error.stage = "upload_finalize"
            error.operation_metadata = SimpleNamespace(commit_state="unknown")
            adapter, _, events = self.adapter(error)
            with self.assertRaises(notebook.NotebookLMError) as caught:
                await self.upload(adapter, events)
            self.assertEqual(caught.exception.code, code)
            self.assertEqual(caught.exception.source_id, REGISTERED)
            self.assertFalse(getattr(caught.exception, "definitely_not_sent", False))
            self.assertEqual(events, ["register", REGISTERED, BODY])

    async def test_recorder_failure_never_sends_body(self):
        adapter, _, events = self.adapter(SimpleNamespace(id=REGISTERED))
        def refuse(source):
            events.append(source)
            raise RuntimeError("private")
        with self.assertRaises(notebook.NotebookLMError) as caught:
            await adapter.upload_tracked(self.path, self.path.name, refuse)
        self.assertEqual(caught.exception.code, "upload_registration_failed")
        self.assertTrue(caught.exception.definitely_not_sent)
        self.assertEqual(events, ["register", REGISTERED])

    async def test_cancellation_does_not_finalize_or_repeat_body(self):
        adapter, sdk, events = self.adapter(asyncio.CancelledError())
        with self.assertRaises(asyncio.CancelledError):
            await self.upload(adapter, events)
        self.assertEqual(events, ["register", REGISTERED, BODY])
        self.assertNotIn("register_file_source", vars(sdk.sources._uploader))

    async def test_source_only_compatibility_and_untracked_scope(self):
        self.binary.unlink()
        adapter, _, events = self.adapter(SimpleNamespace(id=REGISTERED))
        self.assertEqual(await self.upload(adapter, events), REGISTERED)
        self.assertEqual(events, ["register", REGISTERED, BODY])
        adapter, _, events = self.adapter(SimpleNamespace(id=OTHER))
        self.assertEqual(await adapter.upload(self.path, self.path.name), OTHER)
        self.assertEqual(events, ["register", BODY])


if __name__ == "__main__":
    unittest.main()
