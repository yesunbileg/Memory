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


def _probe_environment(home: Path) -> dict[str, str]:
    """Keep verification subprocesses independent of the user environment."""
    return {"PATH": os.defpath, "LC_ALL": "C.UTF-8", "HOME": str(home)}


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
        env=_probe_environment(path.parent),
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
            env=_probe_environment(directory),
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


def _probe_reconciliation(binary: Path, directory: Path) -> None:
    for evidence, expected in (([0, 1], 1), ([1, 2], None), ([1, 3], None)):
        result = subprocess.run(
            [binary, "--reconcile-receipt"],
            input=json.dumps({"version": 1, "evidence": evidence}).encode("ascii"),
            cwd=directory,
            env=_probe_environment(directory),
            capture_output=True,
            check=False,
            timeout=2,
        )
        if (result.returncode, result.stderr) == (0, b"") and result.stdout == (
            f'{{"candidate":{json.dumps(expected)},"version":1}}\n'.encode("ascii")
        ):
            continue
        raise ValueError("The bundled reconciliation planner did not follow its protocol")


def _probe_inventory(binary: Path, directory: Path) -> None:
    # Sparse Drive metadata is ready but must not restore a recorded hold.
    packet = (
        b'{"version":1,"facts":[[true,0],[false,1],[true,1],[true,2]],"groups":[[0],[1],[2],[3]]}'
    )
    result = subprocess.run(
        [binary, "--inventory-readiness"],
        input=packet,
        cwd=directory,
        env=_probe_environment(directory),
        capture_output=True,
        check=False,
        timeout=2,
    )
    if (result.returncode, result.stdout, result.stderr) != (
        0,
        b'{"recover":[true,false,false,false],"states":[2,1,2,0],"version":1}\n',
        b"",
    ):
        raise ValueError("The bundled inventory planner did not follow its protocol")


def _probe_queue_order(binary: Path, directory: Path) -> None:
    # Recovery before a child upload, and a missing revision holds its siblings.
    result = subprocess.run(
        [binary, "--queue-order"],
        input=(
            b'{"version":1,"jobs":[[0,0,false,true],[1,0,true,true],'
            b"[2,7,false,true],[0,8,false,true]]}"
        ),
        cwd=directory,
        env=_probe_environment(directory),
        capture_output=True,
        check=False,
        timeout=2,
    )
    if (result.returncode, result.stdout, result.stderr) != (
        0,
        b'{"order":[2,1],"version":1}\n',
        b"",
    ):
        raise ValueError("The bundled sync queue planner did not follow its protocol")


def _probe_mask_rendering(binary: Path, directory: Path) -> None:
    result = subprocess.run(
        [binary, "--render-mask-shape"],
        input=b"MSK1\x05\x00\x00\x00\x01\x00\x00\x00\r\x02\x00\x00\x00\n",
        cwd=directory,
        env=_probe_environment(directory),
        capture_output=True,
        check=False,
        timeout=2,
    )
    if (result.returncode, result.stdout, result.stderr) != (0, b"*\r\n**", b""):
        raise ValueError("The bundled mask renderer did not follow its protocol")


