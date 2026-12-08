"""MEM-RUST-TUI-SYNC-WORKER-01: process and owner gate, not a fake worker.

Run in a ptrace-capable, network-denied disposable Linux sandbox. Three
explicit fixture inputs are required:
  * AI_MEMORY_NATIVE_SYNC_GATE_BIN_DIR: shipped-layout candidate native wheel
    bin directory. The gate copies it and poisons both Python entrypoints.
  * AI_MEMORY_NATIVE_SYNC_GATE_WORKER: installed native worker ELF basename
    (it may be 'mem' if a second invocation is the worker).
  * AI_MEMORY_NATIVE_SYNC_GATE_CONTROLLER: offline provider-fixture executable,
    separate from the audited mem process tree. Receives absolute --root,
    --archive and --bin-dir. It must configure only the synthetic transport
    of the test package, not dispatch or simulate the worker or its sidecar.

Controller handshake (atomic JSON replacement, under root/transport):
  installed.json: {"ready": true} after the fixture adapter is available.
  readiness.json: {"registration_count": 1, "body_count": 1} after actual
    provider registration/body observed; hold the provider at indexing.
  cancelled.json: {"acknowledged": true} after the real engine requests
    adapter cancellation. Hold cleanup until the harness creates
    release-cleanup; then the engine must release its lease and exit.

The test package may substitute the remote adapter, but neither its Rust
worker entrypoint nor the application's dispatch, SQLite owner, telemetry,
and cancellation may be substituted. Nothing here qualifies live providers.
Absence of the required fixture stays an explicit skip, or a failure in a
required gate run (AI_MEMORY_REQUIRE_NATIVE_SYNC_WORKER_GATE=1).
"""
import ast
import fcntl
import hashlib
import json
import os
import pty
import re
import select
import shutil
import signal
import stat
import struct
import subprocess
import sys
import termios
import time
from pathlib import Path

import pytest

from ai_memory.store import Store
from test_store import conversation


GATE = "MEM-RUST-TUI-SYNC-WORKER-01"
FRAME = b"Memory | manual sync"
PROMPT = b"> "
EXECVE = re.compile(r'^execve\(("(?:[^"\\]|\\.)*"),')


def fixture_requirements():
    required = os.getenv("AI_MEMORY_REQUIRE_NATIVE_SYNC_WORKER_GATE") == "1"
    names = (
        "AI_MEMORY_NATIVE_SYNC_GATE_BIN_DIR",
        "AI_MEMORY_NATIVE_SYNC_GATE_WORKER",
        "AI_MEMORY_NATIVE_SYNC_GATE_CONTROLLER",
    )
    values = tuple(os.getenv(name) for name in names)
    strace = shutil.which("strace")
    if not all(values) or strace is None or not sys.platform.startswith("linux"):
        why = f"{GATE}: requires native-engine fixture, Linux and exact process tracing"
        if required:
            pytest.fail(why)
        pytest.skip(why)
    bin_dir, worker, controller = values
    assert worker == Path(worker).name and worker not in (".", "..")
    return Path(bin_dir).resolve(strict=True), worker, Path(controller).resolve(strict=True), strace


def elf_digest(binary):
    assert binary.is_file() and not binary.is_symlink(), binary
    with binary.open("rb") as file:
        assert file.read(4) == b"\x7fELF", binary
        file.seek(0)
        return hashlib.file_digest(file, "sha256").hexdigest()


def proc_stat(pid):
    # comm can contain spaces and parentheses; split from the right.
    fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
    return fields[0], int(fields[1]), int(fields[2]), fields[19]


def lock_witness(pid, filename):
    info = filename.stat(follow_symlinks=False)
    assert stat.S_ISREG(info.st_mode) and info.st_nlink == 1
    expected = (os.major(info.st_dev), os.minor(info.st_dev), info.st_ino)
    for fd in Path(f"/proc/{pid}/fdinfo").iterdir():
        try:
            lines = fd.read_text().splitlines()
        except FileNotFoundError:
            continue
        for line in lines:
            fields = line.split()
            if fields[:1] != ["lock:"] or len(fields) != 9:
                continue
            if fields[2:6] != ["FLOCK", "ADVISORY", "WRITE", str(pid)] or fields[7:] != ["0", "EOF"]:
                continue
            major, minor, inode = fields[6].split(":")
            if (int(major, 16), int(minor, 16), int(inode)) == expected:
                return True
    return False


