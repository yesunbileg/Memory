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
