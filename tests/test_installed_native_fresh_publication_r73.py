"""Opt-in R73 production CLI acceptance. Run only in an offline executor.

This is a future integration gate, not evidence the CLI supports this route.
The SDK's Web uploader is real; its HTTP effects and read-only observations
are confined to an isolated synthetic wheel copy. No production test hooks.
"""

import hashlib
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
from test_store import conversation

from ai_memory.privacy import MASKING_POLICY, snapshot_sha256
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store

pytestmark = pytest.mark.skipif(
    os.getenv("AI_MEMORY_R73_FRESH_PUBLICATION_GATE") != "1",
    reason="enable only for an installed candidate implementing ordinary native fresh publication",
)

SOURCE = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"
NOTEBOOK = "synthetic-fresh-notebook"

SITE = r"""
import contextlib, hashlib, json, os, sqlite3, sys
from pathlib import Path
from types import SimpleNamespace

root = Path(os.environ["HOME"])
scenario = json.loads((root / "sdk-fixture.json").read_bytes())

def event(name):
    with (root / "sdk-events.jsonl").open("a") as trace:
        trace.write(json.dumps([name, os.getpid()]) + "\n")

if not sys.flags.isolated and not scenario.get("allow_compatibility"):
    event("entered-python-cli")
    os._exit(79)

# Startup of an isolated policy worker is allowed, but never ownership by the
# Python sync engine (also catch a compatibility path launched with -I).
class ForbidPythonEngine:
    def find_spec(self, fullname, path=None, target=None):
        if (not scenario.get("allow_compatibility")
                and fullname in {"ai_memory.sync", "ai_memory.cli"}):
            event("entered-python-engine")
            os._exit(79)

sys.meta_path.insert(0, ForbidPythonEngine())

if "ai_memory.rust_mcp_policy3_worker" in sys.orig_argv:
    from ai_memory import privacy
    authoritative_find = privacy.find_sensitive
    def audited_find(text):
        result = authoritative_find(text)
        event("policy:" + hashlib.sha256(text.encode()).hexdigest())
        return result
    privacy.find_sensitive = audited_find

import httpx
import notebooklm
from notebooklm.auth import AuthTokens
from notebooklm.options import ClientConfig, WebBackendConfig
from notebooklm.rpc import RPCMethod

NOTEBOOK = "synthetic-fresh-notebook"
SOURCE = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"
archive = root / "archive.sqlite"
accepted = root / "accepted-body"

def current_title():
    if scenario["title"] is not None:
        return scenario["title"]
    with contextlib.closing(sqlite3.connect(archive)) as observer:
        row = observer.execute(
            "SELECT title FROM sync_jobs WHERE segment_id='SEG-001' AND revision=1"
        ).fetchone()
    assert row is not None
    return row[0]

def durable_grant():
    with contextlib.closing(sqlite3.connect(archive)) as observer:
        row = observer.execute(
            "SELECT j.stage,j.new_source_id,j.title,o.sha256,o.snapshot,o.masking_policy "
            "FROM sync_jobs j JOIN registered_sources r ON r.source_id=j.new_source_id "
            "JOIN outbound_revisions o ON o.segment_id=j.segment_id AND o.revision=j.revision "
            "WHERE j.stage='uploading' AND j.new_source_id=?", (SOURCE,),
        ).fetchone()
    assert row is not None and row[:2] == ("uploading", SOURCE)
    assert row[5] == 3 and row[3] == hashlib.sha256(row[4]).hexdigest()
    return row

async def http(request):
    command = request.headers.get("x-goog-upload-command")
    if command == "start":
        durable_grant()  # A separate SQLite connection must see the committed permit.
        event("start-after-durable-grant")
        return httpx.Response(200, headers={
            "x-goog-upload-url": "https://notebooklm.google.com/upload/_/?upload_id=test",
        })
    if command == "upload, finalize":
        raw = await request.aread()
        assert raw == durable_grant()[4]
        event("body")
        with accepted.open("xb") as out:  # An attempted duplicate is always a failure.
            out.write(raw)
        if scenario["lose_reply"]:
            raise httpx.ReadTimeout("synthetic lost finalize after consuming bytes")
        return httpx.Response(200, content=b"OK")
    method = request.url.params.get("rpcids")
    if method == RPCMethod.ADD_SOURCE_FILE.value:
        assert not accepted.exists()
        event("register")
        registered = scenario.get("returned_source") or ("invalid/source" if scenario.get("bad_registration") else SOURCE)
        data = [[[[registered], current_title(), [None, None, None, None, 0]]]]
    elif method == RPCMethod.GET_NOTEBOOK.value:
        data = [["Synthetic notebook", [], NOTEBOOK]]
    elif method == RPCMethod.GET_SOURCE.value:
        assert accepted.exists()
        event("readback")
        descriptor = [[SOURCE], current_title(), [None, None, None, None, 0]]
        data = [descriptor, None, None, [[accepted.read_text()]]]
    else:
        raise AssertionError("unexpected SDK request")
    chunk = json.dumps(["wrb.fr", method, json.dumps(data), None, None])
    return httpx.Response(200, content=f")]}}'\n{len(chunk)}\n{chunk}\n".encode())

transport = httpx.MockTransport(http)
httpx.AsyncClient._transport_for_url = lambda self, url: transport

@contextlib.asynccontextmanager
async def open_sdk(**_kwargs):
    token = AuthTokens(cookies={"SID":"synthetic"}, csrf_token="offline", session_id="offline")
    sdk = notebooklm.NotebookLMClient(token, config=ClientConfig(backend=WebBackendConfig()))
    async with sdk:
        event("open")
        reads = 0
        async def inventory(notebook, *, strict):
            nonlocal reads
            reads += 1
            assert notebook == NOTEBOOK and strict is True
            with contextlib.closing(sqlite3.connect(archive)) as observer:
                mapped = bool(observer.execute("SELECT 1 FROM source_map WHERE source_id=?", (SOURCE,)).fetchone())
                if reads == 2 and scenario.get("mapped_prior_check"):
                    row = observer.execute(
                        "SELECT verified_at,remote_state FROM source_receipts WHERE source_id=?",
                        (scenario["mapped_prior_check"],),
                    ).fetchone()
                    assert row is not None and row[0] > 1.0 and row[1] == "ready"
            event("inventory:mapped" if mapped else "inventory:unmapped")
            result = []
            rows = (scenario["relist_rows"] if reads == 2 and scenario.get("relist_rows") is not None
                    else scenario.get("prior_rows", []))
            for row in rows:
                result.append(SimpleNamespace(**row))
            if scenario.get("prior_source"):
                result.append(SimpleNamespace(id="unrelated-source", title=current_title(), is_ready=True))
            if accepted.exists() and not scenario.get("omit_registered"):
                result.append(SimpleNamespace(id=SOURCE, title=current_title(), is_ready=True))
            return result
        async def wait(notebook, source, **_kw):
            assert notebook == NOTEBOOK and source == SOURCE and accepted.exists()
            event("wait")
            if scenario.get("stop_at_wait"):
                import asyncio
                await asyncio.sleep(300)
            if scenario.get("omit_registered"):
                raise TimeoutError("synthetic source readiness remains unconfirmed")
            return SimpleNamespace(id=source, is_ready=True)
        async def delete(*args, **kwargs):
            event("unexpected-delete")
            raise AssertionError
        # Preserve the exact pinned UploadPipeline functions and real callback seam.
        sdk.sources.list = inventory
        sdk.sources.wait_until_ready = wait
        sdk.sources.delete = delete
        try:
            yield sdk
        finally:
            event("close")

notebooklm.NotebookLMClient.from_storage = staticmethod(open_sdk)
"""