def audit_trace(prefix, allowed):
    """Reject attempted as well as successful exec of any unapproved image."""
    executed, interrupts = {}, []
    for path in sorted(prefix.parent.glob(prefix.name + ".*")):
        pid = int(path.suffix[1:])
        text = path.read_text(encoding="utf-8", errors="strict")
        for line in text.splitlines():
            if line.startswith(("execve(", "execveat(")):
                match = EXECVE.match(line)
                assert match, f"unqualified or unparseable exec: {line}"
                name = Path(ast.literal_eval(match.group(1)))
                assert name in allowed, f"unexpected exec in mem subtree: {name}"
                if re.search(r"= 0$", line):
                    assert pid not in executed, f"exec image replaced in pid {pid}"
                    executed[pid] = name
            if line.startswith("--- SIGINT "):
                interrupts.append(pid)
    assert executed, "trace did not establish any successful execs"
    return executed, interrupts


def wait_json(path, proc, timeout=12):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        try:
            with path.open("rb") as file:
                raw = file.read(8193)
            assert len(raw) <= 8192
            return json.loads(raw)
        except FileNotFoundError:
            pass
        assert proc.poll() is None, f"process exited before {path.name}: {proc.returncode}"
        time.sleep(0.02)
    pytest.fail(f"fixture did not reach {path.name}")


