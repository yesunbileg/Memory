import importlib.util
import platform
import shutil
import subprocess
import sys
import types
from pathlib import Path

import pytest

native_wheel = pytest.mark.skipif(
    sys.platform != "linux" or platform.machine() != "x86_64",
    reason="native wheel requires Linux x86-64",
)


def load_hook(monkeypatch):
    # The hook's build-system dependency is not installed into the test environment.
    name = "hatchling.builders.hooks.plugin.interface"
    interface = types.ModuleType(name)
    interface.BuildHookInterface = object
    monkeypatch.setitem(sys.modules, name, interface)
    path = Path(__file__).resolve().parents[1] / "hatch_build.py"
    spec = importlib.util.spec_from_file_location("memory_build_hook", path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module.CustomBuildHook


@native_wheel
def test_native_wheel_rejects_an_unrelated_executable(monkeypatch):
    hook = load_hook(monkeypatch)()
    hook.target_name = "wheel"
    hook.root = str(Path(__file__).resolve().parents[1])
    monkeypatch.setenv("AI_MEMORY_BUILD_SYNC_CLOCK", shutil.which("true"))
    data = {"force_include": {}}
    with pytest.raises(ValueError):
        hook.initialize("standard", data)
    assert data == {"force_include": {}}


def test_portable_wheel_does_not_require_a_helper(monkeypatch):
    hook = load_hook(monkeypatch)()
    hook.target_name = "wheel"
    hook.root = str(Path(__file__).resolve().parents[1])
    monkeypatch.delenv("AI_MEMORY_BUILD_SYNC_CLOCK", raising=False)
    data = {"force_include": {}}
    hook.initialize("standard", data)
    assert data == {"force_include": {}}


@native_wheel
def test_native_wheel_accepts_real_release_helper(monkeypatch):
    import os

    helper = os.environ.get("AI_MEMORY_RUST_LIVE_SYNC_TEST_BIN")
    if not helper:
        pytest.skip("requires the built live sync clock")
    hook = load_hook(monkeypatch)()
    hook.target_name = "wheel"
    hook.root = str(Path(__file__).resolve().parents[1])
    monkeypatch.setenv("AI_MEMORY_BUILD_SYNC_CLOCK", helper)
    data = {"force_include": {}}
    hook.initialize("standard", data)
    assert data == {
        "force_include": {str(Path(helper).resolve()): "ai_memory/memory-rust-sync-clock"},
        "pure_python": False,
        "tag": "py3-none-linux_x86_64",
    }


@native_wheel
def test_native_wheel_rejects_a_fixed_response_clock(tmp_path, monkeypatch):
    cc = shutil.which("cc")
    if not cc:
        pytest.skip("requires a C compiler for the synthetic ELF")
    source = tmp_path / "fixed.c"
    source.write_text(
        "#include <stdio.h>\n"
        "#include <string.h>\n"
        "int main(int argc, char **argv) {\n"
        "  if (argc != 4) return 1;\n"
        '  puts(!strcmp(argv[3], "auto") ? "idle" : "unchanged");\n'
        "  return 0;\n"
        "}\n"
    )
    fake = tmp_path / "memory-rust-sync-clock"
    subprocess.run([cc, source, "-o", fake], check=True, timeout=10)
    hook = load_hook(monkeypatch)()
    hook.target_name = "wheel"
    hook.root = str(Path(__file__).resolve().parents[1])
    monkeypatch.setenv("AI_MEMORY_BUILD_SYNC_CLOCK", str(fake))
    data = {"force_include": {}}
    with pytest.raises(ValueError, match="did not follow its protocol"):
        hook.initialize("standard", data)
    assert data == {"force_include": {}}