def _probe_dispatch_and_yaml(binary: Path, directory: Path) -> None:
    probes = (
        (
            "--dispatch-journal",
            b'{"version":1,"phase":"dispatch","stage":0,"now_bits":4607182418800017408,'
            b'"deadline_bits":4611686018427387904,"registered":false,"changed":false,'
            b'"review":false,"hold":false}',
            b'{"action":"defer","version":1}\n',
        ),
        (
            "--dispatch-journal",
            b'{"version":1,"phase":"failure","disposition":2,'
            b'"now_bits":4607182418800017408,"attempts":0}',
            b'{"action":"retry_stop","attempts":1,"next_bits":4629418941960159232,"version":1}\n',
        ),
        (
            "--inventory-journal",
            b'{"version":1,"missing":[[0,1],[0,1],[1,2],[2,3]],"recovery":[[1,2,2],[2,1,2],[3,2,2]]}',
            b'{"absence_actions":[2,0,3,0],"recovery_actions":[1,0,3],"version":1}\n',
        ),
        (
            "--validate-simple-password",
            b"password='synthetic-example'",
            b"simple-password-v1 sensitive\n",
        ),
        (
            "--validate-bounded-assignments",
            b"Authorization: Bearer synthetic-token-value",
            b"bounded-assignment-v1 sensitive\n",
        ),
        (
            "--mask-bounded-assignments",
            b"password='synthetic-example'\r\n",
            b"ARM1\x0a\x00\x00\x00\x1b\x00\x00\x00\x11\x00\x00\x00" + b"*" * 17,
        ),
        (
            "--mask-provider-assignment-tail",
            b"PAQ1\x00\x00\x00\x00password='ghp_AbCdEfGhIjKlMnOpQrSt'\n",
            b'PAM1$\x00\x00\x00PRM1\x0a\x00\x00\x00"\x00\x00\x00'
            + b"*" * 24
            + b'ARM1\x0a\x00\x00\x00"\x00\x00\x00\x18\x00\x00\x00'
            + b"*" * 24,
        ),
        (
            "--render-mask-shapes",
            b"BMS1\x02\x00\x00\x00\x05\x00\x00\x00\x02\x00\x00\x00"
            b"\x01\x00\x00\x00\r\x02\x00\x00\x00\n\x04\x00\x00\x00"
            b"\x01\x00\x00\x00\x03\x00\x00\x00\n",
            b"*\r\n*****\n",
        ),
        (
            "--mask-pem-tail",
            b"-----BEGIN PRIVATE KEY-----\r\nabc\n-----END PRIVATE KEY-----",
            b"KPM1\x1b\x00\x00\x00!\x00\x00\x00\x06\x00\x00\x00\r\n***\n",
        ),
        (
            "--prove-no-entropy-runs",
            b"EPR1LLLDSSSS",
            b"EPC1",
        ),
        (
            "--mask-env-profile",
            b"API_KEY='synthetic-token'\n",
            b"EVM1\x09\x00\x00\x00\x18\x00\x00\x00" + b"*" * 15,
        ),
        (
            "--mask-json-credentials",
            b'{"api_key":"synthetic-token"}',
            b"JVM1\x0c\x00\x00\x00\x1b\x00\x00\x00" + b"*" * 15,
        ),
        (
            "--mask-yaml-profile",
            b"api_key: 'synthetic-token'\n",
            b"YVM1\x0a\x00\x00\x00\x19\x00\x00\x00" + b"*" * 15,
        ),
        (
            "--mask-mixed-profiles",
            b"`\x60\x60env\nAPI_KEY='synthetic-token'\n`\x60\x60\n\n"
            b"`\x60\x60yaml\nsecret: 'synthetic-value'\n`\x60\x60",
            b"MVM1\x10\x00\x00\x00\x1f\x00\x00\x00"
            + b"*" * 15
            + b"7\x00\x00\x00F\x00\x00\x00"
            + b"*" * 15,
        ),
        (
            "--validate-google-cookie",
            b"SID=synthetic-cookie-fixture",
            b"cookie-guard-v1 sensitive\n",
        ),
        (
            "--mask-provider-cookie-tail",
            b"PCQ1\x00\x00\x00\x00SID=synthetic-cookie-fixture ghp_AbCdEfGhIjKlMnOpQrSt",
            b"PCM1$\x00\x00\x00PRM1\x1d\x00\x00\x005\x00\x00\x00"
            + b"*" * 24
            + b"CRM1\x04\x00\x00\x00\x1c\x00\x00\x00\x18\x00\x00\x00"
            + b"*" * 24,
        ),
        (
            "--mask-provider-cookie-tail",
            b"PCQ2\x00\x00\x00\x00?token=synthetic-query "
            b"SID=synthetic-cookie-fixture ghp_AbCdEfGhIjKlMnOpQrSt",
            b"PCM2$\x00\x00\x00(\x00\x00\x00PRM14\x00\x00\x00L\x00\x00\x00"
            + b"*" * 24
            + b"CRM1\x1b\x00\x00\x003\x00\x00\x00\x18\x00\x00\x00"
            + b"*" * 24
            + b"QRM1\x07\x00\x00\x00\x16\x00\x00\x00\x0f\x00\x00\x00"
            + b"*" * 15,
        ),
        (
            "--mask-google-cookie-tail",
            b"SID=synthetic-cookie-fixture",
            b"CRM1\x04\x00\x00\x00\x1c\x00\x00\x00\x18\x00\x00\x00" + b"*" * 24,
        ),
        (
            "--mask-provider-tail",
            b"ghp_AbCdEfGhIjKlMnOpQrSt",
            b"PRM1\x00\x00\x00\x00\x18\x00\x00\x00" + b"*" * 24,
        ),
        (
            "--mask-provider-url-tail",
            b"PVQ1https://user:synthetic-token@host.invalid ghp_AbCdEfGhIjKlMnOpQrSt",
            b"PVM1$\x00\x00\x00PRM1*\x00\x00\x00B\x00\x00\x00"
            + b"*" * 24
            + b"URM1\x0d\x00\x00\x00\x1c\x00\x00\x00\x0f\x00\x00\x00"
            + b"*" * 15,
        ),
        (
            "--validate-provider-token",
            b"ghp_AbCdEfGhIjKlMnOpQrSt",
            b"provider-guard-v1 sensitive\n",
        ),
        (
            "--validate-pem-key",
            b"-----BEGIN PRIVATE KEY-----\nSYNTHETIC\n-----END PRIVATE KEY-----",
            b"pem-guard-v1 sensitive\n",
        ),
        (
            "--validate-yaml-secret-default",
            b'password:\n  default: "synthetic-test-value"\n',
            b"yaml-guard-v1 sensitive\n",
        ),
    )
    for mode, writer, expected in probes:
        result = subprocess.run(
            [binary, mode],
            input=writer,
            cwd=directory,
            env=_probe_environment(directory),
            capture_output=True,
            check=False,
            timeout=2,
        )
        if (result.returncode, result.stdout, result.stderr) != (0, expected, b""):
            raise ValueError("The bundled archive policy did not follow its protocol")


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
                    _probe_reconciliation(binary, path.parent)
                    _probe_inventory(binary, path.parent)
                    _probe_queue_order(binary, path.parent)
                    _probe_mask_rendering(binary, path.parent)
                    _probe_dispatch_and_yaml(binary, path.parent)
    except (OSError, sqlite3.Error, subprocess.TimeoutExpired) as error:
        raise ValueError("Cannot verify the bundled sync clock protocol") from error


