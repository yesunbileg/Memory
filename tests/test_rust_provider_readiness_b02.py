"""B02 offline, executable-backed readiness policy; no provider or credentials."""

import asyncio
import os
import shutil
import subprocess
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory
from types import SimpleNamespace
from unittest.mock import patch

from ai_memory import notebook


class MockSDK:
    def __init__(self, outcome):
        self.outcome = outcome
        self.sources = self
        self.opens = 0
        self.polls = []
        self.entered = asyncio.Event()

    async def __aenter__(self):
        self.opens += 1
        return self

    async def __aexit__(self, *args):
        pass

    async def wait_until_ready(self, notebook_id, source_id):
        self.polls.append((notebook_id, source_id))
        self.entered.set()
        if isinstance(self.outcome, Exception):
            raise self.outcome
        if callable(self.outcome):
            return await self.outcome()
        return self.outcome

    async def add_file(self, *args, **kwargs):
        raise AssertionError("readiness must never upload")


class ReadinessParity(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        binary = os.environ.get("B02_PROVIDER_BINARY")
        if not binary:
            self.skipTest("Set B02_PROVIDER_BINARY to the locally built executable")
        self.directory = TemporaryDirectory(prefix="b02-readiness-")
        self.addCleanup(self.directory.cleanup)
        root = Path(self.directory.name)
        self.binary = root / notebook._INVENTORY_HELPER
        shutil.copyfile(binary, self.binary)
        self.binary.chmod(0o700)
        module = patch.object(notebook, "__file__", str(root / "notebook.py"))
        module.start()
        self.addCleanup(module.stop)

    def adapter(self, outcome):
        sdk = MockSDK(outcome)
        adapter = notebook.NotebookLMAdapter("notebook", client_factory=lambda _: sdk)
        self.addAsyncCleanup(adapter.close)
        return adapter, sdk

    async def test_exact_observed_ready_default_route(self):
        adapter, sdk = self.adapter(SimpleNamespace(id="source", is_ready=True))
        with patch.object(notebook.subprocess, "run", wraps=subprocess.run) as native:
            await adapter.wait_ready("source")
        self.assertEqual(sdk.polls, [("notebook", "source")])
        self.assertEqual(native.call_count, 2)
        self.assertTrue(all(c.args[0][1] == "--provider-operation-v1" for c in native.call_args_list))
        self.assertNotIn(b'"source"', native.call_args.kwargs["input"])
        self.assertIn(b'"same_source":true', native.call_args.kwargs["input"])

    async def test_installed_sdk_source_shape_with_injected_transport(self):
        try:
            from notebooklm.types import Source, SourceStatus
        except ImportError:
            self.skipTest("installed SDK required for concrete Source shape")
        adapter, sdk = self.adapter(Source(id="source", status=SourceStatus.READY))
        await adapter.wait_ready("source")
        self.assertEqual(sdk.polls, [("notebook", "source")])

    async def test_false_and_malformed_are_distinct(self):
        for outcome, code in [
            (SimpleNamespace(id="source", is_ready=False), "not_ready"),
            (SimpleNamespace(id="other", is_ready=True), "notebooklm_error"),
            (SimpleNamespace(id="source", is_ready=1), "notebooklm_error"),
            (SimpleNamespace(is_ready=True), "notebooklm_error"),
            (SimpleNamespace(id="source"), "notebooklm_error"),
        ]:
            with self.subTest(outcome=outcome):
                adapter, sdk = self.adapter(outcome)
                with self.assertRaises(notebook.NotebookLMError) as caught:
                    await adapter.wait_ready("source")
                self.assertEqual(caught.exception.code, code)
                self.assertEqual(len(sdk.polls), 1)

    async def test_sdk_failure_categories_never_repoll(self):
        # Exact SDK isinstance projections are mocked; Rust chooses precedence.
        for index, code in [(0, "auth_required"), (2, "rate_limited"),
                            (3, "remote_missing"), (4, "processing_failed"),
                            (5, "not_ready"), (6, "timeout"), (7, "network_error")]:
            with self.subTest(code=code):
                adapter, sdk = self.adapter(RuntimeError("PRIVATE_SYNTHETIC_DIAGNOSTIC"))
                with patch.object(notebook, "_error_type_facts", return_value=[i == index for i in range(8)]), patch.object(
                    notebook, "_python_provider_error_decision", side_effect=AssertionError("fallback")
                ):
                    with self.assertRaises(notebook.NotebookLMError) as caught:
                        await adapter.wait_ready("source")
                self.assertEqual(caught.exception.code, code)
                self.assertNotIn("PRIVATE_SYNTHETIC_DIAGNOSTIC", str(caught.exception))
                self.assertEqual(len(sdk.polls), 1)

    async def test_sdk_timeout_subclass_preserves_not_ready(self):
        class MockSourceTimeout(TimeoutError):
            pass

        adapter, sdk = self.adapter(MockSourceTimeout("private diagnostic"))
        with patch.object(notebook, "_error_type_facts", return_value=[False] * 5 + [True, True, False]):
            with self.assertRaises(notebook.NotebookLMError) as caught:
                await adapter.wait_ready("source")
        self.assertEqual(caught.exception.code, "not_ready")
        self.assertEqual(len(sdk.polls), 1)

    async def test_cancellation_not_missing_or_timeout(self):
        async def pending():
            await asyncio.Event().wait()

        adapter, sdk = self.adapter(pending)
        task = asyncio.create_task(adapter.wait_ready("source"))
        await asyncio.wait_for(sdk.entered.wait(), 2)
        task.cancel()
        with self.assertRaises(asyncio.CancelledError):
            await task
        self.assertEqual(len(sdk.polls), 1)

    async def test_swallowed_cancellation_does_not_authorize_ready(self):
        async def pending():
            try:
                await asyncio.Event().wait()
            except asyncio.CancelledError:
                return SimpleNamespace(id="source", is_ready=True)

        adapter, sdk = self.adapter(pending)
        task = asyncio.create_task(adapter.wait_ready("source"))
        await asyncio.wait_for(sdk.entered.wait(), 2)
        task.cancel()
        with self.assertRaises(asyncio.CancelledError):
            await task
        self.assertEqual(len(sdk.polls), 1)

    async def test_outer_timeout_and_late_ready(self):
        async def pending():
            try:
                await asyncio.Event().wait()
            except asyncio.CancelledError:
                return SimpleNamespace(id="source", is_ready=True)

        # Execute the actual native start and assert its budget, then shorten
        # only the synthetic wait so deadline tests take milliseconds.
        original = notebook._native_provider_response
        def short_budget(facts, allowed):
            result = original(facts, allowed)
            if facts.get("request", {}).get("phase") == "start":
                self.assertEqual(result, b"wait|125000\n")
                return b"wait|20\n"
            return result

        adapter, sdk = self.adapter(pending)
        with patch.object(notebook, "_native_provider_response", side_effect=short_budget):
            with self.assertRaises(notebook.NotebookLMError) as caught:
                await adapter.wait_ready("source")
        self.assertEqual(caught.exception.code, "timeout")
        self.assertEqual(len(sdk.polls), 1)

    async def test_invalid_admission_and_broken_helper_before_connect(self):
        adapter, sdk = self.adapter(SimpleNamespace(id="source", is_ready=True))
        with self.assertRaises(notebook.NotebookLMError):
            await adapter.wait_ready("")
        self.assertEqual(sdk.opens, 0)
        with patch.object(notebook.subprocess, "run", return_value=SimpleNamespace(returncode=2, stdout=b"", stderr=b"")):
            with self.assertRaises(notebook.NotebookLMError):
                await adapter.wait_ready("source")
        self.assertEqual(sdk.opens, 0)
        self.assertEqual(sdk.polls, [])

    async def test_helper_disappears_after_dispatch_no_replay(self):
        async def vanish():
            self.binary.unlink()
            return SimpleNamespace(id="source", is_ready=True)

        adapter, sdk = self.adapter(vanish)
        with self.assertRaises(notebook.NotebookLMError):
            await adapter.wait_ready("source")
        self.assertEqual(len(sdk.polls), 1)

    async def test_source_only_compatibility(self):
        self.binary.unlink()
        adapter, sdk = self.adapter(SimpleNamespace(is_ready=True))
        await adapter.wait_ready("source")
        self.assertEqual(len(sdk.polls), 1)
