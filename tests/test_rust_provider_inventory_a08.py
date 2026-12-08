"""Offline executable parity for the A08 NotebookLM inventory policy."""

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


def outcome(validate, value):
    try:
        return ("ok", validate(value) is value)
    except notebook.NotebookLMError as error:
        return (error.code, str(error), error.source_id)


class InventoryParity(unittest.TestCase):
    def setUp(self):
        binary = os.environ.get("A08_PROVIDER_BINARY")
        if not binary:
            self.skipTest("Set A08_PROVIDER_BINARY to the locally built executable")
        self.directory = TemporaryDirectory(prefix="a08-inventory-")
        self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name)
        self.binary = self.root / notebook._INVENTORY_HELPER
        shutil.copyfile(binary, self.binary)
        self.binary.chmod(0o700)
        module = patch.object(notebook, "__file__", str(self.root / "notebook.py"))
        module.start()
        self.addCleanup(module.stop)

    def test_real_native_parity(self):
        cases = [
            None,
            {},
            (),
            "not a list",
            [],
            [None],
            [{}],
            [{"id": 0}],
            [{"id": True}],
            [{"id": ""}],
            [{"id": " "}],
            [{"id": "\0"}],
            [{"id": "é"}, {"id": "e\u0301"}],
            [{"id": "\ud800"}, {"id": "\ud801"}],
            [{"id": "\ud800"}, {"id": "\ud800"}],
            [{"id": "🦀"}, {"id": "🦀"}],
            [{"id": "a"}, {"id": "b", "title": object()}],
            [{"id": "x"}, {"id": "x", "ready": False}],
            [{"id": str(i)} for i in range(1000)],
        ]
        with patch.object(
            notebook, "_python_source_inventory", wraps=notebook._python_source_inventory
        ) as legacy:
            for case in cases:
                expected = outcome(legacy._mock_wraps, case)
                self.assertEqual(outcome(notebook.validate_source_inventory, case), expected)
            legacy.assert_not_called()

    def test_native_wire_is_only_ids_and_fixed_output(self):
        record = {
            "id": "sample",
            "title": "SYNTHETIC_PRIVATE_TITLE",
            "account": "SYNTHETIC_ACCOUNT",
        }
        wire = notebook._inventory_wire([record])
        self.assertEqual(wire, b'["73616d706c65"]')
        result = subprocess.run(
            [self.binary, "--validate-inventory-v1"], input=wire, capture_output=True
        )
        self.assertEqual((result.returncode, result.stdout, result.stderr), (0, b"valid\n", b""))

    def test_fake_adapter_inventory_integration(self):
        class SDK:
            async def __aenter__(self):
                return self

            async def __aexit__(self, *args):
                pass

            @property
            def sources(self):
                return self

            async def list(self, notebook_id, *, strict):
                assert strict is True
                return [SimpleNamespace(id="same", title="fake", is_ready=True)] * 2

        async def exercise():
            adapter = notebook.NotebookLMAdapter("fake", client_factory=lambda _: SDK())
            try:
                with self.assertRaisesRegex(notebook.NotebookLMError, "invalid or repeated"):
                    await adapter.list_sources()
            finally:
                await adapter.close()

        with patch.object(
            notebook, "_python_source_inventory", side_effect=AssertionError("fallback")
        ):
            asyncio.run(exercise())

    def test_strict_sdk_default_read_uses_native_metadata_admission(self):
        private_title = "SYNTHETIC_PRIVATE_TITLE"
        private_document = "SYNTHETIC_PRIVATE_DOCUMENT"
        rows = [
            SimpleNamespace(id="a", title=private_title, is_ready=True),
            SimpleNamespace(id="b", title=None, is_ready=False, drive_document_id=private_document),
        ]
        calls = []

        class SDK:
            sources = property(lambda self: self)

            async def __aenter__(self):
                return self

            async def __aexit__(self, *args):
                pass

            async def list(self, notebook_id, *, strict):
                calls.append((notebook_id, strict))
                return rows

        async def exercise():
            adapter = notebook.NotebookLMAdapter("fake", client_factory=lambda _: SDK())
            try:
                return await adapter.list_sources()
            finally:
                await adapter.close()

        with patch.object(notebook, "_stored_client", side_effect=AssertionError("real auth")), patch.object(
            notebook, "_python_source_inventory", side_effect=AssertionError("fallback")
        ), patch.object(notebook.subprocess, "run", wraps=subprocess.run) as native:
            self.assertEqual(asyncio.run(exercise()), [
                {"id": "a", "title": private_title, "ready": True},
                {"id": "b", "title": None, "ready": False, "drive_document_id": private_document},
            ])
            self.assertEqual(calls, [("fake", True)])
            self.assertEqual(native.call_count, 1)
            self.assertEqual(native.call_args.args[0][1], "--validate-sdk-inventory-v1")
            wire = native.call_args.kwargs["input"]
            self.assertNotIn(private_title.encode(), wire)
            self.assertNotIn(private_document.encode(), wire)

    def test_strict_sdk_read_never_returns_partial_or_malformed_list(self):
        valid = SimpleNamespace(id="a", title="synthetic", is_ready=True)
        cases = [
            (iter([valid]), "not a source list"),
            ([valid, SimpleNamespace(id="b", title="synthetic", is_ready=1)], "invalid source metadata"),
            ([valid, SimpleNamespace(id="b", title={}, is_ready=True)], "invalid source metadata"),
            ([valid, SimpleNamespace(id="b", title="synthetic", is_ready=True, drive_document_id=False)], "invalid source metadata"),
            ([valid, SimpleNamespace(id="", title="synthetic", is_ready=True)], "invalid or repeated"),
        ]
        for response, expected in cases:
            with self.subTest(expected=expected):
                calls = []

                class SDK:
                    sources = property(lambda self: self)

                    async def __aenter__(self):
                        return self

                    async def __aexit__(self, *args):
                        pass

                    async def list(self, notebook_id, *, strict, calls=calls, response=response):
                        calls.append(strict)
                        return response

                async def exercise(expected=expected):
                    adapter = notebook.NotebookLMAdapter("fake", client_factory=lambda _: SDK())
                    try:
                        with self.assertRaisesRegex(notebook.NotebookLMError, expected):
                            await adapter.list_sources()
                    finally:
                        await adapter.close()

                asyncio.run(exercise())
                self.assertEqual(calls, [True])

    def test_mock_sdk_error_facts_rate_limit_auth_and_partial_refusal(self):
        # The real SDK is not needed for this transport fixture: the pinned
        # SDK exception-type projection is the mocked authenticated boundary.
        # Actual Rust precedence, native executable and Python return path run.
        class MockFailure(Exception):
            pass

        for code, fact in [("rate_limited", 2), ("auth_required", 0), ("notebooklm_error", None)]:
            calls = []
            error = MockFailure("SYNTHETIC_PRIVATE_DIAGNOSTIC")

            class SDK:
                sources = property(lambda self: self)

                async def __aenter__(self):
                    return self

                async def __aexit__(self, *args):
                    pass

                async def list(self, notebook_id, *, strict, calls=calls, error=error):
                    calls.append(strict)
                    raise error

            async def exercise(code=code):
                adapter = notebook.NotebookLMAdapter("fake", client_factory=lambda _: SDK())
                try:
                    with self.assertRaises(notebook.NotebookLMError) as caught:
                        await adapter.list_sources()
                    self.assertEqual(caught.exception.code, code)
                    self.assertNotIn("SYNTHETIC_PRIVATE_DIAGNOSTIC", str(caught.exception))
                finally:
                    await adapter.close()

            facts = [i == fact for i in range(8)]
            with self.subTest(code=code), patch.object(notebook, "_error_type_facts", return_value=facts), patch.object(
                notebook, "_python_provider_error_decision", side_effect=AssertionError("fallback")
            ), patch.object(notebook.subprocess, "run", wraps=subprocess.run) as native:
                asyncio.run(exercise())
                self.assertEqual(calls, [True])
                self.assertEqual(native.call_count, 1)
                self.assertEqual(native.call_args.args[0][1], "--provider-operation-v1")
                self.assertNotIn(b"SYNTHETIC_PRIVATE_DIAGNOSTIC", native.call_args.kwargs["input"])

    def test_native_read_failure_never_falls_back_after_dispatch(self):
        inventory = [{"id": "a", "title": "synthetic", "ready": True}]
        with patch.object(notebook.subprocess, "run", return_value=SimpleNamespace(returncode=2, stdout=b"", stderr=b"")), patch.object(
            notebook, "_python_source_inventory", side_effect=AssertionError("fallback")
        ):
            with self.assertRaisesRegex(notebook.NotebookLMError, "unavailable"):
                notebook._validate_sdk_inventory(inventory)
        # Genuine absent helper (source-only install) uses the same full list.
        self.binary.unlink()
        self.assertIs(notebook._validate_sdk_inventory(inventory), inventory)
        with self.assertRaisesRegex(notebook.NotebookLMError, "invalid source metadata"):
            notebook._validate_sdk_inventory([dict(inventory[0], ready=1)])

    def test_absent_and_out_of_domain_compatibility(self):
        class ID(str):
            pass

        case = [{"id": ID("abc")}]
        with patch.object(
            notebook, "_python_source_inventory", wraps=notebook._python_source_inventory
        ) as legacy:
            self.assertIs(notebook.validate_source_inventory(case), case)
            with patch.object(notebook, "_INVENTORY_MAX_WIRE", 4):
                self.assertIs(notebook.validate_source_inventory([{"id": "abc"}])[0]["id"], "abc")
            self.binary.unlink()
            self.assertEqual(notebook.validate_source_inventory([]), [])
            self.assertEqual(legacy.call_count, 3)

    def test_broken_present_helper_fails_closed(self):
        for result in [
            SimpleNamespace(returncode=2, stdout=b"valid\n", stderr=b""),
            SimpleNamespace(returncode=0, stdout=b"unknown\n", stderr=b""),
            SimpleNamespace(returncode=0, stdout=b"valid\n", stderr=b"synthetic diagnostic"),
        ]:
            with patch.object(notebook.subprocess, "run", return_value=result):
                with self.assertRaisesRegex(notebook.NotebookLMError, "unavailable"):
                    notebook.validate_source_inventory([])
        self.binary.chmod(0o777)
        with self.assertRaisesRegex(notebook.NotebookLMError, "unavailable"):
            notebook.validate_source_inventory([])


if __name__ == "__main__":
    unittest.main()
