"""Single-launcher explicit repair through the installed command, not private IPC."""

import hashlib
import json
import os
import shutil
import struct
import subprocess
from pathlib import Path

import pytest

from ai_memory.native import _ordinary_launcher_bytes


@pytest.mark.skipif(os.name != "posix", reason="requires an installed Linux native pair")
@pytest.mark.parametrize("scenario", ("paired_only", "owned_discovery", "owned_paired"))
def test_installed_repair_after_a_move_does_not_start_python_or_override_discovery(tmp_path, scenario):
    bin_dir = os.environ.get("AI_MEMORY_PAIRED_WHEEL_BIN")
    if not bin_dir:
        pytest.skip("requires an installed native pairing wheel")
    installed = Path(bin_dir).resolve(strict=True)
    cli = installed / "ai-memory"
    helper = installed / "memory-rust-native-discovery"
    archive = tmp_path / "archive.sqlite"
    profile = tmp_path / "config"
    root = profile / "chromium" / "NativeMessagingHosts"
    extension = "a" * 32
    origin = f"chrome-extension://{extension}/"
    env = {**os.environ, "HOME": str(tmp_path), "XDG_CONFIG_HOME": str(profile)}
    env.pop("PYTHONPATH", None)

    def run(*args, custom_env=None, body=None):
        result = subprocess.run(
            list(map(str, args)),
            cwd=tmp_path,
            env=env if custom_env is None else custom_env,
            input=body,
            capture_output=True,
            check=False,
            timeout=15,
        )
        assert result.returncode == 0, (result.stdout, result.stderr, result.returncode)
        assert not result.stderr
        return result.stdout

    run(cli, "--db", archive, "init")
    connect = (
        cli,
        "--db",
        archive,
        "connect",
        "--browser",
        "chromium",
        "--extension-id",
        extension,
    )
    report = json.loads(run(*connect))
    descriptor = Path(report["connection_file"])
    pairing = json.loads(descriptor.read_bytes())
    archive_id = pairing["archive_instance_id"]
    manifest = root / f"{pairing['native_host']}.json"
    host = Path(json.loads(manifest.read_bytes())["path"])
    discovery_manifest = root / f"org.ai_memory.connect_{extension}.json"
    discovery = Path(json.loads(discovery_manifest.read_bytes())["path"])
    if scenario == "paired_only":
        discovery_manifest.unlink()

    previous_home = tmp_path / "former-bin"
    previous_home.mkdir(mode=0o700)
    older = previous_home / helper.name
    shutil.copy2(helper, older)
    digest = hashlib.sha256(older.read_bytes()).hexdigest()
    # Start from the exact generated legacy Rust form, with a launcher target
    # that is no longer at its previous installation path.
    old = _ordinary_launcher_bytes(
        [
            str(older),
            "--ordinary-native-stdio",
            "paired",
            digest,
            str(installed / "python"),
            str(archive),
            archive_id,
            origin,
        ]
    )
    target = discovery if scenario == "owned_discovery" else host
    if scenario == "owned_discovery":
        old = discovery.read_bytes().replace(os.fsencode(helper), os.fsencode(older))
        assert os.fsencode(older) in old
    target.write_bytes(old)
    older.unlink()
    unchanged = (descriptor, manifest, host if target == discovery else discovery)
    if scenario != "paired_only":
        unchanged += (discovery_manifest,)
    stable = [(p.stat().st_ino, p.read_bytes()) for p in unchanged]

    poison = tmp_path / "python-sentinel"
    poison.mkdir(mode=0o700)
    (poison / "sitecustomize.py").write_text("import os\nos._exit(72)\n")
    armed = {**env, "PYTHONPATH": str(poison)}
    repaired = json.loads(run(*connect, "--repair-native", custom_env=armed))
    assert repaired == {**report, "auto_connect": scenario != "paired_only"}
    assert [(p.stat().st_ino, p.read_bytes()) for p in unchanged] == stable
    assert discovery_manifest.exists() == (scenario != "paired_only")
    assert os.fsencode(helper) in target.read_bytes() and old != target.read_bytes()
    if scenario != "paired_only":
        # An exact repair must be a no-op, including both launchers.
        all_paths = (*unchanged, target)
        unchanged_now = [(p.stat().st_ino, p.read_bytes()) for p in all_paths]
        assert json.loads(run(*connect, "--repair-native", custom_env=armed)) == repaired
        assert [(p.stat().st_ino, p.read_bytes()) for p in all_paths] == unchanged_now
    frame = json.dumps({"op": "check", "archive_instance_id": archive_id}).encode()
    reply = run(host, origin, custom_env=armed, body=struct.pack("=I", len(frame)) + frame)
    assert struct.unpack("=I", reply[:4])[0] == len(reply) - 4
    assert json.loads(reply[4:])["archive_instance_id"] == archive_id

    if scenario == "owned_discovery":
        frame = b'{"op":"discover"}'
        reply = run(target, origin, custom_env=armed, body=struct.pack("=I", len(frame)) + frame)
        assert struct.unpack("=I", reply[:4])[0] == len(reply) - 4
        found = json.loads(reply[4:])
        assert found["archive_instance_id"] == archive_id
