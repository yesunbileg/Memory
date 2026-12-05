#!/usr/bin/env python3
"""Benchmark equivalent full conversation reads on private synthetic WAL copies.

The installed Python command is the default. A separately built native
executable is the candidate, not an installation or routing change.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
import platform
import shutil
import sqlite3
import statistics
import subprocess
import tempfile
import time
from contextlib import closing, contextmanager
from pathlib import Path

from ai_memory.store import Store


def synthetic(path, count):
    selected = None
    with Store(path) as store:
        for n in range(count):
            cid = store.ingest(
                {
                    "platform": "chatgpt",
                    "account": "synthetic",
                    "external_id": f"benchmark-{n}",
                    "title": f"Fixture {n} Монгол",
                    "created_at": "2026-01-10T00:00:00+08:00",
                    "messages": [
                        {
                            "native_id": str(i),
                            "sequence": i,
                            "role": "user" if i % 2 else "assistant",
                            "text": f"Synthetic {n}/{i} Монгол 😀\r\n\x00 " + "text " * 40,
                            "timestamp": "2026-01-10T00:00:01Z",
                        }
                        for i in range(1, 11)
                    ],
                }
            )
            if n == count // 2:
                selected = cid
    return selected


def sidecar(path, suffix):
    return path.with_name(path.name + suffix)


def payload_digest(path):
    def digest(file):
        with file.open("rb") as handle:
            return hashlib.file_digest(handle, "sha256").hexdigest()

    return digest(path), digest(sidecar(path, "-wal"))


@contextmanager
def hold_wal(path, conversation_id, *, protected):
    with closing(sqlite3.connect(path)) as owner:
        owner.execute("PRAGMA journal_mode=WAL")
        owner.execute("PRAGMA wal_autocheckpoint=0")
        owner.execute(
            "UPDATE conversations SET title=title || ' (committed WAL probe)' WHERE id=?",
            (conversation_id,),
        )
        owner.commit()
        files = (path, sidecar(path, "-wal"), sidecar(path, "-shm"))
        try:
            for file in files:
                file.chmod(0o400 if protected else 0o600)
            if protected:
                path.parent.chmod(0o500)
            yield
        finally:
            path.parent.chmod(0o700)
            for file in files:
                file.chmod(0o600)


def command(executable, args, directory):
    env = {
        "HOME": str(directory),
        "PATH": os.defpath,
        "LC_ALL": "C.UTF-8",
        "PYTHONDONTWRITEBYTECODE": "1",
    }
    start = time.perf_counter_ns()
    result = subprocess.run(
        [str(executable), *map(str, args)],
        capture_output=True,
        cwd=directory,
        env=env,
        timeout=15,
    )
    duration = (time.perf_counter_ns() - start) / 1_000_000
    return result, duration


def require_success(result, mode):
    if result.returncode or result.stderr:
        raise RuntimeError(f"{mode} did not return a clean success (exit {result.returncode}).")
    return result.stdout


def distribution(samples):
    return {
        "repetitions": len(samples),
        "p50_ms": round(statistics.median(samples), 3),
        "p95_ms": round(sorted(samples)[math.ceil(len(samples) * 0.95) - 1], 3),
    }


def measure(routes, directory, repetitions, expected=None):
    samples = {mode: [] for mode in routes}
    for round_index in range(repetitions + 2):
        order = tuple(routes)
        if round_index % 2:
            order = order[::-1]
        for mode in order:
            exe, args = routes[mode]
            result, elapsed = command(exe, args, directory)
            output = require_success(result, mode)
            if expected is not None and output != expected:
                raise RuntimeError(f"{mode} output changed from the byte-for-byte Python oracle.")
            if round_index >= 2:
                samples[mode].append(elapsed)
    return {mode: distribution(times) for mode, times in samples.items()}


def cohort(directory, count, python_cli, rust_cli, repetitions):
    directory.mkdir(mode=0o700)
    native_dir = directory / "protected"
    native_dir.mkdir(mode=0o700)
    native_db = native_dir / "archive.sqlite"
    python_db = directory / "archive.sqlite"
    selected = synthetic(python_db, count)
    with (
        closing(sqlite3.connect(python_db.as_uri() + "?mode=ro", uri=True)) as src,
        closing(sqlite3.connect(native_db)) as dst,
    ):
        src.backup(dst)
    with (
        hold_wal(python_db, selected, protected=False),
        hold_wal(native_db, selected, protected=True),
    ):
        if not sidecar(native_db, "-wal").stat().st_size > 32:
            raise RuntimeError("Rust candidate requires an existing populated WAL.")
        observed, _ = command(rust_cli, ("--db", python_db, "show", selected), directory)
        if (
            observed.returncode != 1
            or observed.stderr
            or json.loads(observed.stdout)["error"]["code"] != "native_show_unavailable"
        ):
            raise RuntimeError("Expected native CLI to decline an ordinary writable archive.")
        py_args = ("--db", python_db, "show", selected)
        rust_args = ("--db", native_db, "show", selected)
        oracle, _ = command(python_cli, py_args, directory)
        expected = require_success(oracle, "python_default")
        document = json.loads(expected)
        if len(document["messages"]) != 10 or not document["title"].endswith(
            "(committed WAL probe)"
        ):
            raise RuntimeError("Python oracle did not read the full fixed conversation from WAL.")
        before = payload_digest(python_db), payload_digest(native_db)
        results = measure(
            {
                "python_default": (python_cli, py_args),
                "rust_candidate": (rust_cli, rust_args),
            },
            directory,
            repetitions,
            expected,
        )
        if (payload_digest(python_db), payload_digest(native_db)) != before:
            raise RuntimeError("A timed route modified archive or WAL payload.")
        return {
            "conversation_count": count,
            "message_count": count * 10,
            "archive_bytes": python_db.stat().st_size,
            "output_bytes": len(expected),
            "output_sha256": hashlib.sha256(expected).hexdigest(),
            "timings": results,
            "byte_equal_outputs": True,
            "unchanged_db_and_wal_payload": True,
            "rust_refused_ordinary_writable_archive": True,
        }


def executable(text):
    path = Path(text).expanduser().resolve(strict=True)
    if not path.is_file() or not os.access(path, os.X_OK):
        raise argparse.ArgumentTypeError("Choose a trusted executable absolute path.")
    return path


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--python-cli", required=True, type=executable)
    parser.add_argument("--rust-cli", required=True, type=executable)
    parser.add_argument("--work-root", required=True, type=Path)
    parser.add_argument("--sizes", nargs="+", type=int, default=[100, 1000, 10000])
    parser.add_argument("--repetitions", type=int, default=25)
    args = parser.parse_args()
    if args.repetitions < 20 or len(set(args.sizes)) != len(args.sizes) or min(args.sizes) < 1:
        parser.error("Select unique positive sizes and at least 20 repetitions.")
    parent = args.work_root.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="memory-show-bench-", dir=parent) as tmp:
        directory = Path(tmp)
        # The executable aliases use the same user-facing command name.
        alias_dir = directory / "candidate-bin"
        alias_dir.mkdir(mode=0o700)
        rust_cli = alias_dir / "ai-memory"
        shutil.copy2(args.rust_cli, rust_cli)
        help_results = measure(
            {
                "python_default": (args.python_cli, ("--help",)),
                "rust_candidate": (rust_cli, ("--help",)),
            },
            directory,
            args.repetitions,
        )
        data = {
            "platform": platform.platform(),
            "workload": "Warm-cache fresh process: full show of 10-message conversation",
            "startup_diagnostic_only_different_help_payloads": help_results,
            "warmups_per_route": 2,
            "cohorts": [
                cohort(directory / str(count), count, args.python_cli, rust_cli, args.repetitions)
                for count in args.sizes
            ],
        }
    print(json.dumps(data, indent=2))


if __name__ == "__main__":
    main()
