// Nonvisual transport integration, exercising the real background worker.
import assert from 'node:assert/strict';
import { runtimeId, popup, providerSyncScopes } from './fixtures/worker-popup.js';
import { PROVIDERS } from '../providers/index.js';
const LIMIT = 16 * 1024 * 1024;
let status = {},
  listener,
  alarmListener,
  alarmFinished;
let rejectBodies = false,
  ackOverride = null,
  failAtPost = null,
  nextWatermark = 999;
const posted = [];
const archiveId = 'a'.repeat(32),
  nativeHost = 'org.ai_memory.archive_' + archiveId;
const settings = {
  archiveId,
  nativeHost,
  port: 41770,
  token: 'synthetic-private-ingest-token',
  account: 'synthetic-namespace',
  providers: { chatgpt: true },
  captureTypes: { recents: true },
};
globalThis.chrome = {
  storage: {
    local: {
      get: async (key) =>
        key === 'providerSyncScopes'
          ? { providerSyncScopes }
          : key === 'settings'
            ? { settings }
            : key === 'status'
              ? { status: structuredClone(status) }
              : {},
      set: async (data) => {
        if (data.status) status = structuredClone(data.status);
      },
    },
  },
  runtime: {
    id: runtimeId,
    onInstalled: { addListener() {} },
    onStartup: { addListener() {} },
    onMessage: {
      addListener(fn) {
        listener = fn;
      },
    },
  },
  alarms: {
    onAlarm: {
      addListener(fn) {
        alarmListener = fn;
      },
    },
    get: async () => null,
    create: async () => {},
  },
  action: {
    onClicked: { addListener() {} },
    setBadgeText: async ({ text }) => {
      if (text !== '…' && alarmFinished) {
        alarmFinished();
        alarmFinished = null;
      }
    },
    setBadgeBackgroundColor: async () => {},
  },
};
const raw = '漢🦦\n '.repeat(1_000_000); // UTF-8, not JS string length, determines wire size.
const conversation = (id, n = 1) => ({
  externalId: id,
  updatedAt: 1700000000000,
  metadata: { accountId: 'native-account' },
  messages: Array.from({ length: n }, (_, i) => ({
    role: i % 2 ? 'assistant' : 'user',
    content: raw,
    metadata: { id: `native-${i}` },
  })),
});
let packet = [conversation('one'), conversation('two')];
chrome.runtime.sendNativeMessage = async (host, packet) => {
  assert.equal(host, nativeHost);
  if (packet.op === 'check')
    return { status: 'ok', service: 'ai-memory', schema: 2, archive_instance_id: archiveId };
  const bytes = new TextEncoder().encode(JSON.stringify(packet)).length;
  posted.push({ bytes, packet });
  if (failAtPost === posted.length) return { error: 'archive_unavailable' };
  if (rejectBodies || bytes > LIMIT) return { error: 'body_too_large' };
  return {
    conversations: ackOverride ?? packet.conversations.length,
    created: packet.conversations.length,
    updated: 0,
    unchanged: 0,
  };
};
PROVIDERS.chatgpt.sync = async ({ push }) => {
  const receipt = await push('chatgpt-web', 'chatgpt-web', packet);
  return { state: { watermark: nextWatermark }, conversations: receipt.accepted };
};
await import('../background.js?byte-batches');
async function run() {
  await new Promise((resolve) =>
    listener({ type: 'syncProvider', provider: 'chatgpt' }, popup, resolve),
  );
  for (let i = 0; i < 100 && status.chatgpt?.running; i++)
    await new Promise((r) => setTimeout(r, 2));
}
await run();
assert.equal(
  status.chatgpt.lastErrorCode,
  null,
  'count-only batching must not hit the 16 MiB receiver limit',
);
assert.ok(posted.length > 1);
assert.ok(posted.every((p) => p.bytes <= LIMIT));
assert.deepEqual(
  posted.flatMap((p) => p.packet.conversations),
  packet,
);
posted.length = 0;
packet = [conversation('long', 4)];
await run();
assert.equal(status.chatgpt.lastErrorCode, null);
assert.ok(posted.length > 1);
assert.ok(posted.every((p) => p.bytes <= LIMIT));
assert.deepEqual(
  posted.flatMap((p) => p.packet.conversations.flatMap((c) => c.messages)),
  packet[0].messages,
);
assert.ok(
  posted.every(
    (p) =>
      p.packet.account === 'synthetic-namespace' &&
      p.packet.conversations.every(
        (c) => c.externalId === 'long' && c.metadata.accountId === 'native-account',
      ),
  ),
);
posted.length = 0;
const indivisible = {
  externalId: 'indivisible',
  updatedAt: 1700000000000,
  metadata: { accountId: 'native-account' },
  messages: [{ role: 'user', metadata: { id: 'big' }, content: 'x'.repeat(LIMIT) }],
};
const normal = {
  externalId: 'normal',
  messages: [{ role: 'user', content: 'small fixture', metadata: { id: 'm' } }],
};
packet = [normal, indivisible];
await run();
assert.equal(status.chatgpt.lastErrorCode, null);
assert.equal(status.chatgpt.progress.phase, 'attention');
assert.match(status.chatgpt.selectionWarning, /cannot be split without losing data/);
assert.deepEqual(
  posted.flatMap((p) => p.packet.conversations),
  [normal],
);
assert.equal(status.chatgpt.progress.accepted, 1);
assert.equal(status.chatgpt.oversizeMemo.length, 1);
assert.ok(
  !JSON.stringify(status).includes('indivisible'),
  'status contains hashes, not IDs or text',
);
assert.deepEqual(status.chatgpt.state, { watermark: 999 });
posted.length = 0;
packet = [indivisible, { ...normal, externalId: 'new-neighbor' }];
await new Promise((resolve) => {
  alarmFinished = resolve;
  alarmListener({ name: 'hstry-sync' });
});
assert.deepEqual(
  posted.flatMap((p) => p.packet.conversations),
  [packet[1]],
);
assert.match(status.chatgpt.selectionWarning, /cannot be split without losing data/);
posted.length = 0;
packet = [
  {
    ...indivisible,
    updatedAt: indivisible.updatedAt + 1,
    messages: [{ role: 'user', content: 'now fits', metadata: { id: 'big' } }],
  },
];
await new Promise((resolve) => {
  alarmFinished = resolve;
  alarmListener({ name: 'hstry-sync' });
});
assert.deepEqual(
  posted.flatMap((p) => p.packet.conversations),
  packet,
);
assert.equal(status.chatgpt.oversizeMemo.length, 0);
assert.equal(status.chatgpt.selectionWarning, null);
posted.length = 0;
rejectBodies = true;
packet = [
  {
    externalId: 'fits-but-rejected',
    messages: [{ role: 'user', content: 'short text', metadata: { id: 'm' } }],
  },
];
await run();
assert.equal(posted.length, 1);
assert.equal(status.chatgpt.lastErrorCode, 'body_too_large');
await new Promise((resolve) => {
  alarmFinished = resolve;
  alarmListener({ name: 'hstry-sync' });
});
assert.equal(posted.length, 1, 'permanent 413 must not loop on automatic interval capture');
await run();
assert.equal(posted.length, 2, 'explicit manual retry remains possible');
posted.length = 0;
rejectBodies = false;
packet = [conversation('duplicate-native-ids', 4)];
packet[0].messages[2].metadata.id = packet[0].messages[0].metadata.id;
await run();
assert.equal(status.chatgpt.progress.phase, 'attention');
assert.equal(posted.length, 0, 'duplicate native IDs across chunks must fail before any write');
posted.length = 0;
packet = [
  {
    externalId: 'unacknowledged',
    messages: [{ role: 'user', content: 'short', metadata: { id: 'm' } }],
  },
];
ackOverride = 0;
nextWatermark = 1000;
await run();
assert.equal(
  status.chatgpt.lastErrorCode,
  'archive_unavailable',
  'partial/zero HTTP success acknowledgement is not full success',
);
assert.deepEqual(status.chatgpt.state, { watermark: 999 });
ackOverride = null;
posted.length = 0;
packet = [conversation('partial-chunks', 3)];
failAtPost = 2;
await run();
assert.equal(posted.length, 2);
assert.equal(status.chatgpt.lastErrorCode, 'archive_unavailable');
assert.deepEqual(
  status.chatgpt.state,
  { watermark: 999 },
  'saved first chunk cannot advance a failed snapshot watermark',
);
failAtPost = null;
posted.length = 0;
await run();
assert.equal(status.chatgpt.lastErrorCode, null);
assert.equal(posted.length, 3);
assert.deepEqual(status.chatgpt.state, { watermark: 1000 });
console.log(
  'PASS UTF-8 byte batching, exact native message chunks, bounded permanent oversized failure',
);