RESIDENT_POLICY_AUDIT = r"""
import hashlib, json
from pathlib import Path
from ai_memory import privacy

marker = Path(sys.prefix) / "prequeue-oracle-config"
if marker.is_file():
    config = json.loads(marker.read_text())
    find = privacy.find_sensitive
    def audited_find(text):
        digest = hashlib.sha256(text.encode()).hexdigest()
        with Path(config["events"]).open("a") as trace:
            trace.write(json.dumps(["resident-policy:" + digest, os.getpid()]) + "\n")
        if config.get("deny_digest") in (digest, "*"):
            raise RuntimeError("synthetic oracle refusal")
        return find(text)
    privacy.find_sensitive = audited_find
"""


def invoke_prequeue(runtime, root, archive, title, *, deny_digest=None, **kwargs):
    marker = runtime / "prequeue-oracle-config"
    marker.write_text(json.dumps({"events": str(root / "sdk-events.jsonl"), "deny_digest": deny_digest}))
    try:
        return invoke(runtime, root, archive, title, **kwargs)
    finally:
        marker.unlink()


@pytest.fixture(scope="module")
def isolated_fresh_sdk(tmp_path_factory):
    root = tmp_path_factory.mktemp("r73-fresh-venv")
    root.chmod(0o700)
    source = Path(sys.executable).absolute().parent.parent
    runtime = root / "wheel"
    shutil.copytree(source, runtime, symlinks=True, ignore=shutil.ignore_patterns("__pycache__"))
    shim = runtime / "bin" / "ai-memory-python"
    original = shim.read_bytes().split(b"\n", 1)
    shim.write_bytes(b"#!" + os.fsencode(runtime / "bin" / "python") + b"\n" + original[1])
    private_site = runtime / Path(sysconfig.get_path("purelib")).relative_to(source)
    (private_site / "sitecustomize.py").write_text(
        "import os, sys\nif 'HOME' in os.environ:\n    exec(" + repr(SITE) + ")\n"
        "elif 'ai_memory.rust_mcp_policy3_worker' in sys.orig_argv:\n"
        "    exec(" + repr(RESIDENT_POLICY_AUDIT) + ")\n"
    )
    assert (runtime / "bin" / "ai-memory").read_bytes()[:4] == b"\x7fELF"
    return runtime


