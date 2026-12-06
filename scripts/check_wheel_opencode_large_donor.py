"""Bounded large closed OpenCode SQLite donor, native versus actual Node oracle."""

import argparse
import json
import os
import shutil
import sqlite3
import subprocess
import sys
import tempfile
from contextlib import closing
from pathlib import Path

from check_isolated_bound_append import snapshot
from check_wheel_opencode_collect import AUDIT, collect, sqlite_fixture

READ_AUDIT = AUDIT.replace(
    '    if event == "subprocess.Popen" and "--private-opencode-json"',
    '    if event == "subprocess.Popen" and "--private-opencode-decode" in args[1]:\n'
    '        events.append("sealed-native-decode")\n'
    '    if event == "subprocess.Popen" and "--private-opencode-json"',
)

SYNTHETIC_EPOCH = 1767225600000
DECODER_ONLY = """
import json, os, resource, sys
from pathlib import Path
from ai_memory.rust_opencode_json import _closed_sqlite_witness, _native_records
from ai_memory.rust_sync_finish_cleanup import _seal_packet

binary, donor = map(Path, sys.argv[1:])
fd = _seal_packet(binary.read_bytes(), "large-donor-fixture-executable")
os.fchmod(fd, 0o500)
try:
    decoded = _native_records(fd, donor, _closed_sqlite_witness(donor), sqlite_donor=True)
finally:
    os.close(fd)
print(json.dumps({
    "rows": len(decoded[0]["messages"]) if decoded else None,
    "serialized_bytes": len(json.dumps(decoded, ensure_ascii=False, separators=(",", ":")).encode()),
    "source_bytes": donor.stat().st_size,
    "native_peak_rss_kib": resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss,
}))
"""


