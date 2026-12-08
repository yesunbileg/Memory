import asyncio
import json
import os
import shutil
from pathlib import Path
from types import SimpleNamespace

import pytest

from ai_memory import web_docs_background as background
from ai_memory.notebook import _inventory_binary
from ai_memory.web_docs_transport import DocsWebError


@pytest.fixture
def channel(tmp_path, monkeypatch):
    native = _inventory_binary()
    if native is None:
        pytest.skip("requires the installed provider adapter")
    node = shutil.which("node")
    if node is None:
        pytest.skip("requires Node for the synthetic browser adapter")
    driver = tmp_path / "playwright" / "driver"
    package = driver / "package"
    package.mkdir(parents=True)
    (driver / "node").symlink_to(node)
    (package / "index.js").write_text(
        """
exports.chromium = { launch: async ({headless}) => {
  if (!headless) throw Error("expected headless");
  return {
    newContext: async ({storageState}) => {
      if (storageState.cookies[0].sameSite !== "Lax" || storageState.origins.length) throw Error();
      return { newPage: async () => {
        let current;
        return {
          goto: async url => { current = url; return {status: () => 200}; },
          url: () => current,
          isClosed: () => false,
          close: async () => {},
        };
      }};
    },
    close: async () => {},
  };
}};
"""
    )
    monkeypatch.setattr(
        background, "find_spec", lambda name: SimpleNamespace(origin=driver.parent / "__init__.py")
    )
    monkeypatch.setattr(
        background, "shutil", SimpleNamespace(which=lambda name: "/synthetic/brave")
    )
    storage = tmp_path / "auth.json"
    storage.write_text(
        json.dumps(
            {
                "notebooklm": {"account": {"authuser": 2}},
                "cookies": [
                    {"name": "fixture", "value": "secret-stub", "secure": False, "sameSite": "None"}
                ],
            }
        )
    )
    return background.BackgroundDocsTransport(storage), driver


def fixture_output(result):
    return json.loads(result[0].split("=", 1)[1])


async def test_installed_real_channel_reuses_worker_and_browser_slot(tmp_path, channel):
    client, _ = channel
    fixture = tmp_path / "operation.js"
    fixture.write_text(
        """
state.count = (state.count || 0) + 1;
console.log("AI_MEMORY_DOCS_RESULT=" + JSON.stringify({
  count: state.count, accountSlot: state.memoryGoogleAuthuser,
}));
"""
    )
    try:
        assert await client.call("ping") == {"status": "ready"}
        assert client._native_channel is True
        owner = client._process
        proc_link = f"/proc/{owner.pid}/exe"
        assert os.readlink(proc_link) == str(_inventory_binary())
        assert fixture_output(await client._run_script(fixture)) == {"count": 1, "accountSlot": 2}
        assert fixture_output(await client._run_script(fixture)) == {"count": 2, "accountSlot": 2}
        assert client._process is owner
    finally:
        await client.release()
    assert client._process is None
    assert owner.returncode == 0


async def test_installed_docs_worker_preserves_no_send_at_failed_auth(channel):
    client, _ = channel
    client.storage.write_text("{}")
    with pytest.raises(DocsWebError) as refused:
        await client.call("ping")
    assert refused.value.code == "docs_web_auth_required"
    assert refused.value.definitely_not_sent
    assert client._process is None


async def test_installed_docs_worker_lost_child_is_uncertain_even_on_write(tmp_path, channel):
    client, driver = channel
    worker = driver / "node"
    worker.unlink()
    marker = tmp_path / "accepted"
    worker.write_text(
        f"#!/bin/sh\nprintf 'ready-correlated-v1\\n'\nread -r line\nprintf hit >> '{marker}'\nexit 1\n"
    )
    worker.chmod(0o700)
    with pytest.raises(DocsWebError) as failure:
        await client.write("fixture", "txn", "before", "after", [], recovering=False)
    assert failure.value.code == "docs_web_uncertain"
    assert failure.value.diagnostic == "save_bridge_failed"
    assert not failure.value.definitely_not_sent
    assert client._process is None
    assert marker.read_text() == "hit"


