"""Check the symlinked shell launcher without a real archive or network."""

import json
import shutil
import subprocess
import sys
from pathlib import Path

import pytest

LAUNCHER = Path(__file__).resolve().parents[1] / "scripts/mem"


@pytest.fixture
def launcher_checkout(tmp_path):
    repo = tmp_path / "Memory Checkout"
    scripts = repo / "scripts"
    scripts.mkdir(parents=True)
    shutil.copy2(LAUNCHER, scripts / "mem")
    user_bin = tmp_path / "user bin"
    user_bin.mkdir()
    launcher = user_bin / "mem"
    launcher.symlink_to(scripts / "mem")
    other = tmp_path / "other place"
    other.mkdir()
    # Fail immediately if the launcher attempts to resolve dependencies.
    uv = user_bin / "uv"
    uv.write_text("#!/bin/sh\necho 'unexpected uv invocation' >&2\nexit 85\n")
    uv.chmod(0o755)
    env = {
        "HOME": str(tmp_path),
        "PATH": f"{user_bin}:/usr/bin:/bin",
        "UV_OFFLINE": "1",
        "UV_CACHE_DIR": str(tmp_path / "empty cache"),
    }
    return repo, launcher, other, env


def test_installed_tui_uses_checkout_python_offline_from_any_directory(launcher_checkout):
    repo, launcher, other, env = launcher_checkout
    bin_dir = repo / ".venv/bin"
    bin_dir.mkdir(parents=True)
    (bin_dir / "python").symlink_to(sys.executable)
    (repo / "mem.py").write_text(
        "import json, sys\nfrom pathlib import Path\n"
        "print(json.dumps([str(Path.cwd()), sys.executable, sys.argv]))\n"
    )

    result = subprocess.run(
        [launcher, "--db", "relative archive.sqlite", "--ask-mode"],
        cwd=other,
        env=env,
        capture_output=True,
        text=True,
        check=True,
        timeout=10,
    )

    assert json.loads(result.stdout) == [
        str(other),
        str(bin_dir / "python"),
        [str(repo / "mem.py"), "--db", "relative archive.sqlite", "--ask-mode"],
    ]
    assert not result.stderr


def test_missing_environment_points_at_explicit_install(launcher_checkout):
    repo, launcher, other, env = launcher_checkout
    result = subprocess.run(
        [launcher], cwd=other, env=env, capture_output=True, text=True, timeout=10
    )

    assert result.returncode == 1
    assert "uv sync --frozen" in result.stderr
    assert str(repo) in result.stderr
    assert "unexpected uv invocation" not in result.stderr


def test_background_sync_preserves_checkout_archive_and_argv(launcher_checkout):
    repo, launcher, other, env = launcher_checkout
    bin_dir = repo / ".venv/bin"
    bin_dir.mkdir(parents=True)
    cli = bin_dir / "ai-memory"
    cli.write_text('#!/bin/sh\nprintf \'%s\\n\' "$PWD" "$@"\n')
    cli.chmod(0o755)

    result = subprocess.run(
        [launcher, "--background-sync"],
        cwd=other,
        env=env,
        capture_output=True,
        text=True,
        check=True,
        timeout=10,
    )

    assert result.stdout.splitlines() == [
        str(other),
        "--db",
        str(repo / "data/conversations.sqlite"),
        "sync",
        "--automatic",
    ]
    assert not result.stderr


def test_checkout_mem_prefers_installed_rust_executable(launcher_checkout):
    import os

    binary = os.environ.get("AI_MEMORY_NATIVE_ONLY_MEM_BIN")
    if not binary:
        pytest.skip("Set AI_MEMORY_NATIVE_ONLY_MEM_BIN to the installed Linux Rust mem")
    repo, launcher, other, env = launcher_checkout
    bin_dir = repo / ".venv/bin"
    bin_dir.mkdir(parents=True)
    (bin_dir / "mem").symlink_to(Path(binary).absolute())
    (bin_dir / "python").symlink_to(sys.executable)
    (repo / "mem.py").write_text("raise SystemExit('unexpected Python checkout launcher')\n")
    result = subprocess.run(
        [launcher, "--mem-native-launcher-protocol"],
        cwd=other,
        env=env,
        capture_output=True,
        check=False,
        timeout=5,
    )
    assert (result.returncode, result.stdout, result.stderr) == (
        0,
        b"memory-rust-mem-launcher-v1\n",
        b"",
    )
    assert not (other / "data").exists() and not (repo / "data").exists()


def test_portable_editable_mem_does_not_probe_other_script(launcher_checkout):
    repo, launcher, other, env = launcher_checkout
    bin_dir = repo / ".venv/bin"
    bin_dir.mkdir(parents=True)
    (bin_dir / "python").symlink_to(sys.executable)
    installed = bin_dir / "mem"
    installed.write_text("#!/bin/sh\necho 'incorrect portable exec' >&2\nexit 72\n")
    installed.chmod(0o755)
    (repo / "mem.py").write_text("print('portable checkout')\n")
    answer = subprocess.run(
        [launcher], cwd=other, env=env, capture_output=True, check=True, timeout=5
    )
    assert answer.stdout == b"portable checkout\n" and not answer.stderr
