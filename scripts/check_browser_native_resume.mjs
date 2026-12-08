// Exercise the actual browser worker with synthetic sendNativeMessage and
// in-memory storage. No browser profile, provider, or real API is touched.
import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import { readFileSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { PROVIDERS } from '../vendor/hstry/extension/providers/index.js';
import {
  popup,
  providerSyncScopes,
  runtimeId,
} from '../vendor/hstry/extension/test/fixtures/worker-popup.js';

const wireError = process.argv[2] ?? 'write_unconfirmed';
const provider = process.env.AI_MEMORY_SYNTHETIC_PROVIDER ?? 'chatgpt';
assert.ok(['chatgpt', 'claude', 'gemini'].includes(provider));
const variant = process.env.AI_MEMORY_SYNTHETIC_WIRE_VARIANT ?? 'default';
const expectedHostNoAck = process.env.AI_MEMORY_SYNTHETIC_EXPECT_HOST_NO_ACK === '1';
const crashBeforeQuarantine = process.env.AI_MEMORY_SYNTHETIC_CRASH_POINT === '1';
let stoppedBeforeQuarantine = false;
let badgeFailures = 0;
const archiveId = process.env.AI_MEMORY_SYNTHETIC_ARCHIVE_ID ?? 'a'.repeat(32);
const nativeHost = 'org.ai_memory.archive_' + archiveId;
const discover = 'org.ai_memory.connect_' + runtimeId;
const ready = { status: 'ok', service: 'ai-memory', schema: 2, archive_instance_id: archiveId };
const storage = {
  settings: {
    archiveId: '',
    nativeHost: '',
    account: 'synthetic',
    providers: { [provider]: true },
    captureTypes: { recents: true },
  },
  providerSyncScopes: { ...providerSyncScopes, gemini: providerSyncScopes.claude },
};

let listener, wake;
let acceptWrite = false;
let captures = 0;
let writes = 0;
const reads = [];
const manifests = process.env.AI_MEMORY_SYNTHETIC_NATIVE_MANIFESTS;
const packetFile = process.env.AI_MEMORY_SYNTHETIC_PACKET_ORACLE;

function launchNative(host, packet) {
  const manifest = JSON.parse(readFileSync(join(manifests, host + '.json')));
  const body = Buffer.from(JSON.stringify(packet), 'utf8');
  const length = Buffer.alloc(4);
  length.writeUInt32LE(body.length);
  return new Promise((resolve, reject) => {
    const child = spawn(manifest.path, [manifest.allowed_origins[0]], {
      stdio: ['pipe', 'pipe', 'pipe'],
      env: acceptWrite ? { ...process.env, AI_MEMORY_SYNTHETIC_COMMIT_FAULT: '' } : process.env,
    });
    const stdout = [];
    const stderr = [];
    child.stdout.on('data', (chunk) => stdout.push(chunk));
    child.stderr.on('data', (chunk) => stderr.push(chunk));
    child.on('error', reject);
    child.stdin.on('error', reject);
    child.on('close', (code) => {
      try {
        assert.equal(Buffer.concat(stderr).length, 0);
        const reply = Buffer.concat(stdout);
        if (expectedHostNoAck && !acceptWrite && !packet.op) {
          assert.equal(code, 75);
          assert.equal(reply.length, 0);
          resolve(null);
          return;
        }
        assert.equal(code, 0);
        assert.equal(reply.readUInt32LE(), reply.length - 4);
        resolve(JSON.parse(reply.subarray(4)));
      } catch (error) { reject(error); }
    });
    child.stdin.end(Buffer.concat([length, body]));
  });
}
globalThis.chrome = {
  storage: {
    local: {
      get: async (key) => structuredClone({ [key]: storage[key] }),
      set: async (data) => {
        if (
          crashBeforeQuarantine &&
          !stoppedBeforeQuarantine &&
          data.status?.[provider]?.lastErrorCode === 'write_unconfirmed' &&
          !data.status[provider].running
        ) {
          // Freeze this worker immediately before its first quarantine write.
          // A fresh module gets only the actually persisted browser storage.
          stoppedBeforeQuarantine = true;
          return new Promise(() => {});
        }
        return Object.assign(storage, structuredClone(data));
      },
    },
  },
  runtime: {
    id: runtimeId,
    sendNativeMessage: async (host, packet) => {
      if (packet.op === 'discover' || packet.op === 'check') {
        reads.push([host, packet]);
        return manifests ? launchNative(host, packet) : ready;
      }
      assert.equal(host, nativeHost);
      assert.equal(packet.archive_instance_id, archiveId);
      writes++;
      if (manifests) {
        const result = await launchNative(host, packet);
        if (expectedHostNoAck && !acceptWrite) {
          assert.equal(result, null);
          writeFileSync(packetFile, JSON.stringify(packet), { mode: 0o600 });
          throw new Error('native process disconnected without a capture acknowledgement');
        }
        assert.deepEqual(result, {
          conversations: 1, created: acceptWrite ? 0 : 1, updated: 0, unchanged: acceptWrite ? 1 : 0,
        });
        if (!acceptWrite) {
          writeFileSync(packetFile, JSON.stringify(packet), { mode: 0o600 });
          throw new Error('synthetic loss between native commit receipt and extension delivery');
        }
        return result;
      }
      if (acceptWrite) return { conversations: 1, created: 0, updated: 0, unchanged: 1 };
      if (wireError === 'transport-disconnect')
        throw new Error('synthetic native process closed without a response frame');
      return { error: wireError };
    },
    onInstalled: { addListener() {} },
    onStartup: { addListener() {} },
    onMessage: { addListener(fn) { listener = fn; } },
  },
  alarms: {
    get: async () => null,
    create: async () => {},
    clear: async () => {},
    onAlarm: { addListener(fn) { wake = fn; } },
  },
  action: {
    setBadgeBackgroundColor: async () => {},
    setBadgeText: async ({ text }) => { if (text === '!') badgeFailures++; },
  },
};
const claude = provider === 'claude';
const externalId = process.env.AI_MEMORY_SYNTHETIC_EXTERNAL_ID ?? 'synthetic-content';
const adapter = claude ? 'claude-web' : provider === 'gemini' ? 'gemini-web' : 'chatgpt-web';
const source = claude ? 'claude-web-d3c4b5a6' : adapter;
const message = {
  role: 'user', content: 'Synthetic visible text 🦀', createdAt: 1700000000123,
  metadata: { id: 'synthetic-native-id' },
  parts: claude ? [
    { id: 'p-1', type: 'text', text: 'Synthetic ' },
    { id: 'p-2', type: 'text', text: 'visible text 🦀' },
  ] : [{ id: 'p-1', type: 'text', text: 'Synthetic visible text 🦀' }],
};
PROVIDERS[provider].sync = async ({ push }) => {
  captures++;
  if (variant === 'workspace') {
    const realWire = JSON.parse(execFileSync(process.execPath, [
      new URL('./check_chatgpt_workspace_wire.mjs', import.meta.url).pathname,
    ], { encoding: 'utf8' }));
    await push(realWire.source, realWire.adapter, realWire.conversations);
    return { state: { watermark: 999 }, conversations: 1 };
  }
  if (provider === 'gemini') {
    await push(adapter, adapter, [{
      externalId: 'synthetic-legacy-thread',
      provider: 'google',
      updatedAt: 1700000000456,
      metadata: { accountId: 'synthetic-session' },
      messages: [{ ...message, metadata: { id: 'record:1' } }],
    }]);
    return { state: { watermark: 999 }, conversations: 1 };
  }
  await push(source, adapter, manifests ? [{
    externalId,
    title: 'Synthetic receipt verification',
    provider: claude ? 'anthropic' : 'openai',
    updatedAt: 1700000000456,
    metadata: claude ? {
      url: 'https://claude.ai/chat/' + externalId,
      orgId: 'D3c4B5A6-TestOrg',
      capturePrincipal: ['synthetic-user', 'D3c4B5A6-TestOrg'],
    } : {
      url: 'https://chatgpt.com/c/' + externalId,
      accountId: 'synthetic-account',
      capturePrincipal: ['synthetic-user', 'synthetic-account'],
    },
    messages: [message],
  }] : [{ externalId: 'synthetic-content' }]);
  return { state: { watermark: 999 }, conversations: 1 };
};

await import('../vendor/hstry/extension/background.js?synthetic-receipt-boundary');
const send = (type) =>
  new Promise((resolve) => listener({ type, provider }, popup, resolve));
const entry = () => storage.status?.[provider];
async function until(predicate) {
  for (let i = 0; i < (manifests ? 10000 : 500) && !predicate(); i++) await new Promise((resolve) => setTimeout(resolve, 2));
  assert.ok(predicate(), 'worker did not reach expected state');
}

assert.deepEqual(await send('checkApi'), { ok: true, archiveId });
assert.deepEqual(reads, [[discover, { op: 'discover' }], [nativeHost, { op: 'check', archive_instance_id: archiveId }]]);
assert.equal(storage.settings.nativeHost, nativeHost);
assert.equal(storage.settings.archiveId, archiveId);
assert.equal(writes, 0);
await send('checkApi');
assert.deepEqual(reads.at(-1), [nativeHost, { op: 'check', archive_instance_id: archiveId }]);

assert.equal((await send('syncProvider')).ok, true);
const restart = () => import('../vendor/hstry/extension/background.js?synthetic-receipt-restart');
if (crashBeforeQuarantine) {
  await until(() => stoppedBeforeQuarantine);
  const retained = entry();
  console.log(JSON.stringify({
    crash: 'before-quarantine-persistence',
    durablePending: retained?.writePending === true,
    writes,
  }));
  assert.equal(retained?.running, true);
  assert.equal(retained?.writePending, true);
  await restart();
}
await until(() => entry()?.lastErrorCode && !entry()?.running);
const observed = entry();
console.log(JSON.stringify({
  code: observed.lastErrorCode,
  autoRetryScheduled: Number.isFinite(observed.nextRetryMs),
  writes,
}));
assert.equal(observed.lastErrorCode, 'write_unconfirmed');
assert.equal(observed.nextRetryMs, null);
assert.deepEqual(observed.state, {});
assert.equal(observed.continuationPending, false);
assert.equal(writes, 1);

if (!crashBeforeQuarantine) await restart();
const previousFailures = badgeFailures;
const previousReads = reads.length;
wake({ name: 'hstry-sync' });
await until(() => reads.length > previousReads && badgeFailures > previousFailures);
assert.equal(captures, 1);
assert.equal(writes, 1);
assert.equal(entry().lastErrorCode, 'write_unconfirmed');

acceptWrite = true;
assert.equal((await send('syncProvider')).ok, true);
await until(() => entry()?.state?.watermark === 999 && !entry()?.running);
assert.equal(captures, 2);
assert.equal(writes, 2);
console.log('BROWSER_NATIVE_RECEIPT_PASS: auto-pair/read, quarantine, no automatic replay, manual acknowledged replay');
