"""Synthetic export approval only; never a live provider or account."""
import pytest

from test_store import conversation
from test_sync import Remote
from test_web_docs_sync import Docs, Notebook

from ai_memory.outbound_policy import OUTBOUND_POLICY
from ai_memory.privacy import MASKING_POLICY, snapshot_sha256
from ai_memory.preview import preview
from ai_memory.revisions import receipt_marker
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine, _filename
from ai_memory.web_docs_publication import enable_web_docs

RAW = 'password=synthetic_only_pass\napi_key: synthetic_only_key\nclient_secret:\n  default: "synthetic_only_default"'

def add(store):
    chat = conversation(title="synthetic raw snapshot")
    chat["messages"][0]["text"] = RAW
    return store.ingest(chat)

async def test_new_notebooklm_snapshot_is_raw_and_receipted(tmp_path):
    with Store(tmp_path / "archive.db") as store:
        cid = add(store)
        builder = SegmentBuilder(store)
        remote = Remote()
        report = await SyncEngine(store, builder, remote, tmp_path / "sync").run_once()
        assert report["blocked"] == [] and report["completed"] == 1
        body = next(iter(remote.sources.values()))["text"]
        assert RAW in body and "masking_policy: 4" in body
        text = preview(store, cid)["segments"][0]
        assert text["text"] == body and not text["blocked"]
        saved = store.connection.execute("SELECT masking_policy,sha256,snapshot FROM outbound_revisions").fetchone()
        assert tuple(saved) == (OUTBOUND_POLICY, snapshot_sha256(body), body.encode())
        receipt = store.connection.execute("SELECT masking_policy,sha256 FROM source_receipts").fetchone()
        assert tuple(receipt) == (OUTBOUND_POLICY, saved[1])

async def test_google_docs_receives_same_synthetic_raw_text(tmp_path):
    with Store(tmp_path / "archive.db") as store:
        add(store)
        store.set_setting("notebook_id", "synthetic-only")
        enable_web_docs(store, 3)
        docs, notebook = Docs(), Notebook()
        report = await SyncEngine(store, SegmentBuilder(store), notebook, tmp_path / "sync", docs_client=docs).run_once()
        assert report["blocked"] == [] and report["completed"] == 1
        assert RAW in next(iter(docs.documents.values()))

@pytest.mark.parametrize("possibly_sent", [False, True])
async def test_policy3_snapshot_never_overwritten_or_replayed(tmp_path, possibly_sent):
    with Store(tmp_path / "archive.db") as store:
        add(store)
        builder = SegmentBuilder(store)
        builder.build()
        seg, rev = store.connection.execute("SELECT id,revision FROM segments").fetchone()
        marker = receipt_marker(store, seg, rev, policy=MASKING_POLICY)
        old = f"masking_policy: 3\narchive_receipt: {marker}\npassword=***\n"
        title = _filename(seg, rev, old)
        raw = old.encode()
        out = tmp_path / "sync"
        engine = SyncEngine(store, builder, Remote(), out)
        engine._write_snapshot(title, old, segment_id=seg)
        with store.connection as db:
            db.execute("INSERT INTO outbound_revisions VALUES(?,?,?,?,?)", (seg,rev,MASKING_POLICY,snapshot_sha256(raw),raw))
            db.execute("INSERT INTO sync_jobs (segment_id,revision,title,stage) VALUES(?,?,?,?)", (seg,rev,title,"uncertain" if possibly_sent else "pending"))
        report = await engine.run_once()
        assert tuple(store.connection.execute("SELECT masking_policy,snapshot FROM outbound_revisions WHERE segment_id=? AND revision=?", (seg,rev)).fetchone()) == (MASKING_POLICY,raw)
        assert (out/title).read_bytes() == raw
        sent = [x for x in engine.adapter.operations if x[0]=="upload"]
        if possibly_sent:
            assert not sent and report["deferred"] > 0
        else:
            assert len(sent)==1 and sent[0][1]!=title
            assert RAW in next(iter(engine.adapter.sources.values()))["text"]

async def test_raw_lost_ack_is_reconciled_without_repeat_upload(tmp_path):
    with Store(tmp_path / "archive.db") as store:
        add(store)
        remote = Remote()
        remote.lose_response = True
        engine = SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "sync")
        first = await engine.run_once()
        assert first["completed"] == 0
        assert RAW in next(iter(remote.sources.values()))["text"]
        with store.connection as db:
            db.execute("UPDATE sync_jobs SET next_attempt=0")
        second = await engine.run_once()
        assert second["completed"] == 1, second
        assert len([x for x in remote.operations if x[0] == "upload"]) == 1

async def test_raw_tracked_registration_commits_before_body(tmp_path):
    with Store(tmp_path / "archive.db") as store:
        add(store)
        class Tracked(Remote):
            async def upload_tracked(self, path, title, on_registration):
                on_registration("source-tracked")
                with Store(store.path, existing=True) as other:
                    assert other.connection.execute(
                        "SELECT new_source_id,stage FROM sync_jobs"
                    ).fetchone()[:] == ("source-tracked", "uploading")
                self.sources["source-tracked"] = {
                    "title": title, "ready": False, "text": path.read_bytes().decode()
                }
                return "source-tracked"

        remote = Tracked()
        result = await SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "sync").run_once()
        assert result["completed"] == 1 and result["blocked"] == [], result
        assert RAW in remote.sources["source-tracked"]["text"]

async def test_current_legacy_source_does_not_resync_on_policy_change(tmp_path):
    with Store(tmp_path / "archive.db") as store:
        add(store)
        builder=SegmentBuilder(store)
        builder.build()
        seg, rev=store.connection.execute("SELECT id,revision FROM segments").fetchone()
        store.set_setting("tui_auto_sync", True)
        store.set_setting("notebook_id", "synthetic-only")
        raw=b"old immutable body"
        sha=snapshot_sha256(raw)
        with store.connection as db:
            db.execute("INSERT INTO outbound_revisions VALUES(?,?,?,?,?)", (seg,rev,MASKING_POLICY,sha,raw))
            db.execute("INSERT INTO source_map (segment_id,source_id,revision) VALUES(?,?,?)", (seg,"old-source",rev))
            store.attest_source("old-source",seg,rev)
        assert store._auto_sync_due_python() is None
        remote=Remote()
        remote.sources["old-source"]={"ready":True,"title":"old source","text":raw.decode()}
        result=await SyncEngine(store,builder,remote,tmp_path/"sync").run_once()
        assert result["completed"]==0
        assert not remote.operations
        assert store.connection.execute("SELECT revision FROM segments").fetchone()[0]==rev
