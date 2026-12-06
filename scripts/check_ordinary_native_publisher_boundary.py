"""Generated native launcher: local Rust vs publication-dependent compatibility."""

import argparse
import json
import os
import shutil
import struct
import subprocess
import sys
import tempfile
from pathlib import Path

from check_isolated_bound_append import snapshot

# Instrument only the isolated child process startup; before the intercepted
# worker request the actual compatibility host and publisher scheduler run.
OBSERVE = """
from pathlib import Path
import json, os, stat, subprocess, sys

with open(os.environ["MEMORY_BOUNDARY_AUDIT"], "a", encoding="utf-8") as log:
    log.write(json.dumps(["python-started"]) + "\\n")

class InterceptOnlyPublishWorker(subprocess.Popen):
    def __new__(cls, args, *more, **opts):
        if list(args[1:3]) == ["-m", "ai_memory.auto_publish"]:
            assert len(args) == 7 and args[0] == sys.executable
            assert opts["start_new_session"] is True
            fd = int(args[4])
            assert opts["pass_fds"] == (fd,)
            assert stat.S_ISREG(os.fstat(fd).st_mode)
            stat_file = os.stat(args[3], follow_symlinks=False)
            assert (stat_file.st_dev, stat_file.st_ino) == tuple(map(int, args[5:]))
            from ai_memory.store import Store
            with Store(Path(args[3]), existing=True) as store:
                assert store.connection.execute("SELECT count(*) FROM messages").fetchone()[0] == 2
            with open(os.environ["MEMORY_BOUNDARY_AUDIT"], "a", encoding="utf-8") as log:
                log.write(json.dumps(["durable-commit-before-worker", int(fd >= 0)]) + "\\n")
            raise OSError("disposable fixture stops before provider/remote effects")
        return super().__new__(cls)

subprocess.Popen = InterceptOnlyPublishWorker
"""


def packet(archive, external_id):
    text = "Synthetic native capture Монгол 🦀"
    return {
        "source": "chatgpt-web",
        "adapter": "chatgpt-web",
        "archive_instance_id": archive,
        "conversations": [
            {
                "externalId": external_id,
                "title": "Native boundary fixture",
                "provider": "openai",
                "updatedAt": 1700000000456,
                "metadata": {
                    "url": "https://chatgpt.com/c/" + external_id,
                    "accountId": "synthetic-account",
                    "capturePrincipal": ["synthetic-user", "synthetic-account"],
                },
                "messages": [
                    {
                        "role": "user",
                        "content": text,
                        "createdAt": 1700000000123,
                        "metadata": {"id": "synthetic-message"},
                        "parts": [{"id": "p-1", "type": "text", "text": text}],
                    }
                ],
            }
        ],
    }


def without_checkpoint_rowids(state):
    version, schema, tables = state
    return (
        version,
        schema,
        {
            **tables,
            "checkpoints": sorted(row[1:] for row in tables["checkpoints"]),
        },
    )


