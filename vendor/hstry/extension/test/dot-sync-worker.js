import assert from 'node:assert/strict';
import { beforeEach, test } from 'node:test';
import { popup, runtimeId } from './fixtures/worker-popup.js';

const archiveId = 'a'.repeat(32);
const otherArchive = 'b'.repeat(32);
const dotId = 'c'.repeat(64) + '~' + 'd'.repeat(32);
const roomId = 'e'.repeat(32);
const host = 'org.ai_memory.archive_' + archiveId;
const userId = 'user-test-owner';
const dotMemberId = 'member-synthetic-dot';
const accountId = 'test-workspace';
const token = 'SYNTHETIC_SESSION_ONLY';
const url = 'https://chatgpt.com/dots/' + dotId;
const roomPath = '/backend-api/messaging/rooms/' + roomId;
const tbo = '/backend-api/tbo/' + dotId;
const id = (n) => 'Sentinel_' + n.toString(16).padStart(32, '0');
const time = (n) => '2026-12-05T05:00:' + String(n).padStart(2, '0') + 'Z';
const rows = [
  {
    id: id(1),
    role: 'user',
    created_at: time(1),
    account_user_id: userId,
    content: { text: 'Монгол 😀\r\nfirst' },
  },
  { id: id(2), role: 'user', created_at: time(2), account_user_id: userId, content: { text: '' } },
  {
    id: id(3),
    role: 'user',
    created_at: time(3),
    account_user_id: dotMemberId,
    content: { text: 'last' },
  },
];

let memory;
let activeTab;
let nativeCalls;
let reads;
let readsSession;
let receipts;
let listeners;
let fetchFailure;
let wrongRoomMember;
let foreignDot;
let unknownVisibleSender;
let emptyMembers;
let replaceAtEnd;
let principalAtEnd;
let accountAtEnd;
let activeAccount;
let badArchive;
let replaceArchiveAtEnd;
let repeatPage;
let listener;

const event = { addListener() {} };
const initial = {
  archiveId,
  nativeHost: host,
  account: 'browser-local',
  providers: { chatgpt: true },
};
const state = (key) => ({ [key]: structuredClone(memory[key]) });
const session = () => {
  readsSession++;
  return {
    user: {
      id:
        principalAtEnd && reads.some((u) => u.searchParams.get('before') === id(1))
          ? 'user-switched'
          : userId,
    },
    account: {
      id:
        accountAtEnd && reads.some((u) => u.searchParams.get('before') === id(1))
          ? 'workspace-switched'
          : activeAccount,
    },
    accessToken: token,
  };
};

function response(input) {
  const target = new URL(input);
  assert.equal(target.origin, 'https://chatgpt.com');
  if (target.pathname === '/api/auth/session') return Response.json(session());
  reads.push(target);
  if (target.pathname === tbo)
    return Response.json({
      id: dotId,
      messaging_room_id: roomId,
      created_at: time(1),
      updated_at: time(3),
    });
  if (target.pathname === roomPath)
    return Response.json({
      id: roomId,
      members: emptyMembers
        ? []
        : wrongRoomMember
          ? [{ account_user_id: 'user-other' }]
          : [
              { account_user_id: userId },
              { account_user_id: dotMemberId, aeon_id: foreignDot ? 'ForeignDot~fixture' : dotId },
            ],
    });
  assert.equal(target.pathname, roomPath + '/messages');
  assert.equal(target.searchParams.get('limit'), '32');
  const cursor = target.searchParams.get('before');
  if (!cursor) return Response.json({ items: rows.slice(1) });
  if (cursor === id(2)) {
    if (fetchFailure) return new Response('SYNTHETIC_PRIVATE_UPSTREAM_FAILURE', { status: 404 });
    return Response.json({
      items: repeatPage
        ? rows.slice(1)
        : unknownVisibleSender
          ? [{ ...rows[0], account_user_id: 'unverified-sender' }]
          : rows.slice(0, 1),
    });
  }
  assert.equal(cursor, id(1));
  if (replaceAtEnd)
    activeTab = {
      ...activeTab,
      url: 'https://chatgpt.com/dots/' + 'f'.repeat(64) + '~' + 'd'.repeat(32),
    };
  if (replaceArchiveAtEnd)
    memory.settings = {
      ...initial,
      archiveId: otherArchive,
      nativeHost: 'org.ai_memory.archive_' + otherArchive,
    };
  return Response.json({ items: [] });
}

globalThis.fetch = async (input, init) => {
  const target = new URL(input);
  if (target.pathname !== '/api/auth/session') {
    const headers = new Headers(init?.headers);
    assert.equal(headers.get('authorization'), 'Bearer ' + token);
    assert.equal(headers.get('x-authorization'), 'Bearer ' + token);
    assert.equal(headers.get('chatgpt-account-id'), activeAccount);
    assert.equal(init.credentials, 'omit');
    assert.equal(init.redirect, 'error');
  }
  return response(input);
};