_NATIVE_HELPERS = {
    "AI_MEMORY_BUILD_NATIVE_NOTEBOOKLM": (
        "memory-rust-notebooklm",
        "--notebooklm-protocol",
        b"memory-rust-notebooklm-v1\n",
    ),
    "AI_MEMORY_BUILD_NATIVE_DOCS": (
        "memory-rust-docs",
        "--docs-protocol",
        b"memory-rust-docs-v1 unicode=15.0.0\n",
    ),
    "AI_MEMORY_BUILD_NATIVE_MAINTENANCE": (
        "memory-rust-maintenance",
        "--maintenance-protocol",
        b"memory-rust-maintenance-backup-v1\n",
    ),
    "AI_MEMORY_BUILD_NATIVE_PROVIDER_ADAPTER": (
        "memory-rust-provider-adapter",
        "--provider-adapter-protocol",
        b"memory-rust-provider-adapter-v1\n",
    ),
    "AI_MEMORY_BUILD_NATIVE_INGEST": (
        "memory-rust-ingest",
        "--hook-route-protocol",
        b"memory-rust-hook-route-v1\n",
    ),
    "AI_MEMORY_BUILD_NATIVE_CODEX_FIRST": (
        "memory-rust-codex-first",
        "--codex-first-protocol",
        b"memory-rust-codex-first-v1\n",
    ),
    "AI_MEMORY_BUILD_NATIVE_CLI": (
        "memory-rust-cli",
        "--package-cli-protocol",
        b"memory-rust-cli-v7\n",
    ),
    "AI_MEMORY_BUILD_NATIVE_HOST": (
        "memory-rust-native-discovery",
        "--native-discovery-protocol",
        b"memory-rust-native-discovery-v1\n",
    ),
    "AI_MEMORY_BUILD_NATIVE_MCP": ("memory-rust-mcp", "--mcp-protocol", b"memory-rust-mcp-v1\n"),
    "AI_MEMORY_BUILD_NATIVE_TERMINAL": (
        "memory-rust-terminal",
        "--terminal-protocol",
        b"memory-rust-terminal 7\n",
    ),
}