def run(binary):
    if sys.platform != "linux" or os.geteuid() == 0:
        raise RuntimeError("Run the ordinary protected owner witness as non-root on Linux")
    from ai_memory.ingest import save_packet
    from ai_memory.store import Store

    checkout = Path(__file__).resolve().parent.parent
    with tempfile.TemporaryDirectory(prefix="memory-native-publisher-boundary-") as directory:
        root = Path(directory)
        app = root / "lib"
        package = app / "ai_memory"
        shutil.copytree(
            checkout / "src/ai_memory", package, ignore=shutil.ignore_patterns("__pycache__")
        )
        shutil.copy2(binary, package / "memory-rust-native-discovery")
        # Even a failed/omitted observer cannot launch real publication.
        scheduler = package / "auto_publish.py"
        scheduler_source = scheduler.read_text()
        entrypoint = 'if __name__ == "__main__":\n    main(*sys.argv[1:])'
        assert scheduler_source.count(entrypoint) == 1
        scheduler.write_text(
            scheduler_source.replace(
                entrypoint, 'if __name__ == "__main__":\n    raise SystemExit(88)'
            )
        )
        env = {**os.environ, "PYTHONPATH": str(app), "XDG_CONFIG_HOME": str(root / "config")}
        db, oracle, audit = (
            root / name for name in ("app.sqlite", "oracle.sqlite", "audit.ndjson")
        )
        result = subprocess.run(
            [
                sys.executable,
                "-m",
                "ai_memory",
                "--db",
                str(db),
                "connect",
                "--extension-id",
                "a" * 32,
                "--browser",
                "chromium",
            ],
            env=env,
            cwd=root,
            capture_output=True,
            check=True,
            timeout=20,
        )
        receipt = json.loads(result.stdout)
        connection = json.loads(Path(receipt["connection_file"]).read_text())
        archive = connection["archive_instance_id"]
        path = root / "config/chromium/NativeMessagingHosts" / (connection["native_host"] + ".json")
        manifest = json.loads(path.read_text())
        launcher = Path(manifest["path"])
        assert "--ordinary-native-stdio" in launcher.read_text()
        origin = manifest["allowed_origins"][0]
        shutil.copyfile(db, oracle)
        oracle.chmod(0o600)

        (app / "sitecustomize.py").write_text(OBSERVE)
        trap = root / "unavailable/ai_memory"
        trap.mkdir(parents=True, mode=0o700)
        (trap / "__init__.py").touch()
        (trap / "native.py").write_text("raise SystemExit(73)\n")

        def capture(value, *, child_available, expected_error=None):
            payload = json.dumps(value, ensure_ascii=False).encode("utf-8")
            audit.write_text("")
            child = subprocess.run(
                [launcher, origin],
                input=struct.pack("=I", len(payload)) + payload,
                env={
                    **env,
                    "PYTHONPATH": str(app if child_available else trap.parent),
                    "MEMORY_BOUNDARY_AUDIT": str(audit),
                },
                cwd=root,
                capture_output=True,
                timeout=20,
            )
            events = [json.loads(line) for line in audit.read_text().splitlines()]
            assert not child.stderr
            if expected_error == "no-ack":
                assert (child.returncode, child.stdout) == (75, b"")
                return events
            assert child.returncode == 0 and len(child.stdout) > 4, (child.returncode, events)
            assert struct.unpack("=I", child.stdout[:4])[0] == len(child.stdout) - 4
            return json.loads(child.stdout[4:]), events

        local = packet(archive, "first-local-thread")
        # Synthetic binding on both sides, explicitly not authorized to wake.
        for location in (db, oracle):
            with Store(location, existing=True) as store:
                store.set_setting("notebook_id", "synthetic-notebook")
                store.set_setting("tui_auto_sync", False)
        first, events = capture(local, child_available=True)
        assert first["created"] == 1 and events == []
        with Store(oracle, existing=True) as store:
            assert first == save_packet(store, local)
        assert snapshot(db) == snapshot(oracle)
        replay, events = capture(local, child_available=False)
        assert replay["unchanged"] == 1 and events == []
        with Store(oracle, existing=True) as store:
            assert replay == save_packet(store, local)
        native_replay, portable_replay = snapshot(db), snapshot(oracle)
        assert without_checkpoint_rowids(native_replay) == without_checkpoint_rowids(
            portable_replay
        )
        (native_clock,) = native_replay[2]["checkpoints"]
        (portable_clock,) = portable_replay[2]["checkpoints"]
        assert (
            native_clock[1].startswith("message-version:")
            and native_clock[1:] == portable_clock[1:]
        )
        # Python's INSERT OR REPLACE rewrites the physical receipt row ID,
        # without changing the key or clock; native verified replay leaves it.
        assert portable_clock[0] == native_clock[0] + 1
        print("ORDINARY_NATIVE_REPLAY_CHECKPOINT_ROWID_DIFF_CONFIRMED", flush=True)

        # Once subscribed to actual publication, removing compatibility no
        # longer gives an equivalent receipt or transaction, even for this
        # same fully supported capture envelope.
        for location in (db, oracle):
            with Store(location, existing=True) as store:
                store.set_setting("tui_auto_sync", True)
        active = packet(archive, "second-local-thread")
        before = snapshot(db)
        assert capture(active, child_available=False, expected_error="no-ack") == []
        assert snapshot(db) == before
        reply, events = capture(active, child_available=True)
        assert reply["created"] == 1 and events == [
            ["python-started"],
            ["durable-commit-before-worker", 1],
        ]
        with Store(oracle, existing=True) as store:
            assert reply == save_packet(store, active)
        assert without_checkpoint_rowids(snapshot(db)) == without_checkpoint_rowids(
            snapshot(oracle)
        )

        replay, events = capture(active, child_available=True)
        assert replay["unchanged"] == 1 and events == [["python-started"]]
        with Store(oracle, existing=True) as store:
            assert replay == save_packet(store, active)
        assert without_checkpoint_rowids(snapshot(db)) == without_checkpoint_rowids(
            snapshot(oracle)
        )
        print("ORDINARY_NATIVE_PUBLISHER_BOUNDARY_PASS", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("native_host_binary", type=Path)
    run(parser.parse_args().native_host_binary.resolve(strict=True))