globalThis.chrome = {
  runtime: {
    id: runtimeId,
    getURL: (file) => 'chrome-extension://' + runtimeId + '/' + file,
    onInstalled: event,
    onStartup: event,
    onMessage: { addListener: (fn) => (listener = fn) },
    sendNativeMessage: async (selectedHost, packet) => {
      nativeCalls.push({ selectedHost, packet: structuredClone(packet) });
      assert.equal(selectedHost, host);
      assert.equal(packet.archive_instance_id, archiveId);
      if (packet.op === 'check')
        return {
          status: 'ok',
          service: 'ai-memory',
          schema: 2,
          archive_instance_id: badArchive ? otherArchive : archiveId,
        };
      const conversation = packet.conversations[0];
      const captureKey = JSON.stringify([
        conversation.metadata.capturePrincipal,
        conversation.externalId,
      ]);
      const already = receipts.has(captureKey);
      receipts.add(captureKey);
      return { conversations: 1, created: already ? 0 : 1, updated: 0, unchanged: already ? 1 : 0 };
    },
  },
  storage: {
    local: {
      get: async (key) => state(key),
      set: async (changes) => Object.assign(memory, structuredClone(changes)),
      remove: async (key) => {
        delete memory[key];
      },
    },
    session: { get: async () => ({}), set: async () => {} },
  },
  tabs: {
    get: async (tabId) => {
      assert.equal(tabId, 17);
      return activeTab;
    },
    query: async (query) => {
      assert.deepEqual(query, { active: true, currentWindow: true });
      return activeTab.active ? [activeTab] : [];
    },
    sendMessage: async (tabId, message) => {
      assert.equal(tabId, 17);
      if (message.type === 'GET_CHATGPT_TAB_SESSION') return session();
      assert.equal(message.type, 'FETCH_PROVIDER_TAB');
      const result = response(message.url);
      return { status: result.status, url: message.url, body: await result.text() };
    },
  },
  alarms: {
    onAlarm: { addListener: (fn) => (listeners.alarm = fn) },
    get: async () => null,
    create: async () => {},
    clear: async () => {},
  },
  action: { setBadgeText: async () => {}, setBadgeBackgroundColor: async () => {} },
};

beforeEach(() => {
  memory = { settings: structuredClone(initial) };
  activeTab = { id: 17, active: true, url };
  nativeCalls = [];
  reads = [];
  readsSession = 0;
  receipts = new Set();
  activeAccount = accountId;
  fetchFailure =
    wrongRoomMember =
    foreignDot =
    unknownVisibleSender =
    emptyMembers =
    replaceAtEnd =
    principalAtEnd =
    accountAtEnd =
    badArchive =
    repeatPage =
    replaceArchiveAtEnd =
      false;
});
listeners = {};
memory = {};
await import('../background.js?dot-sync-worker');
const send = (fields = {}, sender = popup) =>
  new Promise((resolve) => {
    const accepted = listener({ type: 'syncDotRoom', ...fields }, sender, resolve);
    if (!accepted) resolve({ ok: false, code: 'no_response' });
  });
const writes = () => nativeCalls.filter(({ packet }) => packet.op !== 'check');
const messages = () => reads.filter((item) => item.pathname === roomPath + '/messages');
const receipt = (result) => result.receipt ?? result;

test('popup-only: content page and non-popup extension document cannot start a Dot capture', async () => {
  for (const sender of [
    { id: runtimeId, tab: { id: 17, url }, url, frameId: 0 },
    { id: runtimeId, url: 'chrome-extension://' + runtimeId + '/settings.html' },
    { id: 'b'.repeat(32), url: popup.url },
  ])
    assert.equal((await send({}, sender)).code, 'untrusted_sender');
  assert.equal(nativeCalls.length, 0);
  assert.equal(reads.length, 0);
  assert.equal(readsSession, 0);
});

test('non-Dot, non-ChatGPT, and inactive tab URLs cannot choose an arbitrary room', async () => {
  for (const badTab of [
    { id: 17, active: true, url: 'https://chatgpt.com.example.invalid/dots/' + dotId },
    { id: 17, active: true, url: 'https://chatgpt.com/c/' + roomId },
    { id: 17, active: false, url },
  ]) {
    activeTab = badTab;
    const result = await send({ tabId: 17, url, dotId, roomId });
    assert.equal(result.ok, false);
    assert.notEqual(result.code, 'no_response');
  }
  assert.equal(readsSession, 0);
  assert.equal(reads.length, 0);
  assert.equal(writes().length, 0);
});

