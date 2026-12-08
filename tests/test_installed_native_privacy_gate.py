"""Opt-in installed gate for approved snapshot privacy verification only."""

import json
import os
import shutil
import sqlite3
import subprocess
import sys
import sysconfig
from contextlib import closing
from pathlib import Path

import pytest
from test_installed_native_fresh_publication_r73 import SITE, SOURCE, seed
from test_store import conversation

from ai_memory.privacy import MASKING_POLICY, snapshot_sha256
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store

pytestmark = pytest.mark.skipif(
    os.getenv("AI_MEMORY_NATIVE_PRIVACY_GATE") != "1",
    reason="only enable on the paired installed privacy verifier candidate",
)

AUDIT = """
import hashlib, json, os, sys
from pathlib import Path
if 'ai_memory.rust_mcp_policy3_worker' in sys.orig_argv:
    import runpy
    path = (Path(os.environ['HOME']) / 'privacy-events.jsonl'
            if 'HOME' in os.environ else Path(sys.prefix) / 'resident-privacy-events.jsonl')
    def record(kind, sha=None):
        with path.open('a') as stream:
            stream.write(json.dumps([kind, sha, os.getpid()]) + '\\n')
    record('start')
    # -m executes the script in __main__, not the imported module. Trace the
    # actual entry rather than installing a mock oracle or importing it twice.
    def observe(frame, event, arg):
        if (event == 'call' and frame.f_code.co_name == '_verify_outbound'
                and frame.f_globals.get('__spec__') is not None
                and frame.f_globals['__spec__'].name == 'ai_memory.rust_mcp_policy3_worker'):
            record('verify_outbound', hashlib.sha256(frame.f_locals['text'].encode()).hexdigest())
    sys.setprofile(observe)
"""


@pytest.fixture(scope="module")
def privacy_runtime(tmp_path_factory):
    root = tmp_path_factory.mktemp("privacy-runtime")
    root.chmod(0o700)
    source = Path(sys.prefix).resolve()
    runtime = root / "wheel"
    shutil.copytree(source, runtime, symlinks=True, ignore=shutil.ignore_patterns("__pycache__"))
    shim = runtime / "bin" / "ai-memory-python"
    first, rest = shim.read_bytes().split(b"\n", 1)
    assert first.startswith(b"#!")
    shim.write_bytes(b"#!" + os.fsencode(runtime / "bin" / "python") + b"\n" + rest)
    private_site = runtime / Path(sysconfig.get_path("purelib")).relative_to(source)
    (private_site / "sitecustomize.py").write_text(
        AUDIT + "\nif 'HOME' in os.environ:\n    exec(" + repr(SITE) + ")\n"
    )
    assert (runtime / "bin" / "ai-memory").read_bytes()[:4] == b"\x7fELF"
    return runtime


def approved(root, case, *, prepared=True):
    archive = seed(root, unbuilt=True)
    with Store(archive, existing=True) as store:
        packet = conversation(
            title="A plain title", project="Memory", models=["fixture"],
            external_id="r73-ordinary-native-fresh",
        )
        packet["messages"][0]["text"] = (
            "The small brown fox ran past the quiet meadow."
            if case != "unsupported" else "A small example\n\n```python\nx = 1\n```"
        )
        store.ingest(packet)
        builder = SegmentBuilder(store)
        builder.build()
        segment, revision = store.connection.execute("SELECT id,revision FROM segments").fetchone()
        raw = builder.render_outbound(segment).encode()
        if case == "hazard":
            # Simulate coherent local corruption: digest, legacy approval
            # receipt, and disk bytes all match this unsafe revision.
            raw += b"\napi_key = sk-abcdefghijklmnopqrstuv0123456789\n"
        elif case == "yaml-split":
            # Each body alone is allowed: together the intervening heading
            # does not reset the original YAML default indentation context.
            raw += b'\n### User\n\npassword:\n\n### ChatGPT\n\n  default: "blue canoe"\n'
        sha = snapshot_sha256(raw)
        title = f"{segment}-r{revision}-{sha[:16]}.md"
        if not prepared:
            return archive, segment, revision, title, sha, raw
        store.save_outbound(segment, revision, raw.decode())
        with store.connection:
            store.connection.execute(
                "INSERT INTO sync_jobs(segment_id,revision,title) VALUES(?,?,?)",
                (segment, revision, title),
            )
        out = store.workspace / "sync"
        out.mkdir(mode=0o700, parents=True)
        out.parent.chmod(0o700)
        work = out / title
        work.write_bytes(raw)
        work.chmod(0o600)
    return archive, segment, revision, title, sha, raw