def _inventory_library(source: str, directory: Path) -> Path:
    library = Path(source).resolve(strict=True)
    if not library.is_file():
        raise ValueError("Cannot verify the bundled inventory library")
    with library.open("rb") as stream:
        header = stream.read(20)
    if header[:7] != b"\x7fELF\x02\x01\x01" or header[16:20] != b"\x03\x00\x3e\x00":
        raise ValueError("Bundled inventory library is not a Linux x86-64 shared ELF")
    probe = """
import ctypes as c
import sys
lib = c.CDLL(sys.argv[1])
version = lib.memory_inventory_abi_v1
version.argtypes = ()
version.restype = c.c_uint64
plan = lib.memory_inventory_plan_v1
plan.argtypes = (c.c_uint64,) * 8
plan.restype = c.c_uint64
facts = (5, 24, 16, 1, 2, 4, 26)
if version() != 0x4d454d494e560001:
    sys.exit(1)
if tuple(plan(i, *facts) for i in range(7)) != (7, 8, 16, 1, 2, 4, 16):
    sys.exit(1)
if plan(7, *facts) != 0xffffffffffffffff or plan(0, 0, 0, 0, 0, 0, 0, 0) != 0xffffffffffffffff:
    sys.exit(1)
recover = getattr(lib, "memory_inventory_recover_v1", None)
if recover is not None:
    recover.argtypes = (c.c_uint64,) * 4
    recover.restype = c.c_uint64
    if recover(4, 8, 0, 0) != 3 or recover(4, 8, 4, 0) != 0xfffffffffffffffe:
        sys.exit(1)
reconcile = getattr(lib, "memory_inventory_reconcile_v1", None)
if reconcile is not None:
    reconcile.argtypes = (c.c_uint64,) * 9
    reconcile.restype = c.c_uint64
    title = 7 | (1 << 49)
    mask = 4 | (1 << 49)
    if reconcile(0, 50, 1, 2, title, 0, 0, 0, 0) != mask:
        sys.exit(1)
    if reconcile(1, 50, 1, 2, title, mask, 4, 0, 0) != 2:
        sys.exit(1)
    if reconcile(1, 50, 1, 2, title, 4, 4, 0, 0) != 0xffffffffffffffff:
        sys.exit(1)
    if reconcile(1, 50, 1, 2, title, mask, 4, 0, 1 << 49) != 0xfffffffffffffffe:
        sys.exit(1)
print("memory-rust-inventory-abi-v1")
"""
    try:
        result = subprocess.run(
            [sys.executable, "-I", "-c", probe, library],
            cwd=directory,
            env=_probe_environment(directory),
            stdin=subprocess.DEVNULL,
            capture_output=True,
            check=False,
            timeout=2,
        )
    except (OSError, subprocess.TimeoutExpired):
        raise ValueError("Cannot verify the bundled inventory library") from None
    if (result.returncode, result.stdout, result.stderr) != (
        0,
        b"memory-rust-inventory-abi-v1\n",
        b"",
    ):
        raise ValueError("Bundled inventory library did not follow its ABI")
    return library


