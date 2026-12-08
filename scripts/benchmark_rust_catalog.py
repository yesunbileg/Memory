"""Compare Python and a trusted prebuilt Rust catalog with the same synthetic SQLite snapshot."""

from __future__ import annotations

import argparse
import json
import math
import os
import platform
import sqlite3
import statistics
import subprocess
import sys
import tempfile
import time
from contextlib import closing
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
COUNTERS = """
    SELECT
        (SELECT count(*) FROM conversations),
        (SELECT count(*) FROM messages),
        (SELECT count(*) FROM segments WHERE state != 'retired'),
        (SELECT count(*) FROM source_map),
        (SELECT count(*) FROM sync_jobs WHERE stage NOT IN ('done','superseded'))
"""
FIELDS = (
    "schema_version",
    "conversations",
    "messages",
    "active_segments",
    "mapped_sources",
    "pending_jobs",
)
# A lean one-shot interpreter, not a full TUI or Store initialization. Both
# subprocesses open the same detached snapshot and return only these counters.
PYTHON_CATALOG = f"""
import json, sqlite3, sys
with sqlite3.connect(sys.argv[1], uri=True) as conn:
    conn.execute("BEGIN")
    version = conn.execute("PRAGMA user_version").fetchone()[0]
    values = conn.execute({COUNTERS!r}).fetchone()
print(json.dumps(dict(zip({FIELDS!r}, (version, *values), strict=True))))
"""


def generate_archive(path: Path, chats: int, messages_per_chat: int) -> None:
    sys.path.insert(0, str(ROOT / "src"))
    from ai_memory.store import Store

    providers = ("codex", "opencode", "chatgpt", "claude", "gemini")
    with Store(path) as store:
        for i in range(chats):
            store.ingest(
                {
                    "platform": providers[i % len(providers)],
                    "account": f"synthetic-account-{i % 10}",
                    "external_id": f"catalog-bench-{i}",
                    "title": f"Synthetic archive benchmark {i}",
                    "project": f"Fixture project {i % 50}",
                    "created_at": "2026-01-10T00:00:00Z",
                    "messages": [
                        {
                            "native_id": f"turn-{j}",
                            "sequence": j + 1,
                            "role": "user" if j % 2 == 0 else "assistant",
                            "kind": "text",
                            "text": (f"Chat {i} / turn {j} · Монгол. " + "Synthetic body. " * 12),
                            "timestamp": "2026-01-10T00:00:00Z",
                        }
                        for j in range(messages_per_chat)
                    ],
                }
            )


def export_snapshot(source: Path, destination: Path) -> float:
    started = time.perf_counter_ns()
    with (
        closing(sqlite3.connect(f"{source.as_uri()}?mode=ro", uri=True)) as current,
        closing(sqlite3.connect(destination)) as snapshot,
    ):
        current.backup(snapshot)
        if snapshot.execute("PRAGMA journal_mode=DELETE").fetchone()[0] != "delete":
            raise RuntimeError("Could not create a standalone SQLite snapshot.")
    return (time.perf_counter_ns() - started) / 1_000_000


def catalog(command: list[str], directory: Path) -> tuple[dict[str, int], float]:
    started = time.perf_counter_ns()
    result = subprocess.run(
        command,
        cwd=directory,
        env={
            "HOME": str(directory),
            "PATH": os.defpath,
            "LC_ALL": "C.UTF-8",
            "PYTHONDONTWRITEBYTECODE": "1",
        },
        check=False,
        capture_output=True,
        timeout=30,
    )
    elapsed = (time.perf_counter_ns() - started) / 1_000_000
    if result.returncode:
        detail = result.stderr.decode(errors="replace").strip()[:400]
        raise RuntimeError(f"{Path(command[0]).name}: exit {result.returncode}: {detail}")
    data = json.loads(result.stdout)
    if (
        not isinstance(data, dict)
        or set(data) != set(FIELDS)
        or any(type(value) is not int or value < 0 for value in data.values())
    ):
        raise ValueError(f"{Path(command[0]).name}: unexpected catalog JSON shape")
    return data, elapsed


def timings(samples: list[float]) -> dict[str, int | float]:
    return {
        "repetitions": len(samples),
        "p50_ms": round(statistics.median(samples), 3),
        "p95_ms": round(sorted(samples)[math.ceil(0.95 * len(samples)) - 1], 3),
    }


def benchmark(binary: Path, chats: int, messages_per_chat: int, repetitions: int) -> dict:
    binary = binary.expanduser().resolve(strict=True)
    if not binary.is_file() or not os.access(binary, os.X_OK):
        raise ValueError("Choose a trusted, locally built executable with --rust-binary.")
    with tempfile.TemporaryDirectory(prefix="memory-catalog-bench-") as temp:
        directory = Path(temp).resolve()
        archive = directory / "synthetic.sqlite"
        snapshot = directory / "detached.sqlite"
        started = time.perf_counter_ns()
        generate_archive(archive, chats, messages_per_chat)
        generation_ms = (time.perf_counter_ns() - started) / 1_000_000
        export_ms = export_snapshot(archive, snapshot)

        commands = {
            "python": [sys.executable, "-I", "-c", PYTHON_CATALOG, f"{snapshot.as_uri()}?mode=ro"],
            "rust": [str(binary), "--snapshot", str(snapshot)],
        }
        known, _ = catalog(commands["python"], directory)
        candidate, _ = catalog(commands["rust"], directory)
        if (known["conversations"], known["messages"]) != (chats, chats * messages_per_chat):
            raise RuntimeError("Reference counts do not match the generated corpus.")
        if candidate != known:
            raise RuntimeError(f"Catalog parity failed: Python {known}, Rust {candidate}")
        samples = {"python": [], "rust": []}
        for index in range(repetitions):
            order = ("python", "rust") if index % 2 == 0 else ("rust", "python")
            for name in order:
                result, elapsed = catalog(commands[name], directory)
                if result != known:
                    raise RuntimeError(f"{name} result changed during timing: {result}")
                samples[name].append(elapsed)

        return {
            "fixture": "synthetic local archive; no network or remotely managed sources",
            "catalog": known,
            "environment": {
                "python_version": platform.python_version(),
                "python_sqlite_version": sqlite3.sqlite_version,
                "machine": platform.machine(),
                "rust_binary": binary.name,
            },
            "snapshot_bytes": snapshot.stat().st_size,
            "fixture_generation_ms": round(generation_ms, 3),
            "detached_snapshot_ms": round(export_ms, 3),
            "timing": "fresh subprocess, warm filesystem; includes process startup and JSON output",
            **{name: timings(values) for name, values in samples.items()},
        }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rust-binary", required=True, type=Path)
    parser.add_argument(
        "--chats", type=int, default=100, help="100 by default; use 10000 for scale"
    )
    parser.add_argument("--messages-per-chat", type=int, default=10)
    parser.add_argument("--repetitions", type=int, default=15)
    args = parser.parse_args()
    if not (
        1 <= args.chats <= 10_000
        and 1 <= args.messages_per_chat <= 100
        and args.chats * args.messages_per_chat <= 100_000
        and 1 <= args.repetitions <= 100
    ):
        parser.error(
            "Choose 1–10000 chats, 1–100 messages/chat (at most 100000 total), 1–100 repeats."
        )
    try:
        report = benchmark(args.rust_binary, args.chats, args.messages_per_chat, args.repetitions)
    except (OSError, ValueError, RuntimeError, sqlite3.Error, subprocess.TimeoutExpired) as error:
        parser.exit(1, f"Catalog benchmark failed: {error}\n")
    print(json.dumps(report, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
