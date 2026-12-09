#![cfg(target_os = "linux")]

use std::{path::Path, process::Command};

#[test]
fn bound_native_stdio_matches_python_with_fake_provider_transport() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("checkout");
    let output = Command::new(root.join(".venv/bin/python"))
        .current_dir(root)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("PYTHONPATH", root.join("src"))
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env("MEMORY_TEST_MCP", env!("CARGO_BIN_EXE_memory-rust-mcp"))
        .args(["-c", r####"
import asyncio, hashlib, json, os, pathlib, select, subprocess, tempfile, time
with tempfile.TemporaryDirectory(prefix="mcp-bound-lane08-", dir="/tmp") as tmp:
    os.environ.update(HOME=tmp, XDG_CONFIG_HOME=tmp, XDG_DATA_HOME=tmp,
                      XDG_CACHE_HOME=tmp, NOTEBOOKLM_HOME=tmp)
    from ai_memory.gateway import MemoryApplication, create_server, _tools, GOALS_QUESTION
    from ai_memory.store import Store
    from mcp.types import InitializeResult, LATEST_PROTOCOL_VERSION
    home = pathlib.Path(tmp)
    archive, storage, worker = home/"archive.sqlite", home/"fake-storage", home/"fake-python"
    storage.write_text("{}")
    storage.chmod(0o600)
    cid, mid, seg, sid = "CX-0123456789ABCDEF", "c"*64, "SEG-001", "synthetic-source"
    heading = f"### {cid} · 0001 · User · Unknown"
    body = "synthetic password = fixture-only 🧪é́\r\nEND ж"
    snapshot = f"{heading}\n\n{body}\n\n---\n".encode()
    digest = hashlib.sha256(snapshot).hexdigest()
    question = "  password = synthetic-value 🧪\r\nEND  "
    topic = "synthetic topic"
    goals = GOALS_QUESTION.format(topic=topic)
    answer = {"answer":"synthetic response","references":[{"source_id":sid,"citation_number":1,"cited_text":heading}]}
    inventory = [{"id":sid,"ready":True}]
    (home/"fake-packets.json").write_text(json.dumps({"inventory":inventory,"answer":answer,"question":question,"goals":goals,"notebook":"synthetic-e02","storage":str(storage)}))
    worker.write_text("""#!/usr/bin/python3
import json, pathlib, sys, time
assert sys.argv[1:] == ["-I","-m","ai_memory.rust_mcp_provider_worker"]
home = pathlib.Path(__file__).parent
cfg = json.loads((home/"fake-packets.json").read_text())
for line in sys.stdin:
    frame = json.loads(line)
    op = frame["op"]
    with (home/"operations.jsonl").open("a") as log:
        log.write(json.dumps(frame)+"\\n")
    if op == "open":
        assert frame["notebook_id"] == cfg["notebook"] and frame["storage_path"] == cfg["storage"]
        result = True
    elif op == "inventory":
        result = cfg["inventory"]
    elif op == "close":
        result = True
    elif op == "ask":
        assert frame["source_ids"] == ["synthetic-source"]
        if frame["question"] == "cancel fixture":
            (home/"entered").write_text("entered")
            time.sleep(30)
        else:
            assert frame["question"] in [cfg["question"], cfg["goals"]]
        result = cfg["answer"]
    else:
        raise AssertionError(op)
    print(json.dumps({"version":1,"sequence":frame["sequence"],"op":op,"payload":result,"error":None}), flush=True)
    if op in ["close","ask"]:
        break
""")
    worker.chmod(0o700)
    with Store(archive) as owner:
        owner.archive_instance_id()
        owner.set_setting("notebook_id","synthetic-e02")
        owner.set_setting("storage_path",str(storage))
        db = owner.connection
        db.execute("INSERT INTO conversations(id,external_id,platform,account,models) VALUES(?,?,?,?,?)",(cid,"synthetic","chatgpt","synthetic","[]"))
        db.execute("INSERT INTO messages(id,conversation_id,native_id,sequence,role,kind,text,content_hash) VALUES(?,?,?,?,?,?,?,?)",(mid,cid,"native",1,"user","text",body,"synthetic-hash"))
        db.execute("INSERT INTO segments(id,state,revision,created_at,content_hash,word_count) VALUES(?,?,?,?,?,?)",(seg,"sealed",1,"2026-01-01","synthetic-hash",3))
        db.execute("INSERT INTO segment_messages VALUES(?,?,?)",(seg,mid,0))
        db.execute("INSERT INTO source_map VALUES(?,?,?)",(seg,sid,1))
        db.execute("INSERT INTO outbound_revisions VALUES(?,?,?,?,?)",(seg,1,4,digest,snapshot))
        db.execute("INSERT INTO source_receipts VALUES(?,?,?,?,?,?,?)",(sid,seg,1,4,digest,1.0,"ready"))
        db.execute("INSERT INTO registered_sources VALUES(?)",(sid,))
        db.commit()
        class Fake:
            async def list_sources(self): return inventory
            async def ask(self, q, source_ids=None):
                assert q in [question, goals] and source_ids == [sid], (q, source_ids)
                return answer
            async def close(self): pass
        async def oracle():
            app=MemoryApplication(archive,Fake())
            try:
                return [await app.call("memory_status",{}),
                        await app.call("memory_ask",{"question":question}),
                        await app.call("memory_ask_all_goals_requirements",{"topic":topic})]
            finally:
                await app.close()
        expected = asyncio.run(oracle())
        options = create_server(archive,Fake()).create_initialization_options()
        expected_init = InitializeResult(protocolVersion=LATEST_PROTOCOL_VERSION,
            capabilities=options.capabilities, serverInfo={"name":options.server_name,"version":options.server_version},
            instructions=options.instructions).model_dump(by_alias=True,exclude_none=True)
        expected_tools = {"tools":[t.model_dump(by_alias=True,exclude_none=True) for t in _tools()]}
        assert expected[1]["sources"][0]["message_ids"] == [mid], expected[1]
        binary = os.environ["MEMORY_TEST_MCP"]
        args = [str(archive),str(storage),str(worker)]
        probe = subprocess.run([binary,"--stdio-configured-native-probe-v1",*args],capture_output=True,timeout=10)
        assert probe.returncode == 0, (probe.returncode,probe.stderr)
        assert not (home/"operations.jsonl").exists(), "probe started provider"
        with subprocess.Popen([binary,"--stdio-configured-native-v1",*args],stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=subprocess.PIPE) as proc:
            def send(packet):
                proc.stdin.write(json.dumps(packet).encode()+b"\n")
                proc.stdin.flush()
            def receive(i):
                assert select.select([proc.stdout],[],[],8)[0], "response timeout"
                raw = proc.stdout.readline()
                assert raw, "native session closed"
                result = json.loads(raw)
                assert result["id"] == i, result
                return result
            def exchange(i,method,params=None):
                packet = {"jsonrpc":"2.0","id":i,"method":method}
                if params is not None: packet["params"]=params
                send(packet)
                reply = receive(i)
                assert "result" in reply, reply
                return reply["result"]
            def call(i,name,args):
                result=exchange(i,"tools/call",{"name":name,"arguments":args})
                assert json.loads(result["content"][0]["text"]) == result["structuredContent"]
                assert not result["isError"], result
                return result["structuredContent"]
            def normalize(value):
                for row in value["last_verified_remote"]["managed_sources"]:
                    assert row["verified_at"] > 1
                    row["verified_at"] = 0
                return value
            try:
                assert exchange(1,"initialize",{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"fixture","version":"1"}}) == expected_init
                send({"jsonrpc":"2.0","method":"notifications/initialized"})
                assert exchange(2,"tools/list") == expected_tools
                assert normalize(call(3,"memory_status",{})) == normalize(expected[0])
                assert call(4,"memory_ask",{"question":question}) == expected[1]
                assert call(5,"memory_ask_all_goals_requirements",{"topic":topic}) == expected[2]
                send({"jsonrpc":"2.0","id":"cancel-id","method":"tools/call","params":{"name":"memory_ask","arguments":{"question":"cancel fixture"}}})
                deadline=time.monotonic()+5
                while not (home/"entered").exists():
                    assert time.monotonic()<deadline, "fake transport never entered"
                    time.sleep(.01)
                send({"jsonrpc":"2.0","id":"cancel-id","method":"ping"})
                assert receive("cancel-id")["error"]["code"] == -32602
                send({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":"cancel-id"}})
                assert receive("cancel-id")["error"]["message"] == "Request cancelled"
                assert exchange("cancel-id","ping") == {}
                proc.stdin.close()
                assert proc.wait(timeout=10) == 0
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait()
        operations = [json.loads(line) for line in (home/"operations.jsonl").read_text().splitlines()]
        assert [op["question"] for op in operations if op["op"]=="ask"] == [question,goals,"cancel fixture"]
        assert len([op for op in operations if op["op"]=="open"]) == 4
"####])
        .output()
        .expect("synthetic Python oracle and fake provider transport");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