def _executable(source: str) -> Path:
    binary = Path(source).resolve(strict=True)
    if not binary.is_file():
        raise ValueError("The bundled helper is not an executable ELF binary")
    with binary.open("rb") as stream:
        if stream.read(4) != b"\x7fELF" or not os.access(binary, os.X_OK):
            raise ValueError("The bundled helper is not an executable ELF binary")
    return binary


def _probe_sibling(binary: Path, argument: str, expected: bytes, directory: Path) -> None:
    try:
        result = subprocess.run(
            [binary, argument],
            cwd=directory,
            env=_probe_environment(directory),
            stdin=subprocess.DEVNULL,
            capture_output=True,
            timeout=2,
            check=False,
        )
    except (OSError, subprocess.TimeoutExpired):
        raise ValueError("Cannot verify the bundled helper protocol") from None
    if (result.returncode, result.stdout, result.stderr) != (0, expected, b""):
        raise ValueError("The bundled helper did not follow its protocol")

    if argument == "--mcp-protocol":
        fixture = b'{"version":1,"segments":[[]],"references":[[0,["' + b"0" * 64 + b'"]]]}'
        try:
            evidence = subprocess.run(
                [binary, "--project-heading-citations-v1"],
                cwd=directory,
                env=_probe_environment(directory),
                input=fixture,
                capture_output=True,
                check=False,
                timeout=2,
            )
        except (OSError, subprocess.TimeoutExpired):
            raise ValueError("Cannot verify the bundled citation protocol") from None
        if (evidence.returncode, evidence.stdout, evidence.stderr) != (
            0,
            b'{"groups":[[]],"version":1}\n',
            b"",
        ):
            raise ValueError("The bundled citation projector did not follow its protocol")