def bulk(path, version, first, stop, *, width=768, parts=2):
    def text(i, block):
        return f"{i}/{block} Монгол 🦀 e\u0301 \x00\r\n" + ("X" * width)

    def now(i):
        return SYNTHETIC_EPOCH + i * 100

    with closing(sqlite3.connect(path)) as db, db:
        if first == 1:
            if version == 1:
                db.execute("DELETE FROM message")
                db.execute("DELETE FROM part")
                db.execute("UPDATE session SET time_created=?,title='Large synthetic v1'", [now(0)])
            else:
                db.execute("DELETE FROM session_message")
                db.execute(
                    "UPDATE session_v2 SET time_created=?,title='Large synthetic v2'", [now(0)]
                )
        if version == 1:
            db.executemany(
                "INSERT INTO message VALUES (?,?,?,?,?)",
                (
                    (
                        f"msg_{i:06d}",
                        "ses_donor",
                        now(i),
                        now(i) + 33,
                        json.dumps(
                            {
                                "role": "assistant" if i % 2 == 0 else "user",
                                "modelID": "donor-model",
                                "time": {"updated": now(i) + 27},
                            }
                        ),
                    )
                    for i in range(first, stop)
                ),
            )
            db.executemany(
                "INSERT INTO part VALUES (?,?,?,?,?,?)",
                (
                    (
                        f"prt_{i:06d}-{block:02d}",
                        f"msg_{i:06d}",
                        "ses_donor",
                        now(i),
                        now(i) + block,
                        json.dumps({"type": "text", "text": text(i, block)}, ensure_ascii=False),
                    )
                    for i in range(first, stop)
                    for block in range(parts, 0, -1)
                ),
            )
            db.execute("UPDATE session SET time_updated=?", [now(stop)])
        else:
            db.executemany(
                "INSERT INTO session_message VALUES (?,?,?,?,?,?,?)",
                (
                    (
                        f"msg_{i:06d}",
                        "ses_donor",
                        "assistant",
                        i,
                        now(i),
                        now(i) + 33,
                        json.dumps(
                            {
                                "content": [
                                    {
                                        "type": "text",
                                        "text": text(i, block),
                                        "time_updated": now(i) + block,
                                    }
                                    for block in range(parts)
                                ],
                                "time": {"created": now(i // 2), "updated": now(i) + 27},
                            },
                            ensure_ascii=False,
                        ),
                    )
                    for i in range(first, stop)
                ),
            )
            db.execute("UPDATE session_v2 SET time_updated=?", [now(stop)])


def audited(command, cwd, source, *, no_node, expected_exit=0):
    env = {k: v for k, v in os.environ.items() if k not in {"PYTHONPATH", "AI_MEMORY_DB"}}
    if no_node:
        env["PATH"] = str(cwd / "deliberately-none")
        assert shutil.which("node", path=env["PATH"]) is None
    child = subprocess.run(
        [command.with_name("python"), "-c", READ_AUDIT, command, "collect", "opencode", source],
        cwd=cwd,
        env=env,
        capture_output=True,
        text=True,
        timeout=45,
    )
    assert child.returncode == expected_exit, (child.stdout, child.stderr)
    return json.loads(child.stdout), json.loads(child.stderr)


def smoke(native, pure, audit, parent, decoder=None):
    from ai_memory.store import Store

    with tempfile.TemporaryDirectory(prefix="memory-opencode-large-", dir=parent) as temp:
        root = Path(temp)
        db_path = Path("data/conversations.sqlite")

        def pair(label):
            a, b = root / f"{label}-native", root / f"{label}-python"
            for directory in (a, b):
                (directory / "data").mkdir(mode=0o700, parents=True)
            with Store(a / db_path):
                pass
            shutil.copyfile(a / db_path, b / db_path)
            (b / db_path).chmod(0o600)
            return a, b

        def proof(selection, paths, *, phase, use_audit=False, legacy_decoder=False):
            a, b = paths
            no_node = not legacy_decoder
            if use_audit:
                x, events = audited(audit, a, selection, no_node=no_node)
            else:
                x, events = collect(native, a, selection, no_node=no_node)
            y, _ = collect(pure, b, selection, no_node=phase == "replay")
            assert x == y and x["unchanged"] is (phase == "replay")
            if use_audit:
                assert events == (
                    ["sealed-native-exec"]
                    if phase == "replay"
                    else [
                        "sealed-native-decode",
                        *(["node"] if legacy_decoder else []),
                        "sealed-native-exec",
                    ]
                ), (phase, events)
            state = snapshot(a / db_path)
            assert state == snapshot(b / db_path)
            return len(state[2]["messages"])

        for version in (1, 2):
            donor = sqlite_fixture(root / f"large-v{version}-Монгол", version)
            bulk(donor, version, 1, 1025)
            a, b = pair(f"v{version}-public"), pair(f"v{version}-audited")
            for phase in ("first", "append", "replay"):
                if phase == "append":
                    bulk(donor, version, 1025, 1026)
                for paths, use_audit in ((a, False), (b, True)):
                    assert proof(donor, paths, phase=phase, use_audit=use_audit) == (
                        1024 if phase == "first" else 1025
                    )

            over = sqlite_fixture(root / f"over-v{version}", version)
            bulk(over, version, 1, 2050, width=20, parts=1)
            assert (
                proof(
                    over,
                    pair(f"v{version}-over"),
                    phase="first",
                    use_audit=True,
                    legacy_decoder=True,
                )
                == 2049
            )

            a, b = pair(f"v{version}-over-no-node")
            failure, events = audited(audit, a, over, no_node=True, expected_exit=1)
            legacy_failure, pure_events = audited(pure, b, over, no_node=True, expected_exit=1)
            assert (
                failure == legacy_failure and events == ["sealed-native-decode"] and not pure_events
            )
            assert failure["failed_files"] == 1 and failure["imported_conversations"] == 0
            failed_archive = snapshot(a / db_path)
            assert failed_archive == snapshot(b / db_path)
            assert not failed_archive[2]["messages"] and not failed_archive[2]["checkpoints"]

            part_budget = sqlite_fixture(root / f"over-parts-v{version}", version)
            bulk(part_budget, version, 1, 3, width=1, parts=2100)
            assert (
                proof(
                    part_budget,
                    pair(f"v{version}-over-parts"),
                    phase="first",
                    use_audit=True,
                    legacy_decoder=True,
                )
                == 2
            )

            cell_budget = sqlite_fixture(root / f"over-cell-v{version}", version)
            bulk(cell_budget, version, 1, 2, width=256 * 1024, parts=1)
            assert (
                proof(
                    cell_budget,
                    pair(f"v{version}-over-cell"),
                    phase="first",
                    use_audit=True,
                    legacy_decoder=True,
                )
                == 1
            )

            misordered = sqlite_fixture(root / f"ambiguous-v{version}", version)
            bulk(misordered, version, 1, 3, width=30, parts=1)
            with closing(sqlite3.connect(misordered)) as db, db:
                if version == 1:
                    db.execute("UPDATE message SET time_created=?", [SYNTHETIC_EPOCH])
                else:
                    db.execute("UPDATE session_message SET seq=1")
            assert (
                proof(
                    misordered,
                    pair(f"v{version}-ambiguous"),
                    phase="first",
                    use_audit=True,
                    legacy_decoder=True,
                )
                == 2
            )

            if decoder is not None:
                stress = sqlite_fixture(root / f"stress-v{version}", version)
                bulk(stress, version, 1, 2049, width=1600)
                with closing(sqlite3.connect(stress)) as db, db:
                    # Raise physical read-only donor bytes toward the existing
                    # 16 MiB cap without contributing normalized text.
                    current = (
                        db.execute("PRAGMA page_count").fetchone()[0]
                        * db.execute("PRAGMA page_size").fetchone()[0]
                    )
                    padding = 15 * 1024 * 1024 - current - 65536
                    assert padding > 0
                    db.execute("CREATE TABLE fixture_padding (data BLOB)")
                    db.execute("INSERT INTO fixture_padding VALUES (zeroblob(?))", [padding])
                measured = subprocess.run(
                    [sys.executable, "-c", DECODER_ONLY, decoder, stress],
                    capture_output=True,
                    text=True,
                    timeout=45,
                    check=True,
                )
                sample = json.loads(measured.stdout)
                assert sample["rows"] == 2048
                assert 14 * 1024 * 1024 < sample["source_bytes"] <= 16 * 1024 * 1024
                assert sample["native_peak_rss_kib"] > 0
                print(f"OPENCODE_NATIVE_MEMORY_V{version} " + json.dumps(sample, sort_keys=True))
        print("WHEEL_OPENCODE_LARGE_DONOR_PASS", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("native", type=Path)
    parser.add_argument("pure", type=Path)
    parser.add_argument("--audit-command", type=Path, required=True)
    parser.add_argument("--decode-binary", type=Path)
    parser.add_argument("--work-parent", type=Path, default=Path("/tmp"))
    args = parser.parse_args()
    smoke(
        args.native.resolve(),
        args.pure.resolve(),
        args.audit_command.resolve(),
        args.work_parent.resolve(),
        args.decode_binary.resolve() if args.decode_binary else None,
    )