@pytest.mark.parametrize("case", ["plain", "unsupported", "hazard", "yaml-split"])
def test_installed_verified_snapshot_uses_native_negative_only(tmp_path, privacy_runtime, case):
    archive, segment, revision, title, sha, raw = approved(tmp_path, case)
    (tmp_path / "sdk-fixture.json").write_text(json.dumps({"title": title, "lose_reply": False}))
    result = subprocess.run(
        [privacy_runtime / "bin" / "ai-memory", "--db", archive, "sync"],
        env={"PATH": "/usr/bin:/bin", "HOME": str(tmp_path), "LC_ALL": "C.UTF-8"},
        cwd=tmp_path, input=b"", capture_output=True, timeout=30,
    )

    def events(name):
        path = tmp_path / name
        return [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []

    privacy = events("privacy-events.jsonl")
    sdk = [name for name, _ in events("sdk-events.jsonl")]
    assert not {"entered-python-cli", "entered-python-engine", "unexpected-delete"} & set(sdk)
    if case == "plain":
        assert privacy == [], privacy
    else:
        assert [row[:2] for row in privacy] == [["start", None], ["verify_outbound", sha]], privacy
        assert len({pid for _, _, pid in privacy}) == 1

    with closing(sqlite3.connect(archive)) as db:
        assert db.execute(
            "SELECT segment_id,revision,sha256,snapshot FROM outbound_revisions"
        ).fetchall() == [(segment, revision, sha, raw)]
        if case in {"hazard", "yaml-split"}:
            assert result.returncode != 0
            assert sdk == []
            assert not (tmp_path / "accepted-body").exists()
            assert db.execute("SELECT stage,new_source_id,attempts FROM sync_jobs").fetchall() == [
                ("pending", None, 0),
            ]
            for table in ("source_map", "registered_sources", "source_receipts"):
                assert db.execute(f"SELECT count(*) FROM {table}").fetchone() == (0,)
            return
        assert result.returncode == 0, (result.stdout, result.stderr, sdk)
        assert json.loads(result.stdout)["completed"] == 1
        assert sdk.count("register") == sdk.count("start-after-durable-grant") == sdk.count("body") == 1
        assert sdk.index("start-after-durable-grant") < sdk.index("body") < sdk.index("readback") < sdk.index("inventory:mapped")
        assert (tmp_path / "accepted-body").read_bytes() == raw
        assert db.execute("SELECT segment_id,revision,source_id FROM source_map").fetchall() == [
            (segment, revision, SOURCE),
        ]
        assert db.execute("SELECT sha256,masking_policy,remote_state FROM source_receipts").fetchall() == [
            (sha, MASKING_POLICY, "ready"),
        ]



@pytest.mark.parametrize("case", ["plain", "unsupported"])
def test_installed_draft_uses_native_whole_proof_or_canonical(tmp_path, privacy_runtime, case):
    archive, segment, revision, title, sha, raw = approved(tmp_path, case, prepared=False)
    resident_log = privacy_runtime / "resident-privacy-events.jsonl"
    if resident_log.exists():
        resident_log.unlink()
    with closing(sqlite3.connect(archive)) as db:
        assert db.execute("SELECT count(*) FROM outbound_revisions").fetchone() == (0,)
        assert db.execute("SELECT count(*) FROM sync_jobs").fetchone() == (0,)
    (tmp_path / "sdk-fixture.json").write_text(json.dumps({"title": title, "lose_reply": False}))
    result = subprocess.run(
        [privacy_runtime / "bin" / "ai-memory", "--db", archive, "sync"],
        env={"PATH": "/usr/bin:/bin", "HOME": str(tmp_path), "LC_ALL": "C.UTF-8"},
        cwd=tmp_path, input=b"", capture_output=True, timeout=30,
    )
    assert result.returncode == 0, (result.stdout, result.stderr)
    assert json.loads(result.stdout)["completed"] == 1
    assert (tmp_path / "accepted-body").read_bytes() == raw
    sdk = [json.loads(line)[0] for line in (tmp_path / "sdk-events.jsonl").read_text().splitlines()]
    assert not {"entered-python-cli", "entered-python-engine", "unexpected-delete"} & set(sdk)
    assert sdk.count("start-after-durable-grant") == sdk.count("register") == sdk.count("body") == 1
    assert not (tmp_path / "privacy-events.jsonl").exists()
    if case == "plain":
        assert not resident_log.exists()
    else:
        resident = [json.loads(line)[:2] for line in resident_log.read_text().splitlines()]
        assert resident == [["start", None], ["verify_outbound", sha]]
    with closing(sqlite3.connect(archive)) as db:
        assert db.execute("SELECT segment_id,revision,sha256,snapshot FROM outbound_revisions").fetchall() == [
            (segment, revision, sha, raw),
        ]
        assert db.execute("SELECT stage,new_source_id FROM sync_jobs").fetchall() == [("done", SOURCE)]


@pytest.mark.parametrize("prepared", [True, False], ids=["prepared", "draft"])
def test_policy_installation_change_disables_native_proof(tmp_path, privacy_runtime, prepared):
    archive, _, _, title, sha, raw = approved(tmp_path, "plain", prepared=prepared)
    path = next(privacy_runtime.glob("lib/python*/site-packages/ai_memory/privacy.py"))
    original = path.read_bytes()
    resident_log = privacy_runtime / "resident-privacy-events.jsonl"
    resident_log.unlink(missing_ok=True)
    try:
        # Change the installed file without changing the Python rules. This
        # must select the packed installation's canonical worker.
        path.write_bytes(original + b"\n# variant of the audited source\n")
        (tmp_path / "sdk-fixture.json").write_text(json.dumps({"title": title, "lose_reply": False}))
        result = subprocess.run(
            [privacy_runtime / "bin" / "ai-memory", "--db", archive, "sync"],
            env={"PATH": "/usr/bin:/bin", "HOME": str(tmp_path), "LC_ALL": "C.UTF-8"},
            cwd=tmp_path, input=b"", capture_output=True, timeout=30,
        )
    finally:
        path.write_bytes(original)
    assert result.returncode == 0, (result.stdout, result.stderr)
    assert json.loads(result.stdout)["completed"] == 1
    assert (tmp_path / "accepted-body").read_bytes() == raw
    if not prepared:
        assert not (tmp_path / "privacy-events.jsonl").exists()
    log = tmp_path / "privacy-events.jsonl" if prepared else resident_log
    assert [json.loads(line)[:2] for line in log.read_text().splitlines()] == [
        ["start", None], ["verify_outbound", sha],
    ]
