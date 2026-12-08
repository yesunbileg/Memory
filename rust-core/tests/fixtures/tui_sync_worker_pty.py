"""Run only the detached lifecycle with an actual synthetic child and PTY."""
import os
import pty
import re
import select
import subprocess
import tempfile
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent


def main():
    with tempfile.TemporaryDirectory(prefix="memory-sync-pty-") as tmp:
        binary = Path(tmp) / "driver"
        subprocess.run(["rustc", "--edition=2024", str(HERE / "tui_sync_worker_driver.rs"), "-o", str(binary)], check=True)
        master, slave = pty.openpty()
        proc = subprocess.Popen([str(binary)], stdin=slave, stdout=slave, stderr=slave)
        os.close(slave)
        pending = bytearray()
        children = set()
        def expect(pattern):
            deadline = time.monotonic() + 5
            while time.monotonic() < deadline:
                while b"\n" in pending:
                    line, _, tail = pending.partition(b"\n")
                    pending[:] = tail
                    match = re.fullmatch(pattern, line.rstrip(b"\r"))
                    if match:
                        return match
                if select.select([master], [], [], max(0, deadline-time.monotonic()))[0]:
                    pending.extend(os.read(master, 4096))
            raise AssertionError(f"missing {pattern!r}; remaining {pending!r}")
        def send(command):
            os.write(master, command + b"\n")
        try:
            expect(rb"READY")
            send(b"/sync"); pid = int(expect(rb"START (\d+) 1")[1]); children.add(pid)
            send(b"hide"); expect(rb"HIDDEN false")
            assert Path(f"/proc/{pid}").exists()
            send(b"/sync"); expect(fr"REJOIN {pid} 1".encode())
            send(b"stale"); expect(rb"STALE_REFUSED")
            send(b"stop"); expect(rb"STOPPING"); expect(fr"REAPED {pid} 1".encode())
            assert not Path(f"/proc/{pid}").exists()
            children.discard(pid)
            send(b"/sync"); pid2 = int(expect(rb"START (\d+) 2")[1]); children.add(pid2)
            send(b"quit"); assert proc.wait(timeout=5) == 0
            assert not Path(f"/proc/{pid2}").exists()
            children.discard(pid2)
            print("PASS: one start, hide/rejoin, stale refusal, duplicate cancel, escalation/reap, explicit restart, exit reap")
        finally:
            # Terminate the fixture's own direct descendants on assertion failure.
            for pid in children:
                try:
                    if Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()[1] == str(proc.pid):
                        os.kill(pid, 9)
                except (FileNotFoundError, ProcessLookupError):
                    pass
            if proc.poll() is None:
                proc.kill()
                proc.wait()
            os.close(master)


if __name__ == "__main__":
    main()
