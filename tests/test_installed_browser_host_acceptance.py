"""Black-box synthetic browser native host acceptance for an installed paired wheel.

Set AI_MEMORY_PAIRED_WHEEL_BIN to the wheel's installed bin directory and run
pytest with a private --basetemp outside /tmp. Set
AI_MEMORY_BROWSER_REQUIRE_NATIVE_CONNECT=1 for the native cutover gate.
"""

import json
import os
import sqlite3
import struct
import subprocess
from contextlib import closing
from pathlib import Path

import pytest


@pytest.mark.parametrize(
    ("browser", "folder"),
    [
        ("brave", "BraveSoftware/Brave-Browser"),
        ("chrome", "google-chrome"),
        ("chromium", "chromium"),
    ],
)
@pytest.mark.parametrize("preassigned_identity", [False, True])
@pytest.mark.parametrize("preexisting_hosts", [False, True])
def test_paired_wheel_connect_and_browser_stdio(
    tmp_path, browser, folder, preassigned_identity, preexisting_hosts
):
    installed = os.environ.get("AI_MEMORY_PAIRED_WHEEL_BIN")
    if not installed:
        pytest.skip("requires installed paired wheel")
    cli = Path(installed) / "ai-memory"
    shim = cli.with_name("ai-memory-python")
    assert cli.read_bytes()[:4] == b"\x7fELF" and shim.is_file()
    db = tmp_path / "sample archive Ω.sqlite"
    profile = tmp_path / "scratch-profile"
    env = {**os.environ, "HOME": str(tmp_path), "XDG_CONFIG_HOME": str(profile)}
    env.pop("PYTHONPATH", None)

    sentinel = tmp_path / "sentinel"
    sentinel.mkdir()
    receipt = sentinel / "python-entry"
    (sentinel / "sitecustomize.py").write_text(
        "import os\n"
        "if os.environ.get('TEST_EXPECT_NO_PYTHON') == '1':\n"
        "    os._exit(72)\n"
        "with open(os.environ['TEST_PYTHON_ENTRY_MARKER'], 'ab') as out:\n"
        "    out.write(b'python started\\n')\n"
    )
    armed = {**env, "PYTHONPATH": str(sentinel), "TEST_PYTHON_ENTRY_MARKER": str(receipt)}

    require_native = os.environ.get("AI_MEMORY_BROWSER_REQUIRE_NATIVE_CONNECT") == "1"

    def invoke(args, name, data=None):
        selected_env = (
            armed
            if name == "connect" and not require_native
            else {**armed, "TEST_EXPECT_NO_PYTHON": "1"}
        )
        proc = subprocess.run(
            list(map(str, args)),
            env=selected_env,
            cwd=tmp_path,
            input=data,
            capture_output=True,
            timeout=15,
        )
        assert proc.returncode == 0, (name, proc.stdout, proc.stderr)
        assert not proc.stderr, proc.stderr.decode(errors="replace")
        return proc.stdout

    subprocess.run(
        [str(cli), "--db", str(db), "init"],
        env=env,
        cwd=tmp_path,
        capture_output=True,
        check=True,
        timeout=10,
    )
    if preassigned_identity:
        # Exercise a known preexisting identity independently of init behavior.
        with closing(sqlite3.connect(db)) as seed, seed:
            seed.execute(
                "INSERT OR REPLACE INTO settings(key,value) VALUES('archive_instance_id',?)",
                (json.dumps("2" * 32),),
            )
    hosts_dir = profile / folder / "NativeMessagingHosts"
    def stat_identity(path):
        s = path.lstat()
        return s.st_dev, s.st_ino, s.st_mode, s.st_uid
    if preexisting_hosts:
        hosts_dir.mkdir(mode=0o700, parents=True)
        unrelated = hosts_dir / "unrelated.product.json"
        unrelated.write_bytes(b'{"unrelated":true}\n')
        unrelated.chmod(0o600)
        original = stat_identity(hosts_dir), stat_identity(unrelated), unrelated.read_bytes()
        assert not list(hosts_dir.glob("org.ai_memory.*"))
    ext = "a" * 32
    registry = db.with_name(db.name + ".files") / "native" / ext
    assert not registry.exists()
    origin = f"chrome-extension://{ext}/"
    output = invoke(
        [cli, "--db", db, "connect", "--extension-id", ext, "--browser", browser],
        "connect",
    )
    if require_native:
        assert not receipt.exists()
    else:
        assert receipt.read_bytes() == b"python started\n"
    if preexisting_hosts:
        assert (stat_identity(hosts_dir), stat_identity(unrelated), unrelated.read_bytes()) == original
    report = json.loads(output)
    descriptor = Path(report["connection_file"])
    assert report == {
        "connection_file": str(descriptor),
        "transport": "native",
        "browser": browser,
        "auto_connect": True,
    }
    binding = json.loads(descriptor.read_bytes())
    archive = binding["archive_instance_id"]
    if preassigned_identity:
        assert archive == "2" * 32
    with closing(sqlite3.connect(db)) as verification:
        assert verification.execute(
            "SELECT value FROM settings WHERE key='archive_instance_id'"
        ).fetchone() == (json.dumps(archive),)
    manifests = profile / folder / "NativeMessagingHosts"
    paired = json.loads((manifests / (binding["native_host"] + ".json")).read_bytes())
    discover = json.loads((manifests / f"org.ai_memory.connect_{ext}.json").read_bytes())
    assert paired["allowed_origins"] == discover["allowed_origins"] == [origin]
    assert descriptor.stat().st_mode & 0o777 == 0o600
    if require_native:
        # An exact repeat must preserve the artifacts without starting Python.
        artifacts = [
            descriptor,
            Path(paired["path"]),
            Path(discover["path"]),
            *manifests.glob("*.json"),
        ]
        before = [(p.read_bytes(), p.stat().st_ino) for p in artifacts]
        repeated = subprocess.run(
            [str(cli), "--db", str(db), "connect", "--extension-id", ext, "--browser", browser],
            env={**armed, "TEST_EXPECT_NO_PYTHON": "1"},
            cwd=tmp_path,
            capture_output=True,
            timeout=15,
            check=True,
        )
        assert not receipt.exists()
        assert json.loads(repeated.stdout) == report
        assert [(p.read_bytes(), p.stat().st_ino) for p in artifacts] == before

    def request(manifest, operation, name, request_origin=origin):
        launcher = Path(manifest["path"])
        assert launcher.stat().st_mode & 0o777 == 0o700
        payload = json.dumps(operation).encode()
        assert "--ordinary-native-stdio" in launcher.read_text()
        raw = invoke([launcher, request_origin], name, struct.pack("=I", len(payload)) + payload)
        assert struct.unpack("=I", raw[:4])[0] == len(raw[4:])
        return json.loads(raw[4:])

    identity = {"status": "ok", "service": "ai-memory", "schema": 2, "archive_instance_id": archive}
    assert request(discover, {"op": "discover"}, "discover") == identity
    packet = {"op": "check", "archive_instance_id": archive}
    assert request(paired, packet, "check") == identity
    assert request(paired, {**packet, "archive_instance_id": "0" * 32}, "wrong-archive") == {
        "error": "archive_changed"
    }
    assert request(
        discover,
        {"op": "discover"},
        "wrong-origin",
        request_origin=f"chrome-extension://{'b' * 32}/",
    ) == {"error": "unauthorized"}
    with closing(sqlite3.connect(db)) as snapshot:
        before_empty = tuple(snapshot.iterdump())
    for adapter in ("chatgpt-web", "claude-web"):
        assert request(
            paired,
            {
                "adapter": adapter,
                "source": adapter,
                "archive_instance_id": archive,
                "conversations": [],
            },
            f"empty-{adapter}",
        ) == {"conversations": 0, "created": 0, "updated": 0, "unchanged": 0}
    with closing(sqlite3.connect(db)) as snapshot:
        assert tuple(snapshot.iterdump()) == before_empty

    capture = {
        "adapter": "chatgpt-web",
        "source": "chatgpt-web",
        "archive_instance_id": archive,
        "conversations": [
            {
                "externalId": "synthetic-browser",
                "provider": "openai",
                "metadata": {
                    "url": "https://chatgpt.com/c/synthetic-browser",
                    "accountId": "account-1",
                    "capturePrincipal": ["user-1", "account-1"],
                },
                "messages": [
                    {
                        "role": "user",
                        "content": "synthetic browser acceptance",
                        "metadata": {"id": "synthetic-msg"},
                        "parts": [
                            {"id": "p-1", "type": "text", "text": "synthetic browser acceptance"}
                        ],
                    }
                ],
            }
        ],
    }
    assert request(paired, capture, "capture") == {
        "conversations": 1,
        "created": 1,
        "updated": 0,
        "unchanged": 0,
    }
    assert request(paired, capture, "replay") == {
        "conversations": 1,
        "created": 0,
        "updated": 0,
        "unchanged": 1,
    }
    with closing(sqlite3.connect(db)) as snapshot:
        assert snapshot.execute("SELECT count(*) FROM conversations").fetchone() == (1,)
        assert snapshot.execute("SELECT count(*) FROM messages").fetchone() == (1,)