def seed(root, *, prepared=True, secret=None, unbuilt=False):
    root.chmod(0o700)
    archive = root / "archive.sqlite"
    storage = root / "synthetic-storage.json"
    storage.write_text("{}")
    storage.chmod(0o600)
    with Store(archive) as store:
        store.set_setting("notebook_id", NOTEBOOK)
        store.set_setting("storage_path", str(storage))
        store.set_setting("archive_instance_id", "aa" * 16)
        store.set_setting("receipt_key", "bb" * 32)
        source = conversation(external_id="r73-ordinary-native-fresh")
        if secret is not None:
            source["messages"][0]["text"] += f"\napi_key = {secret}\n"
        store.ingest(source)
        if unbuilt:
            return archive
        builder = SegmentBuilder(store)
        builder.build()
        segment, revision = store.connection.execute("SELECT id,revision FROM segments").fetchone()
        text = builder.render_outbound(segment)
        sha = snapshot_sha256(text)
        title = f"{segment}-r{revision}-{sha[:16]}.md"
        if not prepared:
            return archive, segment, revision, sha, title, text.encode()
        store.save_outbound(segment, revision, text)
        with store.connection:
            store.connection.execute(
                "INSERT INTO sync_jobs(segment_id,revision,title) VALUES(?,?,?)",
                (segment, revision, title),
            )
        out = store.workspace / "sync"
        out.mkdir(mode=0o700, parents=True)
        out.parent.chmod(0o700)
        work = out / title
        work.write_bytes(text.encode())
        work.chmod(0o600)
    return archive, segment, revision, sha, title, text.encode()


def invoke(runtime, root, archive, title, *, lose_reply=False, omit_registered=False,
           allow_compatibility=False, bad_registration=False, prior_source=False,
           prior_rows=(), returned_source=None, relist_rows=None, expect_decline=False,
           mapped_prior_check=None):
    (root / "sdk-fixture.json").write_text(json.dumps({
        "title": title, "lose_reply": lose_reply, "omit_registered": omit_registered,
        "allow_compatibility": allow_compatibility, "bad_registration": bad_registration,
        "prior_source": prior_source, "prior_rows": prior_rows, "returned_source": returned_source,
        "relist_rows": relist_rows, "mapped_prior_check": mapped_prior_check,
    }))
    result = subprocess.run(
        [runtime / "bin" / "ai-memory", "--db", archive, "sync"],
        env={"PATH": "/usr/bin:/bin", "HOME": str(root), "LC_ALL": "C.UTF-8"},
        cwd=root, input=b"", capture_output=True, timeout=30,
    )
    markers = root / "sdk-events.jsonl"
    events = [json.loads(line) for line in markers.read_text().splitlines()] if markers.exists() else []
    names = [name for name, _ in events]
    if expect_decline:
        assert names[-1:] == ["entered-python-cli"], (result.stdout, result.stderr, names)
        assert "entered-python-engine" not in names and "unexpected-delete" not in names
    else:
        assert not {"entered-python-cli", "entered-python-engine", "unexpected-delete"} & set(names)
    return result, names, events


