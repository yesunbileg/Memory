import json
import sys
from types import SimpleNamespace

import pytest
from test_store import conversation
from test_sync import Remote, make_retries_due

from ai_memory import rust_sync_cleanup
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine


@pytest.mark.parametrize("result", ["valid", "malformed"])
async def test_normal_sync_uses_bundled_rust_cleanup_and_refuses_bad_receipt(
    tmp_path, monkeypatch, result
):
    old = conversation()
    with Store(tmp_path / "archive.sqlite") as store:
        store.ingest(old)
        remote = Remote()
        engine = SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "md")
        assert (await engine.run_once())["completed"] == 1
        predecessor = next(iter(remote.sources))
        old["messages"][0]["text"] = "new revision"
        store.ingest(old)
        remote.fail_delete = True
        await engine.run_once()
        assert predecessor in remote.sources
        assert (
            store.connection.execute("SELECT stage FROM sync_jobs ORDER BY id DESC").fetchone()[0]
            == "cleanup"
        )
        remote.fail_delete = False
        make_retries_due(store)

        proof = tmp_path / "request.json"
        binary = tmp_path / "memory-rust-sync-clock"
        binary.write_text(
            f"#!{sys.executable}\n"
            "import json, pathlib, sys\n"
            "if sys.argv[1:] != ['--plan-cleanup']:\n"
            "    sys.exit(64)\n"
            "packet = json.load(sys.stdin)\n"
            f"pathlib.Path({str(proof)!r}).write_text(json.dumps(packet))\n"
            f"print(json.dumps({{'status': 'ok', 'steps': "
            f"[{{'kind': 'verify_delete_then_detach', 'id': {predecessor!r}}}]"
            f" if {result!r} == 'valid' else [{{'kind': 'verify_delete_then_detach', 'id': 'unknown'}}]}}))\n",
            encoding="utf-8",
        )
        binary.chmod(0o700)
        monkeypatch.setattr(
            rust_sync_cleanup, "rust_live_sync_clock", SimpleNamespace(_binary=lambda: binary)
        )
        before = len(remote.operations)
        completed = await engine.run_once()
        assert json.loads(proof.read_text()) == {
            "predecessors": [
                {"id": predecessor, "owned": True, "present": True, "replacement": False}
            ],
            "drive_links": [],
        }
        if result == "valid":
            assert completed["completed"] == 1
            assert remote.operations[before:] == [("delete", predecessor)]
            assert predecessor not in remote.sources
        else:
            assert completed["completed"] == 0
            assert remote.operations[before:] == []
            assert predecessor in remote.sources
            assert (
                store.connection.execute("SELECT stage FROM sync_jobs ORDER BY id DESC").fetchone()[
                    0
                ]
                == "cleanup"
            )