test('selected active room paginates to empty in chronology, uses stable IDs and shows native replay receipt', async () => {
  const first = await send();
  assert.equal(first.ok, true, JSON.stringify(first));
  assert.deepEqual(
    messages().map((item) => item.searchParams.get('before')),
    [null, id(2), id(1)],
  );
  assert.equal(writes().length, 1);
  const packet = writes()[0].packet;
  assert.equal(packet.adapter, 'dot-web');
  assert.equal(packet.source, 'dot-web');
  assert.equal(packet.account, initial.account);
  assert.equal(packet.conversations.length, 1);
  assert.equal(packet.conversations[0].externalId, 'dot:' + dotId);
  assert.equal(packet.conversations[0].metadata.url, url);
  assert.equal(packet.conversations[0].metadata.accountId, accountId);
  assert.deepEqual(packet.conversations[0].metadata.capturePrincipal, [userId, accountId]);
  assert.deepEqual(
    packet.conversations[0].messages.map((message) => [
      message.metadata.id,
      message.role,
      message.content,
    ]),
    [
      [id(1), 'user', rows[0].content.text],
      [id(3), 'assistant', rows[2].content.text],
    ],
  );
  assert.equal(receipt(first).created, 1);
  assert.equal(receipt(first).updated, 0);
  assert.equal(receipt(first).unchanged, 0);
  assert.equal(receipt(first).omitted, 1);
  const replay = await send();
  assert.equal(replay.ok, true, JSON.stringify(replay));
  assert.equal(receipt(replay).created, 0);
  assert.equal(receipt(replay).unchanged, 1);
  assert.equal(writes().length, 2);
  assert.deepEqual(
    writes()[1].packet.conversations[0].messages.map((message) => message.metadata.id),
    [id(1), id(3)],
  );
  assert.doesNotMatch(JSON.stringify({ first, replay, packet, memory }), /SYNTHETIC_SESSION_ONLY/);
});

test('partial provider failure, repeated cursor and missing membership never write', async () => {
  for (const mode of ['fetchFailure', 'repeatPage', 'wrongRoomMember', 'emptyMembers']) {
    reads.length = 0;
    fetchFailure = mode === 'fetchFailure';
    repeatPage = mode === 'repeatPage';
    wrongRoomMember = mode === 'wrongRoomMember';
    emptyMembers = mode === 'emptyMembers';
    const result = await send();
    assert.equal(result.ok, false);
    assert.notEqual(result.code, 'no_response');
    assert.ok(
      reads.some((item) => item.pathname === roomPath),
      mode,
    );
    if (!emptyMembers && !wrongRoomMember) assert.ok(messages().length > 1, mode);
    else assert.equal(messages().length, 0);
    assert.equal(writes().length, 0, mode);
    assert.doesNotMatch(JSON.stringify(result), /SYNTHETIC/);
  }
});

test('foreign Dot and partially matched visible history never send a replacement packet', async () => {
  assert.equal((await send()).ok, true);
  assert.equal(writes().length, 1);

  foreignDot = true;
  reads.length = 0;
  assert.equal((await send()).ok, false);
  assert.equal(messages().length, 0);
  assert.equal(writes().length, 1);

  foreignDot = false;
  unknownVisibleSender = true;
  reads.length = 0;
  assert.equal((await send()).ok, false);
  assert.ok(messages().some((item) => item.searchParams.get('before') === id(2)));
  assert.equal(writes().length, 1);

  unknownVisibleSender = false;
  const replay = await send();
  assert.equal(replay.ok, true, JSON.stringify(replay));
  assert.equal(receipt(replay).unchanged, 1);
  assert.deepEqual(writes()[1].packet, writes()[0].packet);
});

test('archive mismatch, navigation during capture and session switch refuse before writing', async () => {
  badArchive = true;
  assert.equal((await send()).ok, false);
  assert.ok(nativeCalls.some(({ packet }) => packet.op === 'check'));
  assert.equal(writes().length, 0);
  badArchive = false;
  replaceAtEnd = true;
  assert.equal((await send()).ok, false);
  assert.ok(messages().some((item) => item.searchParams.get('before') === id(1)));
  assert.equal(writes().length, 0);
  replaceAtEnd = false;
  activeTab = { id: 17, active: true, url };
  reads.length = 0;
  principalAtEnd = true;
  assert.equal((await send()).ok, false);
  assert.ok(messages().some((item) => item.searchParams.get('before') === id(1)));
  assert.equal(writes().length, 0);
  principalAtEnd = false;
  replaceArchiveAtEnd = true;
  reads.length = 0;
  assert.equal((await send()).ok, false);
  assert.ok(messages().some((item) => item.searchParams.get('before') === id(1)));
  assert.equal(writes().length, 0);
});

test('the same Dot ID is distinct across workspaces and a mid-capture workspace switch is refused', async () => {
  const first = await send();
  assert.equal(first.ok, true, JSON.stringify(first));
  assert.equal(receipt(first).created, 1);

  activeAccount = 'another-workspace';
  const second = await send();
  assert.equal(second.ok, true, JSON.stringify(second));
  assert.equal(receipt(second).created, 1);
  assert.equal(writes()[1].packet.conversations[0].externalId, 'dot:' + dotId);
  assert.deepEqual(writes()[1].packet.conversations[0].metadata.capturePrincipal, [
    userId,
    activeAccount,
  ]);

  accountAtEnd = true;
  reads.length = 0;
  const switched = await send();
  assert.equal(switched.ok, false);
  assert.equal(switched.code, 'selection_changed');
  assert.equal(writes().length, 2);

  accountAtEnd = false;
  activeAccount = accountId;
  const replay = await send();
  assert.equal(replay.ok, true, JSON.stringify(replay));
  assert.equal(receipt(replay).unchanged, 1);
  assert.deepEqual(writes()[2].packet, writes()[0].packet);
});