@pytest.mark.parametrize("lose_reply", [False, True], ids=["confirmed", "finalize-unknown"])
def test_installed_r73_cli_ordinary_fresh_publication(tmp_path, isolated_fresh_sdk, lose_reply):
    archive, segment, revision, sha, title, raw = seed(tmp_path)
    result, first, events = invoke(isolated_fresh_sdk, tmp_path, archive, title, lose_reply=lose_reply)
    provider_events = [(name, pid) for name, pid in events if not name.startswith("policy:")]
    assert len({pid for _, pid in provider_events}) == 1
    assert first.index("policy:" + sha) < first.index("register")
    assert first.count("inventory:unmapped") == 1
    assert first.count("register") == first.count("start-after-durable-grant") == first.count("body") == 1
    assert [first.index(x) for x in (
        "inventory:unmapped", "register", "start-after-durable-grant", "body"
    )] == sorted(first.index(x) for x in (
        "inventory:unmapped", "register", "start-after-durable-grant", "body"
    ))
    assert (tmp_path / "accepted-body").read_bytes() == raw
    with closing(sqlite3.connect(archive)) as db:
        stage, source, phase = db.execute("SELECT stage,new_source_id,failure_phase FROM sync_jobs").fetchone()
        assert source == SOURCE
        assert db.execute("SELECT source_id FROM registered_sources").fetchall() == [(SOURCE,)]
        assert db.execute("SELECT sha256,snapshot FROM outbound_revisions").fetchall() == [(sha, raw)]
        if lose_reply:
            assert result.returncode != 0
            assert (stage, phase) in {("uploading", None), ("processing", "finalize_uncertain"), ("registered", None)}
            assert db.execute("SELECT count(*) FROM source_map").fetchone() == (0,)
            assert db.execute("SELECT count(*) FROM source_receipts").fetchone() == (0,)
        else:
            assert result.returncode == 0, (result.stdout, result.stderr)
            assert json.loads(result.stdout)["completed"] == 1
            assert stage == "done" and phase is None
            assert "wait" in first and "readback" in first and "inventory:mapped" in first
            assert first.index("body") < first.index("wait") < first.index("readback") < first.index("inventory:mapped")
            assert db.execute("SELECT segment_id,source_id,revision FROM source_map").fetchall() == [(segment, SOURCE, revision)]
            assert db.execute(
                "SELECT segment_id,revision,masking_policy,sha256,remote_state FROM source_receipts"
            ).fetchall() == [(segment, revision, MASKING_POLICY, sha, "ready")]

    # Two independent invocations with transient omission of the uncertain
    # source must not replay, even when both process/adapter contexts close.
    for _ in range(2 if lose_reply else 1):
        result, all_events, _ = invoke(
            isolated_fresh_sdk, tmp_path, archive, title, omit_registered=lose_reply,
            allow_compatibility=True,
        )
        assert all_events.count("register") == all_events.count("start-after-durable-grant") == all_events.count("body") == 1
        if lose_reply:
            assert result.returncode != 0
            with closing(sqlite3.connect(archive)) as db:
                assert db.execute("SELECT stage,new_source_id FROM sync_jobs").fetchone() in {
                    ("uploading", SOURCE), ("processing", SOURCE), ("registered", SOURCE),
                }
                assert db.execute("SELECT count(*) FROM source_map").fetchone() == (0,)
        else:
            assert result.returncode == 0 and json.loads(result.stdout)["completed"] == 0


def test_installed_fresh_policy_denial_never_starts_sdk(tmp_path, isolated_fresh_sdk):
    archive, segment, revision, _sha, title, raw = seed(tmp_path)
    with Store(archive, existing=True) as store:
        hidden = raw + b"\nExample secret: sk-abcdefghijklmnopqrstuv0123456789\n"
        digest = hashlib.sha256(hidden).hexdigest()
        replacement = f"{segment}-r{revision}-{digest[:16]}.md"
        work = store.workspace / "sync"
        (work / title).unlink()
        (work / replacement).write_bytes(hidden)
        (work / replacement).chmod(0o600)
        with store.connection:
            store.connection.execute(
                "UPDATE outbound_revisions SET sha256=?, snapshot=? WHERE segment_id=?",
                (digest, hidden, segment),
            )
            store.connection.execute(
                "UPDATE sync_jobs SET title=? WHERE segment_id=?",
                (replacement, segment),
            )
    result, names, _events = invoke(isolated_fresh_sdk, tmp_path, archive, replacement)
    assert result.returncode != 0
    assert not {"open", "register", "start-after-durable-grant", "body"} & set(names)
    with closing(sqlite3.connect(archive)) as db:
        assert db.execute("SELECT stage,new_source_id FROM sync_jobs").fetchall() == [("pending", None)]
        assert db.execute("SELECT count(*) FROM registered_sources").fetchone() == (0,)
        assert db.execute("SELECT count(*) FROM source_map").fetchone() == (0,)


