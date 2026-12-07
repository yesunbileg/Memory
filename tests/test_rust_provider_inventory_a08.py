"""Offline executable parity for the A08 NotebookLM inventory policy."""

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
        import asyncio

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
                inventory = await adapter.list_sources()
                with self.assertRaisesRegex(notebook.NotebookLMError, "invalid or repeated"):
                    notebook.validate_source_inventory(inventory)
            finally:
                await adapter.close()

        with patch.object(
            notebook, "_python_source_inventory", side_effect=AssertionError("fallback")
        ):
            asyncio.run(exercise())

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