async def test_installed_docs_worker_cancel_closes_before_new_read(tmp_path, channel):
    client, driver = channel
    worker = driver / "node"
    worker.unlink()
    started = tmp_path / "started"
    worker.write_text(
        f"""#!/bin/sh
printf 'ready-correlated-v1\n'
read -r line
echo "$$" >> '{started}'
if [ "$(wc -l < '{started}')" -eq 1 ]; then
    # The in-flight request will not reply, but EOF cancels it.
    read -r line
else
    id=$(printf '%s' "$line" | cut -d '"' -f 4)
    printf '{{"id":"%s","result":{{"status":"ready"}}}}\n' "$id"
    read -r line
fi
"""
    )
    worker.chmod(0o700)
    call = asyncio.create_task(client.call("ping"))
    async with asyncio.timeout(2):
        while not started.exists() or not started.read_text().strip():
            await asyncio.sleep(0.005)
    first_pid = int(started.read_text().strip())
    call.cancel()
    with pytest.raises(asyncio.CancelledError):
        await asyncio.wait_for(call, 3)
    assert client._process is None
    assert not os.path.exists(f"/proc/{first_pid}")
    try:
        assert await client.call("ping") == {"status": "ready"}
        assert len(started.read_text().splitlines()) == 2
    finally:
        await client.release()


def replace_node(driver, script):
    worker = driver / "node"
    executable = worker.resolve()
    worker.unlink()
    worker.write_text(f"#!{executable}" + chr(10) + script)
    worker.chmod(0o700)


async def test_installed_docs_worker_refuses_delayed_duplicate_on_next_write(tmp_path, channel):
    client, driver = channel
    marker = tmp_path / "messages"
    replace_node(
        driver,
        rf"""
const fs = require("node:fs");
const readline = require("node:readline");
let first;
process.stdout.write("ready-correlated-v1\n");
const lines = readline.createInterface({{input: process.stdin, terminal: false}});
lines.on("line", line => {{
  const {{id}} = JSON.parse(line);
  fs.appendFileSync({json.dumps(str(marker))}, id + "\n");
  if (first === undefined) {{
    first = JSON.stringify({{id, result: {{
      status: "submitted", previous: 4, bytes: 42,
      ack: {{http: 200, metadata: {{needsTransformOnClient: false, serverRevision: 4}},
             revisionRanges: [[5, 5]]}},
    }}}}) + "\n";
    process.stdout.write(first);
  }} else {{
    // The stale result arrives only after the second operation is accepted.
    process.stdout.write(first);
  }}
}});
""",
    )
    try:
        assert await client.write("fixture", "first", "zero", "before", [], recovering=False) == 42
        with pytest.raises(DocsWebError) as failure:
            await client.write("fixture", "second", "before", "after", [], recovering=False)
        assert failure.value.code == "docs_web_uncertain"
        assert failure.value.diagnostic == "save_bridge_failed"
        assert not failure.value.definitely_not_sent
        ids = marker.read_text().splitlines()
        assert len(ids) == len(set(ids)) == 2
        assert client._process is None
    finally:
        await client.release()


async def test_installed_docs_worker_reaps_owned_group_when_leader_dies(tmp_path, channel):
    client, driver = channel
    marker = tmp_path / "descendant"
    replace_node(
        driver,
        rf"""
const fs = require("node:fs");
const readline = require("node:readline");
const {{spawn}} = require("node:child_process");
process.stdout.write("ready-correlated-v1\n");
const lines = readline.createInterface({{input: process.stdin, terminal: false}});
lines.once("line", () => {{
  // The descendant inherits both the worker's process group and stdout.
  const child = spawn(process.execPath, ["-e", "setInterval(() => {{}}, 1000)"],
    {{stdio: ["ignore", "inherit", "ignore"]}});
  child.once("spawn", () => {{
    fs.writeFileSync({json.dumps(str(marker))}, String(child.pid));
    process.exit(1);
  }});
}});
""",
    )
    async with asyncio.timeout(3):
        with pytest.raises(DocsWebError) as failure:
            await client.write("fixture", "txn", "before", "after", [], recovering=False)
        assert failure.value.code == "docs_web_uncertain"
        assert not failure.value.definitely_not_sent
        pid = int(marker.read_text())
        stat = Path(f"/proc/{pid}/stat")
        while True:
            try:
                # An orphaned zombie is already dead; its reaper is the OS.
                if stat.read_text().rsplit(")", 1)[1].strip().startswith("Z "):
                    break
            except FileNotFoundError:
                break
            await asyncio.sleep(0.01)
    assert client._process is None
