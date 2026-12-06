"""Drive real JS history projection through the actual Python native frame parser."""

import hashlib
import io
import json
import shutil
import struct
import subprocess
from pathlib import Path
from types import SimpleNamespace

import pytest

from ai_memory.native import _handle
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store, digest

NODE = r"""
import { fetchDotConversation } from './vendor/hstry/extension/providers/dot.js';
import { requestGroups } from './vendor/hstry/extension/transport.js';

const archive = process.argv[1];
const id = 'a'.repeat(64) + '~' + 'b'.repeat(32);
const userId = 'user-native-fixture';
const accountId = 'native-fixture-account';
const roomId = 'a'.repeat(32);
const assistantId = 'assistant-native-fixture';
const room = '/backend-api/messaging/rooms/' + roomId;
const first = '2026-12-05T05:00:01Z';
const second = '2026-12-05T05:00:02Z';
const edit = '2026-12-05T05:00:03Z';
const userMessageId = 'Sentinel_' + '1'.repeat(32);
const assistantMessageId = 'Sentinel_' + '2'.repeat(32);
const bodies = [];

for (const mode of ['create', 'edit', 'foreign-dot', 'foreign-visible-sender', 'replay']) {
  const changed = mode !== 'create';
  const invalid = ['foreign-dot', 'foreign-visible-sender'].includes(mode);
  const read = async (path) => {
    if (path === '/backend-api/tbo/' + id)
      return { id, messaging_room_id: roomId, created_at: first, updated_at: changed ? edit : second };
    if (path === room)
      return { id: roomId, members: [
        { account_user_id: 'room-human-native-fixture' },
        { account_user_id: assistantId, aeon_id: mode === 'foreign-dot' ? 'ForeignDot~fixture' : id },
      ] };
    if (path === room + '/messages?limit=32')
      return { items: [
        { id: userMessageId, role: 'user', account_user_id: 'room-human-native-fixture', created_at: first,
          updated_at: changed ? edit : first,
          content: { text: changed ? '  Зассан 😀\r\n' : '  Эхний 🐾\r\n' } },
        { id: assistantMessageId, role: 'user', created_at: second,
          account_user_id: mode === 'foreign-visible-sender' ? 'unknown-member' : assistantId,
          content: { text: '  Дотын хариу 🦀  ' } },
      ] };
    if (path === room + '/messages?limit=32&before=' + userMessageId)
      return { items: [] };
    throw Error('Unexpected synthetic path');
  };
  let projection;
  try {
    projection = await fetchDotConversation({ id, userId, accountId, read });
  } catch (error) {
    if (invalid && /Dot room/.test(error.message)) {
      bodies.push(null);
      continue;
    }
    throw error;
  }
  if (invalid) throw Error('Unverified Dot identity produced a replacement');
  const { conversation, omitted } = projection;
  if (omitted !== 0 || !conversation) throw Error('Synthetic text was not projected');
  const groups = requestGroups('dot-web', 'dot-web', 'browser-local', [conversation], archive);
  if (groups.length !== 1 || groups[0].bodies.length !== 1) throw Error('Unexpected packet split');
  bodies.push(groups[0].bodies[0]);
}
console.log(JSON.stringify(bodies));
"""


def test_real_dot_projection_creates_updates_and_replays_in_native_archive(tmp_path, monkeypatch):
    node = shutil.which("node")
    if node is None:
        pytest.skip("The combined browser-to-native test requires Node 24")
    path = tmp_path / "browser-archive.sqlite"
    origin = "chrome-extension://" + "a" * 32 + "/"
    calls = []
    monkeypatch.setattr("ai_memory.auto_publish.kick_sync", lambda store: calls.append(store.path))
    with Store(path) as store:
        archive = store.archive_instance_id()
        store.set_setting("notebook_id", "synthetic-not-publishable")
        store.set_setting("tui_auto_sync", True)

    run = subprocess.run(
        [node, "--input-type=module", "-e", NODE, archive],
        cwd=Path(__file__).resolve().parents[1],
        capture_output=True,
        text=True,
        timeout=15,
    )
    assert (run.returncode, run.stderr) == (0, "")
    create, edit, rejected_roster, rejected_sender, replay = json.loads(run.stdout)
    assert rejected_roster is rejected_sender is None
    assert replay == edit and edit != create
    args = SimpleNamespace(
        origin=origin, allowed_origin=origin, discover=False, archive_id=archive, db=path
    )

    def send(body):
        encoded = body.encode("utf-8")
        return _handle(args, io.BytesIO(struct.pack("=I", len(encoded)) + encoded))

    account = (
        "browser-principal-v1:"
        + hashlib.sha256(b'["user-native-fixture","native-fixture-account"]').hexdigest()
    )
    room = "a" * 64 + "~" + "b" * 32
    cid = "CG-" + digest(["chatgpt", account, "dot:" + room])[:16].upper()
    native_ids = ["Sentinel_" + "1" * 32, "Sentinel_" + "2" * 32]

    assert send(create) == {"conversations": 1, "created": 1, "updated": 0, "unchanged": 0}
    with Store(path, existing=True) as store:
        created = store.get_conversation(cid)
        assert created["account"] == account
        assert created["source_url"] == "https://chatgpt.com/dots/" + room
        assert [(msg["native_id"], msg["role"], msg["text"]) for msg in created["messages"]] == [
            (native_ids[0], "user", "  Эхний 🐾\r\n"),
            (native_ids[1], "assistant", "  Дотын хариу 🦀  "),
        ]

    assert send(edit) == {"conversations": 1, "created": 0, "updated": 1, "unchanged": 0}
    assert send(replay) == {"conversations": 1, "created": 0, "updated": 0, "unchanged": 1}
    with Store(path, existing=True) as store:
        updated = store.get_conversation(cid)
        assert updated["revision"] == created["revision"] + 1
        assert [msg["id"] for msg in updated["messages"]] == [
            msg["id"] for msg in created["messages"]
        ]
        assert [msg["text"] for msg in updated["messages"]] == [
            "  Зассан 😀\r\n",
            "  Дотын хариу 🦀  ",
        ]
        assert (store.status()["conversations"], store.status()["messages"]) == (1, 2)
        assert store.auto_sync_due() is None and SegmentBuilder(store).build() == []
    assert calls == []
