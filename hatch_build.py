"""Include the already built Rust scheduler in the Linux distribution wheel."""

import json
import os
import platform
import sqlite3
import subprocess
import sys
import tempfile
from contextlib import contextmanager
from importlib import import_module, util
from pathlib import Path

from hatchling.builders.hooks.plugin.interface import BuildHookInterface


@contextmanager
def _probe_store(root: Path):
    # The Store and privacy policy need only the stdlib. Load them from this
    # build's sources without modifying sys.path or using an installed package.
    name = "_ai_memory_wheel_probe"
    package = root / "src" / "ai_memory"
    spec = util.spec_from_file_location(
        name, package / "__init__.py", submodule_search_locations=[str(package)]
    )
    module = util.module_from_spec(spec)
    sys.modules[name] = module
    try:
        spec.loader.exec_module(module)
        yield import_module(f"{name}.store").Store, import_module(f"{name}.privacy").MASKING_POLICY
    finally:
        for key in tuple(sys.modules):
            if key == name or key.startswith(f"{name}."):
                del sys.modules[key]


def _probe(binary: Path, path: Path, policy: int, mode: str, expected: bytes) -> None:
    result = subprocess.run(
        [binary, path, str(policy), mode],
        cwd=path.parent,
        env={"PATH": os.defpath, "LC_ALL": "C.UTF-8", "HOME": str(path.parent)},
        stdin=subprocess.DEVNULL,
        capture_output=True,
        check=False,
        timeout=2,
    )
    if (result.returncode, result.stdout, result.stderr) != (0, expected, b""):
        raise ValueError("The bundled sync clock did not follow its protocol")


def _probe_cleanup(binary: Path, directory: Path) -> None:
    predecessor = {"id": "old", "owned": True, "present": True, "replacement": False}
    for links, expected in (
        ([], {"status": "ok", "steps": [{"kind": "verify_delete_then_detach", "id": "old"}]}),
        (
            [{"source_id": "new", "expected_document_id": "doc", "observed_document_id": None}],
            {"status": "hold", "reason": "unverified_replacement_link"},
        ),
    ):
        result = subprocess.run(
            [binary, "--plan-cleanup"],
            input=json.dumps({"predecessors": [predecessor], "drive_links": links}).encode("ascii"),
            cwd=directory,
            env={"PATH": os.defpath, "LC_ALL": "C.UTF-8", "HOME": str(directory)},
            capture_output=True,
            check=False,
            timeout=2,
        )
        try:
            if (
                not result.returncode
                and not result.stderr
                and json.loads(result.stdout) == expected
            ):
                continue
        except (UnicodeError, ValueError):
            pass
        raise ValueError("The bundled sync planner did not follow its protocol")


def _check_protocol(binary: Path, root: Path) -> None:
    # Only a trusted, locally built artifact should be supplied: the hook runs
    # it to check compatibility, not to attest its origin or commit.
    try:
        with _probe_store(root) as (store_type, policy):
            with tempfile.TemporaryDirectory(prefix="memory-native-wheel-") as tmp:
                path = Path(tmp) / "probe.sqlite"
                with store_type(path) as store:
                    store.set_setting("tui_auto_sync", True)
                    store.set_setting("notebook_id", "fixture-notebook")
                    _probe(binary, path, policy, "auto", b"idle\n")
                    _probe(binary, path, policy, "prepare", b"unchanged\n")
                    with store.connection:
                        store.connection.execute(
                            """INSERT INTO segments(id,state,revision,created_at)
                               VALUES('probe','open',1,'2026-01-01')"""
                        )
                    _probe(binary, path, policy, "auto", b"due 0.0\n")
                    _probe(binary, path, policy, "prepare", b"prepare\n")
                    _probe_cleanup(binary, path.parent)
    except (OSError, sqlite3.Error, subprocess.TimeoutExpired) as error:
        raise ValueError("Cannot verify the bundled sync clock protocol") from error


class CustomBuildHook(BuildHookInterface):
    def initialize(self, version, build_data):
        configured = os.environ.get("AI_MEMORY_BUILD_SYNC_CLOCK")
        if not configured or self.target_name != "wheel" or version != "standard":
            return
        if sys.platform != "linux" or platform.machine() != "x86_64":
            raise ValueError("The bundled sync clock is built for Linux x86-64")
        binary = Path(configured).resolve(strict=True)
        with binary.open("rb") as source:
            if source.read(4) != b"\x7fELF" or not os.access(binary, os.X_OK):
                raise ValueError("The bundled sync clock is not an executable ELF binary")
        _check_protocol(binary, Path(self.root))
        build_data["force_include"][str(binary)] = "ai_memory/memory-rust-sync-clock"
        build_data["pure_python"] = False
        build_data["tag"] = "py3-none-linux_x86_64"