class Terminal:
    def __init__(self, trace, mem, db, *, width, cwd, env, strace):
        self.master, self.slave = pty.openpty()
        self.flags = termios.tcgetattr(self.slave)
        fcntl.ioctl(self.slave, termios.TIOCSWINSZ, struct.pack("HHHH", 30, width, 0, 0))
        self.pending = bytearray()
        self.process = subprocess.Popen(
            [strace, "-ff", "-s", "4096", "-e", "trace=execve,execveat", "-o", trace,
             "--", mem, "--db", db],
            stdin=self.slave, stdout=self.slave, stderr=self.slave,
            cwd=cwd, env=env, start_new_session=True,
        )

    def write(self, data):
        os.write(self.master, data)

    def until(self, *needles, timeout=12):
        end = time.monotonic() + timeout
        while time.monotonic() < end:
            indices = [self.pending.find(needle) for needle in needles]
            if all(index >= 0 for index in indices):
                cut = max(index + len(needle) for index, needle in zip(indices, needles))
                matched = bytes(self.pending[:cut])
                del self.pending[:cut]
                return matched
            if select.select([self.master], [], [], 0.05)[0]:
                self.pending.extend(os.read(self.master, 8192))
                assert len(self.pending) < 2 * 1024 * 1024
            if self.process.poll() is not None:
                break
        pytest.fail(f"expected {needles!r}, got {bytes(self.pending[-4096:])!r}")

    def close(self, witness):
        if self.process.poll() is None:
            if witness is not None:
                pid, parent, started = witness
                try:
                    if proc_stat(pid)[1:] == (parent, pid, started):
                        os.killpg(pid, signal.SIGKILL)
                except (FileNotFoundError, ProcessLookupError):
                    pass
            try:
                os.killpg(self.process.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            self.process.wait(timeout=6)
        os.close(self.master)
        os.close(self.slave)


@pytest.mark.parametrize("width", [54, 100])
def test_installed_native_sync_worker_owns_lease_progress_and_cancellation(tmp_path, width):
    installed, worker_name, controller, strace = fixture_requirements()
    tmp_path.chmod(0o700)
    bin_dir = tmp_path / "bin"
    shutil.copytree(installed, bin_dir, symlinks=True)
    mem, worker = bin_dir / "mem", bin_dir / worker_name
    approved = {path: elf_digest(path) for path in (mem, worker)}
    marker = tmp_path / "python-was-requested"
    for name in ("mem-python", "ai-memory-python"):
        poison = bin_dir / name
        poison.unlink(missing_ok=True)
        poison.write_text(f"#!/bin/sh\n: > '{marker}'\nexit 93\n")
        poison.chmod(0o700)

    db = tmp_path / "archive.sqlite"
    with Store(db) as store:
        store.set_setting("notebook_id", "synthetic-native-sync-gate")
        store.set_setting("tui_auto_sync", False)
        store.ingest(conversation(external_id="nonempty-native-sync-gate"))
    before_archive = db.stat()
    identity = (before_archive.st_dev, before_archive.st_ino)
    transport = tmp_path / "transport"
    transport.mkdir(mode=0o700)
    env = {"PATH": os.defpath, "TERM": "xterm-256color", "HOME": str(tmp_path),
           "LC_ALL": "C.UTF-8", "XDG_CONFIG_HOME": str(tmp_path / "config")}
    with (tmp_path / "controller.log").open("wb") as logs:
        coordinator = subprocess.Popen(
            [controller, "--root", tmp_path, "--archive", db, "--bin-dir", bin_dir],
            cwd=tmp_path, env=env, stdout=logs, stderr=logs, start_new_session=True,
        )
        term, witness = None, None
        trace = tmp_path / "exec"
        sidecar = db.with_name(db.name + ".sync-progress.json")
        lease = db.with_name(db.name + ".sync.lock")
        try:
            assert wait_json(transport / "installed.json", coordinator) == {"ready": True}
            term = Terminal(trace, mem, db, width=width, cwd=tmp_path, env=env, strace=strace)
            term.until(PROMPT)
            term.write(b"/sync\r")
            readiness = wait_json(transport / "readiness.json", coordinator)
            assert readiness == {"registration_count": 1, "body_count": 1}
            data = wait_json(sidecar, term.process)
            pid = data["pid"]
            assert type(pid) is int and pid > 1
            image = Path(os.readlink(f"/proc/{pid}/exe"))
            assert image == worker and elf_digest(image) == approved[worker]
            phase, parent, group, started = proc_stat(pid)
            assert phase != "Z" and parent > 1 and group == pid
            assert Path(os.readlink(f"/proc/{parent}/exe")) == mem
            witness = (pid, parent, started)
            assert (data["archive_device"], data["archive_inode"]) == identity
            assert data["process_start"] == started
            assert lock_witness(pid, lease)
            frame = term.until(FRAME, b"NotebookLM", b"q/Esc hide; Ctrl-X stop")
            final_frame = frame.rsplit(FRAME, 1)[1]
            assert "Индекс баталгаажих хүртэл ажил дуусаагүй".encode() in final_frame
            assert "Дууссан ажил".encode() in final_frame
            assert "Боловсруулсан ажил".encode() in final_frame
            assert b"ACK " in final_frame and b"40%" not in final_frame
            body = final_frame.split(b"\x1b[", 1)[0]
            assert all(len(line.decode()) <= width for line in body.splitlines())
            term.write(b"q")
            term.until(PROMPT)
            term.write(b"/sync\r")
            term.until(FRAME, b"NotebookLM")
            assert wait_json(sidecar, term.process)["pid"] == pid
            assert lock_witness(pid, lease)
            term.write(b"\x18\x18")
            term.until(b"Stopping")
            assert wait_json(transport / "cancelled.json", coordinator) == {"acknowledged": True}
            assert lock_witness(pid, lease), "worker released ownership before cleanup"
            (transport / "release-cleanup").touch()
            term.until(b"Sync stopped; check archive for committed work.")
            assert not Path(f"/proc/{pid}").exists()
            with lease.open("rb+") as unlocked:
                fcntl.flock(unlocked, fcntl.LOCK_EX | fcntl.LOCK_NB)
            term.write(b"/exit\r")
            assert term.process.wait(timeout=6) == 0
            assert termios.tcgetattr(term.slave) == term.flags
            executed, interrupts = audit_trace(trace, approved)
            assert executed.get(parent) == mem and executed.get(pid) == worker
            assert set(executed) == {parent, pid}, "unexpected second native worker"
            assert interrupts.count(pid) == 1 and len(interrupts) == 1
            assert all(elf_digest(path) == digest for path, digest in approved.items())
            assert not marker.exists()
            with Store(db, existing=True) as checked:
                assert checked.connection.execute("SELECT count(*) FROM sync_jobs").fetchone()[0] > 0
                assert checked.connection.execute("SELECT count(*) FROM registered_sources").fetchone()[0] == 1
        finally:
            if term is not None:
                term.close(witness)
            if coordinator.poll() is None:
                os.killpg(coordinator.pid, signal.SIGKILL)
            coordinator.wait(timeout=6)


def test_trace_audit_rejects_even_a_failed_python_exec(tmp_path):
    prefix = tmp_path / "exec"
    mem = tmp_path / "mem"
    worker = tmp_path / "native-sync-worker"
    root_trace = prefix.with_suffix(".500")
    worker_trace = prefix.with_suffix(".501")
    root_trace.write_text(f'execve({json.dumps(str(mem))}, [], []) = 0\n')
    valid = f'execve({json.dumps(str(worker))}, [], []) = 0\n'
    worker_trace.write_text(valid + '--- SIGINT {si_code=SI_USER, si_pid=500} ---\n')
    assert audit_trace(prefix, {mem, worker}) == ({500: mem, 501: worker}, [501])
    worker_trace.write_text(valid + 'execve("/usr/bin/python3", [], []) = -1 ENOENT\n')
    with pytest.raises(AssertionError, match="unexpected exec in mem subtree"):
        audit_trace(prefix, {mem, worker})
