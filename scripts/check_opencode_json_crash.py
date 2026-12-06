"""Exercise the OpenCode graph witness and fault seams against pure Python."""

import argparse
import json
import os
import subprocess
import tempfile
import time
from pathlib import Path

from check_isolated_bound_append import snapshot
from check_wheel_opencode_collect import collect, fixture, sqlite_fixture, sqlite_turn, turn, write

HELPER = "import_writer::opencode_json_rollout::crash_opencode_append_helper"


def run(binary, legacy, work, sqlite_donor=None, decode_binary=None):
    from ai_memory.collectors import collect as normalize
    from ai_memory.rust_opencode_json import _closed_sqlite_witness, _graph_witness, _native_records
    from ai_memory.rust_sync_finish_cleanup import _seal_packet
    from ai_memory.store import Store

    with tempfile.TemporaryDirectory(prefix="memory-opencode-crash-", dir=work) as temp:
        root = Path(temp)
        if sqlite_donor is not None:
            source = sqlite_fixture(root / "private-sqlite", sqlite_donor)
            witness = _closed_sqlite_witness
            transient = source.with_name("opencode.db-journal")
        else:
            storage, source, meta, first = fixture(root)
            witness = _graph_witness
            transient = first.parent / "prt_transient.json"
        oracle = root / "oracle"
        relative = Path("data/conversations.sqlite")
        for cwd in (root, oracle):
            (cwd / "data").mkdir(mode=0o700, parents=True)
        with Store(root / relative) as archive:
            archive.set_setting("opencode_crash_test_only", "fixture-only")
        (oracle / relative).write_bytes((root / relative).read_bytes())
        (oracle / relative).chmod(0o600)
        for cwd in (root, oracle):
            result, _ = collect(legacy, cwd, source)
            assert result["imported_conversations"] == 1
        before = snapshot(root / relative)
        assert before == snapshot(oracle / relative)
        previous, _ = witness(source)
        if sqlite_donor is not None:
            sqlite_turn(source, sqlite_donor, 2)
        else:
            meta["time"]["updated"] = 4000
            write(source, meta)
            turn(storage, "two", 3000, "Strict append")

        def launch(wait_after=False):
            stamp, sha = witness(source)
            db_path = root / relative
            db = db_path.stat()
            normalized = normalize("opencode", source, "local")
            if decode_binary is not None:
                executable = _seal_packet(decode_binary.read_bytes(), "test-opencode-executable")
                try:
                    os.fchmod(executable, 0o500)
                    exact = _native_records(
                        executable, source, (stamp, sha), sqlite_donor=sqlite_donor is not None
                    )
                    assert exact == normalized, "Native projection diverged from Node oracle"
                    normalized = exact
                finally:
                    os.close(executable)
            body = dict(
                version=1,
                archive=str(db_path),
                device=db.st_dev,
                inode=db.st_ino,
                source=str(source),
                previous=previous,
                fingerprint=stamp,
                content_sha256=sha,
                sqlite_donor=sqlite_donor is not None,
                normalized=normalized,
            )
            process = subprocess.Popen(
                [binary, "--ignored", "--exact", HELPER, "--nocapture"],
                cwd=root,
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            process.stdin.write(json.dumps([body, wait_after]))
            process.stdin.close()
            process.stdin = None
            return process

        def wait(process, marker):
            stop = time.monotonic() + 15
            while not (root / marker).exists():
                if process.poll() is not None:
                    raise AssertionError(process.communicate())
                assert time.monotonic() < stop
                time.sleep(0.01)

        proc = launch()
        try:
            wait(proc, "staged")
            assert snapshot(root / relative) == before
            # A transient dependency is added and removed while SQL is
            # staged. The normal file list and every file stat are unchanged.
            transient.touch()
            transient.unlink()
            (root / "resume").touch()
            stdout, stderr = proc.communicate(timeout=15)
            assert proc.returncode == 0 and "OPENCODE_REFUSED" in stdout, (stdout, stderr)
            assert snapshot(root / relative) == before
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait()
            (root / "staged").unlink(missing_ok=True)
            (root / "resume").unlink(missing_ok=True)

        proc = launch()
        try:
            wait(proc, "staged")
            assert snapshot(root / relative) == before
            proc.kill()
            proc.communicate(timeout=15)
            assert proc.returncode == -9
            assert snapshot(root / relative) == before
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait()

        expected, _ = collect(legacy, oracle, source)
        assert expected["imported_conversations"] == 1
        proc = launch(wait_after=True)
        try:
            wait(proc, "committed")
            assert snapshot(root / relative) == snapshot(oracle / relative)
            proc.kill()
            stdout, _ = proc.communicate(timeout=15)
            assert proc.returncode == -9 and "OPENCODE_RESULT" not in stdout
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait()
        replay, _ = collect(legacy, root, source, no_node=True)
        assert replay["unchanged"] and replay["imported_conversations"] == 0
        assert snapshot(root / relative) == snapshot(oracle / relative)
        if sqlite_donor is not None:
            print(f"OPENCODE_SQLITE_V{sqlite_donor}_CRASH_EXACT_PASS", flush=True)
        else:
            print("OPENCODE_GRAPH_CRASH_EXACT_PASS", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("test_executable", type=Path)
    parser.add_argument("legacy_command", type=Path)
    parser.add_argument("--work-parent", type=Path, default=Path("/tmp"))
    parser.add_argument("--sqlite-donor", choices=(1, 2), type=int)
    parser.add_argument("--decode-binary", type=Path)
    args = parser.parse_args()
    run(
        args.test_executable.resolve(),
        args.legacy_command.resolve(),
        args.work_parent.resolve(),
        args.sqlite_donor,
        args.decode_binary.resolve() if args.decode_binary else None,
    )