def test_installed_sync_owner_does_not_accept_a_detached_packet(tmp_path, isolated_fresh_sdk):
    root, runtime = tmp_path, isolated_fresh_sdk
    root.chmod(0o700)
    owner = runtime / "bin" / "memory-rust-sync-owner"
    (root / "sdk-fixture.json").write_text("{}")
    result = subprocess.run(
        [owner, "--owned-first-publication-v2", "3"],
        env={"PATH": "/usr/bin:/bin", "HOME": str(root), "LC_ALL": "C.UTF-8"},
        cwd=root, input=b"", capture_output=True, timeout=5,
    )
    assert not (root / "sdk-events.jsonl").exists()
    assert result.returncode != 0



def test_installed_first_owner_refuses_unverified_provider_registration(tmp_path, isolated_fresh_sdk):
    archive, _seg, _rev, _sha, title, _raw = seed(tmp_path)
    result, names, _events = invoke(
        isolated_fresh_sdk, tmp_path, archive, title, bad_registration=True,
    )
    assert result.returncode != 0
    assert names.count("register") == 1 and "start-after-durable-grant" not in names
    assert "body" not in names
    with closing(sqlite3.connect(archive)) as db:
        assert db.execute("SELECT stage,new_source_id FROM sync_jobs").fetchall() == [("uploading", None)]
        assert db.execute("SELECT count(*) FROM registered_sources").fetchone() == (0,)


@pytest.mark.parametrize("case", ["title-collision", "missing-title", "49-slots", "50-slots"])
def test_installed_first_owner_declines_unqualified_inventory_before_grant(
    tmp_path, isolated_fresh_sdk, case,
):
    archive, _seg, _rev, _sha, title, _raw = seed(tmp_path)
    rows = prior_rows(int(case.split("-")[0])) if case.endswith("-slots") else []
    if case == "missing-title":
        rows = [dict(prior_rows(1)[0], title=None)]
    result, names, events = invoke(
        isolated_fresh_sdk, tmp_path, archive, title,
        prior_source=case == "title-collision", prior_rows=rows, allow_compatibility=True,
    )
    first_sdk = next(pid for event, pid in events if event == "open")
    assert [event for event, pid in events if pid == first_sdk] == [
        "open", "inventory:unmapped", "close",
    ]
    # The existing compatibility route sees the existing source too.
    assert names.count("inventory:unmapped") >= 2
    assert names.count("register") <= 1 and names.count("body") <= 1


def prior_rows(count):
    return [
        dict(id=f"foreign-{count-index}", title=f"Foreign {index}", is_ready=index % 2 == 0,
             drive_document_id=f"drive-{index}" if index % 3 == 0 else None)
        for index in range(count)
    ]


@pytest.mark.parametrize("count", [1, 3, 48])
def test_native_first_publication_preserves_complete_foreign_inventory(tmp_path, isolated_fresh_sdk, count):
    archive, _seg, _rev, _sha, title, raw = seed(tmp_path)
    rows = prior_rows(count)
    result, names, events = invoke(isolated_fresh_sdk, tmp_path, archive, title, prior_rows=rows)
    assert result.returncode == 0, (result.stdout, result.stderr)
    assert json.loads(result.stdout)["completed"] == 1
    assert (tmp_path / "accepted-body").read_bytes() == raw
    provider = [(name, pid) for name, pid in events if not name.startswith("policy:")]
    assert len({pid for _, pid in provider}) == 1
    assert names.count("body") == names.count("inventory:unmapped") == names.count("inventory:mapped") == 1
    with closing(sqlite3.connect(archive)) as db:
        assert db.execute("SELECT stage,new_source_id,prior_source_ids,old_source_ids FROM sync_jobs").fetchone() == (
            "done", SOURCE, json.dumps([row["id"] for row in rows], separators=(",", ":")), "[]",
        )
        assert db.execute("SELECT source_id FROM source_map").fetchall() == [(SOURCE,)]


