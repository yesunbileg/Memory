"""Real ordinary CLI smoke for the explicitly SHA-pinned Rust Codex writer."""

import argparse
import hashlib
import json
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

from check_isolated_bound_append import snapshot
from check_private_codex_first_rollout import canonical_source, launch_env

PINS = (
    "AI_MEMORY_RUST_CODEX_FIRST_BINARY",
    "AI_MEMORY_RUST_CODEX_FIRST_BINARY_SHA256",
    "AI_MEMORY_RUST_CODEX_FIRST_SOURCE_SHA256",
)


def sha(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def collect(cwd, source, pins):
    env = launch_env()
    for key in ("AI_MEMORY_DB", *PINS):
        env.pop(key, None)
    env.update(pins)
    proc = subprocess.run(
        [sys.executable, "-m", "ai_memory", "collect", "codex", source],
        cwd=cwd,
        env=env,
        capture_output=True,
        text=True,
        timeout=40,
    )
    return proc.returncode, json.loads(proc.stdout)


def refuse(cwd, source, pins):
    code, report = collect(cwd, source, pins)
    assert code == 1 and set(report) == {"error"}, (code, report)
    assert "no fallback was attempted" in report["error"]["message"]


def run(binary, parent):
    from ai_memory.store import Store

    repo = Path(__file__).resolve().parent.parent
    with tempfile.TemporaryDirectory(prefix="memory-codex-reviewed-", dir=parent.resolve()) as temp:
        root = Path(temp)
        (root / "bin").mkdir(mode=0o700)
        executable = root / "bin/memory-rust-codex-first"
        shutil.copyfile(binary, executable)
        executable.chmod(0o500)
        (root / "input").mkdir(mode=0o700)
        source = canonical_source(root)
        non_empty = source.read_bytes()
        tokens = dict(zip(PINS, (str(executable), sha(executable), sha(source)), strict=True))

        native, oracle, bound = (root / role for role in ("native", "oracle", "bound"))
        for cwd in (native, oracle, bound):
            (cwd / "data").mkdir(mode=0o700, parents=True)
        path = Path("data/conversations.sqlite")
        their_db = native / path
        with Store(their_db):
            pass
        shutil.copyfile(their_db, oracle / path)
        shutil.copyfile(their_db, bound / path)
        for db in (their_db, oracle / path, bound / path):
            db.chmod(0o600)
        before = snapshot(their_db)

        refuse(native, source, tokens | {PINS[1]: "f" * 64})
        refuse(native, source, tokens | {PINS[2]: "f" * 64})
        assert snapshot(their_db) == before

        failed_worker = root / "bin/intentional-worker-failure"
        shutil.copyfile("/bin/false", failed_worker)
        failed_worker.chmod(0o500)
        code, failure = collect(
            native,
            source,
            tokens | {PINS[0]: str(failed_worker), PINS[1]: sha(failed_worker)},
        )
        assert code == 1 and "could not be confirmed" in failure["error"]["message"]
        assert snapshot(their_db) == before

        with Store(bound / path, existing=True) as store:
            store.set_setting("notebook_id", "synthetic-only-provider")
        bound_before = snapshot(bound / path)
        refuse(bound, source, tokens)
        assert snapshot(bound / path) == bound_before

        aliased = root / "input/rollout-aliased.jsonl"
        shutil.copyfile(repo / "tests/fixtures/codex-visible.jsonl", aliased)
        aliased.chmod(0o600)
        refuse(native, aliased, tokens | {PINS[2]: sha(aliased)})
        assert snapshot(their_db) == before

        python_code, python_report = collect(oracle, source, {})
        rust_code, rust_report = collect(native, source, tokens)
        assert (rust_code, rust_report) == (python_code, python_report), (rust_code, rust_report)
        assert rust_code == 0 and rust_report["imported_conversations"] == 1
        after = snapshot(their_db)
        expected = snapshot(oracle / path)
        assert after == expected, [k for k in after[2] if after[2][k] != expected[2].get(k)]
        assert collect(native, source, tokens) == collect(oracle, source, {})
        assert snapshot(their_db) == after

        # This can only refuse if the ordinary CLI actually ran the Rust
        # reviewed validator; legacy unchanged-path collect ignores this rank.
        with Store(their_db, existing=True) as store:
            store.connection.execute(
                "UPDATE checkpoints SET value='[]' WHERE key GLOB 'codex-meta-rank:*'",
            )
            store.connection.commit()
        corrupted = snapshot(their_db)
        refuse(native, source, tokens)
        assert snapshot(their_db) == corrupted
        assert source.read_bytes() == non_empty
    print(
        "REVIEWED_ORDINARY_CODEX_FIRST_PASS: real CLI + sealed Rust helper; first/replay full parity; bad pins, failed child, aliases, bound state and inconsistent receipt denied"
    )


def main():
    argument = argparse.ArgumentParser(description=__doc__)
    argument.add_argument("--binary", type=Path, required=True)
    argument.add_argument("--work-parent", type=Path, required=True)
    args = argument.parse_args()
    run(args.binary.resolve(), args.work_parent)


if __name__ == "__main__":
    main()