class CustomBuildHook(BuildHookInterface):
    def initialize(self, version, build_data):
        standalone_command = os.environ.get("AI_MEMORY_BUILD_NATIVE_COMMAND") == "1"
        standalone_mem = os.environ.get("AI_MEMORY_BUILD_NATIVE_MEM") == "1"
        # Only explicitly built candidate wheels can opt into the new host
        # entry. Old package host paths and repair remain supported.
        native_connect = os.environ.get("AI_MEMORY_BUILD_NATIVE_CONNECT") == "1"
        if self.target_name != "wheel":
            return
        if version != "standard":
            if standalone_command or standalone_mem or native_connect:
                raise ValueError("A native command wheel requires a non-editable build")
            return
        if standalone_command and not os.environ.get("AI_MEMORY_BUILD_NATIVE_CLI"):
            raise ValueError("A native command wheel requires the verified native CLI binary")
        if standalone_mem and not os.environ.get("AI_MEMORY_BUILD_NATIVE_TERMINAL"):
            raise ValueError("A native mem wheel requires the verified native terminal binary")
        if native_connect and not (
            standalone_command and os.environ.get("AI_MEMORY_BUILD_NATIVE_HOST")
        ):
            raise ValueError(
                "A native connect wheel requires the verified native browser host and CLI"
            )
        configured = os.environ.get("AI_MEMORY_BUILD_SYNC_CLOCK")
        inventory = os.environ.get("AI_MEMORY_BUILD_NATIVE_INVENTORY_LIB")
        siblings = [
            (source, *contract)
            for key, contract in _NATIVE_HELPERS.items()
            if (source := os.environ.get(key))
        ]
        if not configured and not siblings and not inventory:
            return
        if sys.platform != "linux" or platform.machine() != "x86_64":
            raise ValueError("Bundled native executables are built for Linux x86-64")
        if configured:
            binary = _executable(configured)
            _check_protocol(binary, Path(self.root))
            build_data["force_include"][str(binary)] = "ai_memory/memory-rust-sync-clock"
            if standalone_command:
                with tempfile.TemporaryDirectory(prefix="memory-first-owner-probe-") as isolated:
                    _probe_sibling(
                        binary, "--raw-publication-protocol",
                        b"memory-policy4-portable-publication-v1\n", Path(isolated),
                    )
                build_data["shared_scripts"][str(binary)] = "memory-rust-sync-owner"
        with tempfile.TemporaryDirectory(prefix="memory-native-probe-") as isolated:
            if inventory:
                library = _inventory_library(inventory, Path(isolated))
                build_data["force_include"][str(library)] = "ai_memory/memory-rust-inventory.so"
            for source, name, probe, response in siblings:
                binary = _executable(source)
                selected = str(binary)
                if selected in build_data["force_include"]:
                    raise ValueError("A binary cannot satisfy multiple bundled helper roles")
                _probe_sibling(binary, probe, response, Path(isolated))
                if name == "memory-rust-codex-first":
                    _probe_sibling(
                        binary,
                        "--opencode-json-protocol",
                        b"memory-rust-opencode-json-v1\n",
                        Path(isolated),
                    )
                if name == "memory-rust-mcp":
                    _probe_sibling(
                        binary,
                        "--citation-worker-v1",
                        b"memory-rust-citation-worker-v1\n",
                        Path(isolated),
                    )
                    _probe_sibling(
                        binary,
                        "--local-read-worker-v1",
                        b"memory-rust-local-read-worker-v1\n",
                        Path(isolated),
                    )
                if name == "memory-rust-terminal":
                    for capability in (
                        "archive-search",
                        "command-palette",
                        "owned-sync",
                        "help-terminal",
                        "local-flow",
                        "local-connect",
                        "citation-picker",
                        "configured-connect",
                        "configured-flow",
                    ):
                        _probe_sibling(
                            binary,
                            f"--{capability}-protocol",
                            f"memory-rust-{capability} {2 if capability == 'configured-flow' else 1}\n".encode(),
                            Path(isolated),
                        )
                    if standalone_mem:
                        _probe_sibling(
                            binary,
                            "--mem-native-launcher-protocol",
                            b"memory-rust-mem-launcher-v1\n",
                            Path(isolated),
                        )
                        build_data["shared_scripts"][selected] = "mem"
                if name == "memory-rust-native-discovery":
                    _probe_sibling(
                        binary,
                        "--browser-account-plan-protocol",
                        b"memory-rust-browser-account-plan-v1\n",
                        Path(isolated),
                    )
                    _probe_sibling(
                        binary,
                        "--isolated-native-protocol",
                        b"memory-rust-isolated-native-stdio-v1\n",
                        Path(isolated),
                    )
                    if native_connect:
                        _probe_sibling(
                            binary,
                            "--ordinary-connect-fresh-protocol",
                            b"memory-rust-ordinary-connect-fresh-v1\n",
                            Path(isolated),
                        )
                        build_data["shared_scripts"][selected] = name
                build_data["force_include"][selected] = f"ai_memory/{name}"
                if standalone_command and name == "memory-rust-cli":
                    _probe_sibling(
                        binary,
                        "--native-launcher-protocol",
                        b"ai-memory-native-launcher-v4\n",
                        Path(isolated),
                    )
                    build_data["shared_scripts"][selected] = "ai-memory"
                if standalone_command and name == "memory-rust-mcp":
                    _probe_sibling(
                        binary,
                        "--mcp-isolated-protocol",
                        b"memory-rust-mcp-isolated-v1\n",
                        Path(isolated),
                    )
                    build_data["shared_scripts"][selected] = "memory-rust-mcp-isolated"
        build_data["pure_python"] = False
        build_data["tag"] = "py3-none-linux_x86_64"