@pytest.mark.parametrize("case", ["reuse", "duplicate", "invalid"])
def test_native_first_publication_nonempty_inventory_cannot_grant_bad_registration(
    tmp_path, isolated_fresh_sdk, case,
):
    archive, _seg, _rev, _sha, title, _raw = seed(tmp_path)
    rows = prior_rows(2)
    if case == "duplicate":
        rows.append(rows[0])
    if case == "invalid":
        rows.append(dict(rows[0], id="invalid/source"))
    result, names, _events = invoke(
        isolated_fresh_sdk, tmp_path, archive, title, prior_rows=rows,
        returned_source=rows[0]["id"] if case == "reuse" else None,
    )
    assert result.returncode != 0
    assert names.count("register") == (1 if case == "reuse" else 0)
    assert "start-after-durable-grant" not in names and "body" not in names
    with closing(sqlite3.connect(archive)) as db:
        assert db.execute("SELECT stage,new_source_id FROM sync_jobs").fetchall() == [
            ("uploading" if case == "reuse" else "pending", None),
        ]
        assert db.execute("SELECT source_id FROM registered_sources").fetchall() == []

MAPPED = "incumbent-ready-source"


def seed_mapped_predecessor(root):
    archive, segment, revision, sha, prior_title, prior_bytes = seed(root)
    with Store(archive, existing=True) as store:
        with store.connection as db:
            db.execute("UPDATE segments SET state='sealed' WHERE id=?", (segment,))
            db.execute("UPDATE sync_jobs SET stage='done',new_source_id=?,prior_source_ids='[]'",
                       (MAPPED,))
            db.execute("INSERT INTO registered_sources VALUES(?)", (MAPPED,))
            db.execute("INSERT INTO source_map VALUES(?,?,?)", (segment, MAPPED, revision))
            db.execute(
                "INSERT INTO source_receipts(source_id,segment_id,revision,masking_policy,sha256,verified_at,remote_state) "
                "VALUES(?,?,?,?,?,1.0,'ready')", (MAPPED, segment, revision, MASKING_POLICY, sha),
            )
        (store.workspace / "sync" / prior_title).unlink()
        store.ingest(conversation(external_id="r75-fresh-after-existing"))
        builder = SegmentBuilder(store)
        builder.build()
        new_segment, new_revision = store.connection.execute(
            "SELECT id,revision FROM segments WHERE id!=?", (segment,),
        ).fetchone()
        snapshot = builder.render_outbound(new_segment)
        digest = snapshot_sha256(snapshot)
        title = f"{new_segment}-r{new_revision}-{digest[:16]}.md"
        store.save_outbound(new_segment, new_revision, snapshot)
        with store.connection:
            store.connection.execute(
                "INSERT INTO sync_jobs(segment_id,revision,title) VALUES(?,?,?)",
                (new_segment, new_revision, title),
            )
        work = store.workspace / "sync" / title
        work.write_bytes(snapshot.encode())
        work.chmod(0o600)
    prior = (segment, revision, sha, prior_title, prior_bytes)
    fresh = (new_segment, new_revision, digest, title, snapshot.encode())
    return archive, prior, fresh


