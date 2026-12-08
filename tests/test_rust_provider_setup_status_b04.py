"""Executable-backed setup/status observations with no SDK auth or provider IO."""
import asyncio
import os
import shutil
import subprocess
import sys
import unittest
from contextlib import asynccontextmanager, contextmanager
from enum import Enum
from pathlib import Path
from tempfile import TemporaryDirectory
from types import ModuleType, SimpleNamespace
from unittest.mock import AsyncMock, patch

from ai_memory import notebook, publication, web_docs_background
from ai_memory.store import Store


class Role(Enum):
    OWNER = "owner"
    EDITOR = "editor"
    VIEWER = "viewer"


class SetupStatusTests(unittest.TestCase):
    def setUp(self):
        binary = os.environ.get("B04_PROVIDER_BINARY")
        if not binary:
            self.skipTest("Set B04_PROVIDER_BINARY to the built executable")
        directory = TemporaryDirectory(prefix="b04-status-")
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.binary = self.root / notebook._INVENTORY_HELPER
        shutil.copyfile(binary, self.binary)
        self.binary.chmod(0o700)
        self.db = self.root / "fixture.sqlite"
        modules = {name: ModuleType(name) for name in (
            "notebooklm", "notebooklm.exceptions", "notebooklm.types",
        )}
        modules["notebooklm.exceptions"].NotebookLimitError = type("NotebookLimitError", (Exception,), {})
        modules["notebooklm.exceptions"].NotebookNotFoundError = type("NotebookNotFoundError", (Exception,), {})
        modules["notebooklm.types"].SharePermission = Role
        modules["notebooklm.types"].share_permission_to_str = lambda role: role.value
        for context in [patch.dict(sys.modules, modules), patch.object(notebook, "__file__", str(self.root / "notebook.py"))]:
            context.start()
            self.addCleanup(context.stop)

    @contextmanager
    def sdk(self, rows, *, role=Role.EDITOR, details_id="synthetic-notebook", account="owner@example.invalid"):
        calls = []

        async def list_sources(target):
            calls.append(("list", target))
            return rows

        async def details(target):
            calls.append(("get", target))
            return SimpleNamespace(id=details_id, title="synthetic title", role=role)

        async def email():
            calls.append(("account",))
            return account

        async def create(title):
            calls.append(("create", title))
            return SimpleNamespace(id="synthetic-notebook")

        @asynccontextmanager
        async def client(_storage):
            yield SimpleNamespace(sources=SimpleNamespace(list=list_sources),
                                  notebooks=SimpleNamespace(get=details, create=create), get_account_email=email)
        with patch.object(notebook, "_stored_client", client):
            yield calls

    def inspect(self):
        return asyncio.run(notebook._inspect_notebook(None, "synthetic-notebook", bound=True))

    def bound_store(self):
        with Store(self.db) as store:
            store.set_setting("notebook_id", "synthetic-notebook")

    def test_status_default_route_native_summary(self):
        self.bound_store()
        rows = [SimpleNamespace(id="source-a", is_ready=True), SimpleNamespace(id="source-b", is_ready=False)]
        with self.sdk(rows) as calls, patch.object(notebook.subprocess, "run", wraps=subprocess.run) as native, patch.object(publication, "observe_inventory") as observe, patch.object(notebook, "_python_source_inventory", side_effect=AssertionError("portable fallback")):
            info = notebook.check_notebook_connection(self.db)["notebook"]
        self.assertEqual((info["configured"], info["connected"], info["sources"], info["ready_sources"], info["can_write"]), (True, True, 2, 1, True))
        self.assertEqual(calls, [("account",), ("list", "synthetic-notebook"), ("get", "synthetic-notebook")])
        self.assertEqual(native.call_count, 1)
        self.assertEqual(native.call_args.args[0][-1], "--summarize-setup-inventory-v1")
        self.assertNotIn(b"owner@example.invalid", native.call_args.kwargs["input"])
        self.assertNotIn(b"synthetic title", native.call_args.kwargs["input"])
        self.assertEqual(observe.call_args.args[1], [{"id":"source-a", "ready":True}, {"id":"source-b", "ready":False}])

    def test_setup_attach_default_route_and_independent_docs_result(self):
        @contextmanager
        def staged(*_):
            # The mocked storage saver never reads this nonexistent file.
            yield self.root / "no-credentials"
        with self.sdk([]) as calls, patch.object(notebook, "_brave_storage", staged), patch.object(notebook, "_save_google_login", return_value={"scope":"archive_private"}) as save, patch.object(web_docs_background, "probe_docs_login", AsyncMock(return_value={"ready":False, "code":"docs_web_auth_required"})) as docs:
            result = notebook.setup_notebook_from_brave(self.db, "attach", "synthetic-notebook")
        self.assertEqual((result["notebook"]["sources"], result["notebook"]["ready_sources"]), (0, 0))
        self.assertEqual(result["google_docs"], {"ready":False,"code":"docs_web_auth_required","enabled":False})
        self.assertEqual(calls.count(("list", "synthetic-notebook")), 1)
        save.assert_called_once()
        docs.assert_awaited_once()

    def test_malformed_or_duplicate_status_never_persists_identity(self):
        self.bound_store()
        for rows in (
            [SimpleNamespace(id="x", is_ready="true")],
            [SimpleNamespace(id="x", is_ready=1)],
            [SimpleNamespace(id="", is_ready=False)],
            [SimpleNamespace(id=None, is_ready=True)],
            [SimpleNamespace(id="x", is_ready=True), SimpleNamespace(id="x", is_ready=False)],
            {},
        ):
            with self.subTest(rows=rows), self.sdk(rows) as calls, patch.object(publication, "observe_inventory") as observe:
                with self.assertRaises(notebook.NotebookLMError):
                    notebook.check_notebook_connection(self.db)
                self.assertEqual(calls.count(("list", "synthetic-notebook")), 1)
                observe.assert_not_called()
            with Store(self.db, existing=True) as store:
                self.assertIsNone(store.get_setting("notebook_identity"))

    def test_failed_summary_after_create_does_not_retry_create(self):
        @contextmanager
        def staged(*_):
            yield self.root / "no-credentials"
        with self.sdk([SimpleNamespace(id="x", is_ready="ambiguous")]) as calls, patch.object(notebook, "_brave_storage", staged), patch.object(notebook, "_save_google_login") as save, patch.object(web_docs_background, "probe_docs_login", AsyncMock()) as docs:
            for _ in range(2):
                with self.assertRaises(notebook.NotebookLMError) as caught:
                    notebook.setup_notebook_from_brave(self.db, "create", "Synthetic")
                self.assertEqual(caught.exception.code, "notebook_create_unconfirmed")
            self.assertEqual(calls.count(("create", "Synthetic")), 1)
            save.assert_not_called()
            docs.assert_not_awaited()
        with Store(self.db, existing=True) as store:
            self.assertTrue(store.get_setting("notebook_create_pending"))
            self.assertIsNone(store.get_setting("notebook_id"))

    def test_mismatch_and_account_refusal_preserve_contract(self):
        with self.sdk([], details_id="other") as calls:
            with self.assertRaises(notebook.NotebookLMError) as caught:
                self.inspect()
            self.assertEqual(caught.exception.code, "invalid_notebook")
        with self.sdk([], account="different@example.invalid") as calls:
            with self.assertRaises(notebook.NotebookLMError) as caught:
                asyncio.run(notebook._inspect_notebook(None,"synthetic-notebook",account="owner@example.invalid"))
            self.assertEqual(caught.exception.code, "account_unverified")
            self.assertEqual(calls, [("account",)])

    def test_helper_failure_after_list_never_replays(self):
        rows = [SimpleNamespace(id="x", is_ready=True)]
        for response in [SimpleNamespace(returncode=1, stderr=b"", stdout=b""), SimpleNamespace(returncode=0, stderr=b"", stdout=b"ok|1|2\n"), SimpleNamespace(returncode=0, stderr=b"", stdout=b"ok|0|0\n")]:
            with self.subTest(response=response), self.sdk(rows) as calls, patch.object(notebook.subprocess, "run", return_value=response), patch.object(notebook, "_python_source_inventory", side_effect=AssertionError("fallback")):
                with self.assertRaises(notebook.NotebookLMError) as caught:
                    self.inspect()
                self.assertEqual(str(caught.exception), notebook._INVENTORY_UNAVAILABLE)
                self.assertEqual(calls.count(("list", "synthetic-notebook")), 1)

    def test_portable_path_agrees_for_supported_and_malformed_observations(self):
        rows = [SimpleNamespace(id="x", is_ready=False)]
        with patch.object(notebook, "_inventory_binary", return_value=None), self.sdk(rows):
            self.assertEqual(self.inspect()[0]["ready_sources"], 0)
        with patch.object(notebook, "_inventory_binary", return_value=None), self.sdk([SimpleNamespace(id="x", is_ready=1)]):
            with self.assertRaises(notebook.NotebookLMError):
                self.inspect()


class InstalledSourceSchemaTests(unittest.TestCase):
    def test_pinned_sdk_source_shape_matches_installed_summary(self):
        if os.environ.get("AI_MEMORY_REQUIRE_BUNDLED_RUNTIME") != "1":
            self.skipTest("requires the installed provider adapter")
        try:
            from notebooklm.types import Source, SourceStatus
        except ImportError:
            self.skipTest("requires the pinned installed notebooklm SDK")
        self.assertIn("site-packages", Path(notebook.__file__).parts)
        self.assertIsNotNone(notebook._inventory_binary())
        observed = [
            Source(id="fixture-a", status=SourceStatus.READY),
            Source(id="fixture-b", status=SourceStatus.PROCESSING),
        ]
        rows = [{"id": row.id, "ready": row.is_ready} for row in observed]
        with patch.object(notebook, "_python_source_inventory",
                          side_effect=AssertionError("unexpected portable summary")):
            self.assertEqual(notebook._setup_inventory_summary(rows), (2, 1))


if __name__ == "__main__":
    unittest.main()