@pytest.mark.parametrize("case", ["exact", "missing", "unready", "unknown", "collision", "second-missing", "second-unready"])
def test_r75_mapped_predecessor_and_fresh_markdown_use_two_lists_on_one_sdk(
    tmp_path, isolated_fresh_sdk, case,
):
    archive, prior, fresh = seed_mapped_predecessor(tmp_path)
    segment, revision, prior_sha, prior_title, prior_bytes = prior
    fresh_segment, fresh_revision, fresh_sha, title, fresh_bytes = fresh
    expected = {"id": MAPPED, "title": prior_title, "is_ready": True}
    rows = {
        "missing": [],
        "unready": [{**expected, "is_ready": False}],
        "unknown": [expected, {**expected, "id": "unrelated-source", "title": "Other"}],
        "collision": [{**expected, "title": title}],
    }.get(case, [expected])
    second = {"second-missing": [], "second-unready": [{**expected, "is_ready": False}]}.get(case)
    before_write_decline = case in {"missing", "unready", "unknown", "collision"}

    def unchanged_rows(db):
        return [
            db.execute(query, params).fetchall()
            for query, params in (
                ("SELECT * FROM segments WHERE id=?", (segment,)),
                ("SELECT * FROM sync_jobs WHERE segment_id=?", (segment,)),
                ("SELECT * FROM registered_sources WHERE source_id=?", (MAPPED,)),
                ("SELECT * FROM source_map WHERE source_id=?", (MAPPED,)),
                ("SELECT * FROM outbound_revisions WHERE segment_id=?", (segment,)),
                ("SELECT source_id,segment_id,revision,masking_policy,sha256,remote_state "
                 "FROM source_receipts WHERE source_id=?", (MAPPED,)),
            )
        ]

    with closing(sqlite3.connect(archive)) as before:
        prior_rows = unchanged_rows(before)
    result, names, events = invoke(
        isolated_fresh_sdk, tmp_path, archive, title, prior_rows=rows,
        relist_rows=second, expect_decline=before_write_decline, mapped_prior_check=MAPPED,
    )
    with closing(sqlite3.connect(archive)) as db:
        assert unchanged_rows(db) == prior_rows
        mapped_time = db.execute(
            "SELECT verified_at FROM source_receipts WHERE source_id=?", (MAPPED,),
        ).fetchone()[0]
        assert (mapped_time == 1.0) == before_write_decline
        assert db.execute(
            "SELECT source_id,segment_id,revision,sha256,remote_state FROM source_receipts WHERE source_id=?",
            (MAPPED,),
        ).fetchone() == (MAPPED, segment, revision, prior_sha, "ready")
        assert db.execute(
            "SELECT snapshot FROM outbound_revisions WHERE segment_id=? AND revision=?",
            (segment, revision),
        ).fetchone() == (prior_bytes,)
        assert db.execute("SELECT segment_id,revision FROM source_map WHERE source_id=?", (MAPPED,)).fetchone() == (
            segment, revision,
        )
        stage = db.execute(
            "SELECT stage,new_source_id,prior_source_ids,old_source_ids FROM sync_jobs WHERE segment_id=?",
            (fresh_segment,),
        ).fetchone()
        if case == "exact":
            assert result.returncode == 0, (result.stdout, result.stderr, names)
            assert json.loads(result.stdout)["completed"] == 1
            assert (tmp_path / "accepted-body").read_bytes() == fresh_bytes
            assert names == [
                "policy:" + fresh_sha, "open", "inventory:unmapped", "inventory:unmapped",
                "register", "start-after-durable-grant", "body", "wait", "readback",
                "inventory:mapped", "close",
            ]
            assert len({pid for name, pid in events if not name.startswith("policy:")}) == 1
            assert stage == ("done", SOURCE, json.dumps([MAPPED]), "[]")
            assert db.execute(
                "SELECT segment_id,revision,sha256,remote_state FROM source_receipts WHERE source_id=?", (SOURCE,),
            ).fetchone() == (fresh_segment, fresh_revision, fresh_sha, "ready")
        else:
            assert result.returncode != 0
            assert "body" not in names and "register" not in names
            assert stage == ("pending", None, None, "[]")
            sdk = [name for name, _ in events if not name.startswith("policy:")]
            observations = ["inventory:unmapped"] * (1 if before_write_decline else 2)
            assert sdk == ["open", *observations, "close"] + (["entered-python-cli"] if before_write_decline else [])


@pytest.mark.parametrize("lost", [False, True], ids=["confirmed", "response-lost"])
def test_installed_native_sync_prepares_unapproved_snapshot(tmp_path, isolated_fresh_sdk, lost):
    secret = "sk-abcdefghijklmnopqrstuv0123456789"
    archive, segment, revision, sha, title, raw = seed(tmp_path, prepared=False, secret=secret)
    assert secret.encode() not in raw
    assert not (tmp_path / "archive.sqlite.files" / "sync").exists()
    with closing(sqlite3.connect(archive)) as db:
        assert db.execute("SELECT count(*) FROM sync_jobs").fetchone() == (0,)
        assert db.execute("SELECT count(*) FROM outbound_revisions").fetchone() == (0,)
    result, events, _ = invoke_prequeue(isolated_fresh_sdk, tmp_path, archive, title, lose_reply=lost)
    assert events.count("register") == events.count("body") == 1, (result, events)
    assert (tmp_path / "accepted-body").read_bytes() == raw
    assert (tmp_path / "archive.sqlite.files" / "sync" / title).read_bytes() == raw
    assert events.index("resident-policy:" + sha) < events.index("register")
    with closing(sqlite3.connect(archive)) as db:
        assert db.execute(
            "SELECT segment_id,revision,sha256,snapshot FROM outbound_revisions"
        ).fetchall() == [(segment, revision, sha, raw)]
        stage, source, phase = db.execute("SELECT stage,new_source_id,failure_phase FROM sync_jobs").fetchone()
    assert source == SOURCE
    if lost:
        assert result.returncode != 0 and stage != "done"
        for _ in range(2):
            _, observed, _ = invoke(isolated_fresh_sdk, tmp_path, archive, title,
                                    omit_registered=True, allow_compatibility=True)
            assert observed.count("register") == observed.count("body") == 1
    else:
        assert result.returncode == 0 and (stage, phase) == ("done", None)
        assert json.loads(result.stdout)["completed"] == 1


def test_installed_native_sync_prequeue_retains_local_approval_when_inventory_conflicts(
    tmp_path, isolated_fresh_sdk
):
    archive, segment, revision, sha, title, raw = seed(tmp_path, prepared=False)
    result, events, _ = invoke(isolated_fresh_sdk, tmp_path, archive, title, prior_source=True)
    assert result.returncode != 0 and events.count("inventory:unmapped") == 1, (result, events)
    assert "close" in events and "register" not in events and "body" not in events
    with closing(sqlite3.connect(archive)) as db:
        assert db.execute("SELECT stage,attempts,new_source_id FROM sync_jobs").fetchall() == [
            ("pending", 0, None)
        ]
        assert db.execute("SELECT sha256,snapshot FROM outbound_revisions").fetchall() == [(sha, raw)]



def test_installed_native_sync_prequeue_refuses_policy_without_queue_or_sdk(tmp_path, isolated_fresh_sdk):
    archive, _, _, sha, title, _ = seed(tmp_path, prepared=False)
    result, events, _ = invoke_prequeue(isolated_fresh_sdk, tmp_path, archive, title, deny_digest=sha)
    assert result.returncode != 0
    assert "resident-policy:" + sha in events and "open" not in events and "body" not in events
    assert not (tmp_path / "archive.sqlite.files" / "sync").exists()
    with closing(sqlite3.connect(archive)) as db:
        assert db.execute("SELECT count(*) FROM sync_jobs").fetchone() == (0,)
        assert db.execute("SELECT count(*) FROM outbound_revisions").fetchone() == (0,)



@pytest.mark.parametrize("lost", [False, True], ids=["confirmed", "finalize-lost"])
def test_installed_native_sync_builds_first_segment_from_ingested_archive(tmp_path, isolated_fresh_sdk, lost):
    secret = "sk-abcdefghijklmnopqrstuv0123456789"
    archive = seed(tmp_path, secret=secret, unbuilt=True)
    with closing(sqlite3.connect(archive)) as db:
        assert db.execute("SELECT count(*) FROM segments").fetchone() == (0,)
    result, events, _ = invoke_prequeue(isolated_fresh_sdk, tmp_path, archive, None, lose_reply=lost)
    assert events.count("register") == events.count("body") == 1, (result, events)
    accepted = (tmp_path / "accepted-body").read_bytes()
    assert secret.encode() not in accepted
    with Store(archive, existing=True) as store:
        assert store.connection.execute(
            "SELECT id,revision FROM segments").fetchall()[0][:] == ("SEG-001", 1)
        assert secret in store.connection.execute("SELECT text FROM messages").fetchone()[0]
        expected = SegmentBuilder(store).render_outbound("SEG-001").encode()
        assert accepted == expected
        stage, source, title = store.connection.execute(
            "SELECT stage,new_source_id,title FROM sync_jobs").fetchone()
        assert source == SOURCE
    assert (tmp_path / "archive.sqlite.files" / "sync" / title).read_bytes() == accepted
    assert events.index("resident-policy:" + hashlib.sha256(accepted).hexdigest()) < events.index("register")
    if lost:
        assert result.returncode != 0 and stage != "done"
        _, replay, _ = invoke(isolated_fresh_sdk, tmp_path, archive, title,
                              omit_registered=True, allow_compatibility=True)
        assert replay.count("register") == replay.count("body") == 1
    else:
        assert result.returncode == 0 and stage == "done"


def test_installed_native_sync_unbuilt_policy_refusal_rolls_back_segment(tmp_path, isolated_fresh_sdk):
    archive = seed(tmp_path, unbuilt=True)
    result, events, _ = invoke_prequeue(isolated_fresh_sdk, tmp_path, archive, None, deny_digest="*")
    assert result.returncode != 0 and "open" not in events and "body" not in events
    assert any(event.startswith("resident-policy:") for event in events), events
    assert not (tmp_path / "archive.sqlite.files" / "sync").exists()
    with closing(sqlite3.connect(archive)) as db:
        for table in ("segments", "segment_messages", "segment_metadata", "sync_jobs", "outbound_revisions"):
            assert db.execute(f"SELECT count(*) FROM {table}").fetchone() == (0,)
        assert db.execute("SELECT count(*) FROM messages").fetchone() == (1,)
