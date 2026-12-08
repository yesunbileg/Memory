// Real generated Native Messaging launchers with synthetic browser identities.
// The unchanged vendored worker owns the actual discover/check protocol.
import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import { readFileSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import {
  checkConnection,
  discoverConnection,
  nativeRequest,
} from '../vendor/hstry/extension/worker-auth.js';

const [state, manifests, archiveId] = process.argv.slice(2);
const extension = 'a'.repeat(32);
const host = 'org.ai_memory.archive_' + archiveId;
const calls = [];

function native(name, packet, originOverride) {
  const manifest = JSON.parse(readFileSync(join(manifests, name + '.json'), 'utf8'));
  const origin = originOverride ?? manifest.allowed_origins[0];
  const body = Buffer.from(JSON.stringify(packet), 'utf8');
  const prefix = Buffer.alloc(4);
  prefix.writeUInt32LE(body.length);
  calls.push([name, packet.op ?? 'capture']);
  return new Promise((resolve, reject) => {
    const child = spawn(manifest.path, [origin], { stdio: ['pipe', 'pipe', 'pipe'] });
    const out = [];
    const err = [];
    child.stdout.on('data', (data) => out.push(data));
    child.stderr.on('data', (data) => err.push(data));
    child.stdin.on('error', (error) => {
      if (error.code !== 'EPIPE' || !originOverride) reject(error);
    });
    child.on('error', reject);
    child.on('close', (code) => {
      try {
        assert.equal(code, 0);
        assert.equal(Buffer.concat(err).length, 0);
        const frame = Buffer.concat(out);
        assert.equal(frame.readUInt32LE(), frame.length - 4);
        resolve(JSON.parse(frame.subarray(4)));
      } catch (error) {
        reject(error);
      }
    });
    child.stdin.end(Buffer.concat([prefix, body]));
  });
}

globalThis.chrome = { runtime: { id: extension, sendNativeMessage: native } };
const pair = { archiveId, nativeHost: host };
const health = { op: 'check', archive_instance_id: archiveId };
if (state === 'active') {
  assert.deepEqual(await discoverConnection(extension), { ok: true, archiveId });
  assert.deepEqual(calls, [['org.ai_memory.connect_' + extension, 'discover'], [host, 'check']]);
} else if (state === 'revoked') {
  // A valid paired config cannot reach a revoked local socket. The public
  // launcher never claims provider authority nor returns archive metadata.
  assert.deepEqual(await native(host, health), { error: 'archive_unavailable' });
  const result = await checkConnection(pair);
  assert.equal(result.ok, false);
  assert.equal(result.code, 'incompatible_server'); // existing vendor taxonomy
} else if (state === 'restored') {
  assert.deepEqual(await checkConnection(pair), { ok: true, archiveId });
  assert.deepEqual(await native(host, health, 'chrome-extension://' + 'b'.repeat(32) + '/'), {
    error: 'unauthorized',
  });
  assert.deepEqual(await native(host, { ...health, archive_instance_id: 'f'.repeat(32) }), {
    error: 'archive_changed',
  });
} else if (state === 'workspace') {
  const produced = JSON.parse(execFileSync(process.execPath, [
    new URL('./check_chatgpt_workspace_wire.mjs', import.meta.url).pathname,
  ], { encoding: 'utf8' }));
  const packet = { ...produced, archive_instance_id: archiveId };
  assert.deepEqual(await checkConnection(pair), { ok: true, archiveId });
  assert.deepEqual(await native(host, packet, 'chrome-extension://' + 'b'.repeat(32) + '/'), {
    error: 'unauthorized',
  });
  const invoke = () => nativeRequest(host, packet, { timeoutMs: 30000, timeoutCode: 'write_unconfirmed' });
  assert.deepEqual(await invoke(), { conversations: 1, created: 1, updated: 0, unchanged: 0 });
  assert.deepEqual(await invoke(), { conversations: 1, created: 0, updated: 0, unchanged: 1 });
  writeFileSync(join(process.env.HOME, 'workspace-chatgpt.json'), JSON.stringify(packet), { mode: 0o600 });
  const gemini = {
    adapter: 'gemini-web',
    source: 'gemini-web',
    archive_instance_id: archiveId,
    conversations: [{
      externalId: 'synthetic-gemini-thread',
      title: 'Legacy Gemini fixture',
      updatedAt: 1700000100123,
      provider: 'google',
      metadata: { accountId: 'synthetic-session' },
      messages: [{
        role: 'user', content: 'Gemini visible synthetic text', createdAt: 1700000000123,
        metadata: { id: 'record:1' },
        parts: [{ id: 'p-1', type: 'text', text: 'Gemini visible synthetic text' }],
      }],
    }],
  };
  assert.deepEqual(await nativeRequest(host, gemini, { timeoutMs: 30000 }),
    { conversations: 1, created: 1, updated: 0, unchanged: 0 });
  assert.deepEqual(await nativeRequest(host, gemini, { timeoutMs: 30000 }),
    { conversations: 1, created: 0, updated: 0, unchanged: 1 });
  writeFileSync(join(process.env.HOME, 'gemini-legacy.json'), JSON.stringify(gemini), { mode: 0o600 });
} else if (state === 'capture') {
  const external = 'synthetic-org-chat';
  const org = 'D3c4B5A6-TestOrg';
  const packet = {
    source: 'claude-web-d3c4b5a6',
    adapter: 'claude-web',
    account: 'not-the-verified-account',
    archive_instance_id: archiveId,
    conversations: [{
      externalId: external,
      title: 'Synthetic verified group',
      createdAt: 1700000000123,
      updatedAt: 1700000100123,
      provider: 'anthropic',
      metadata: {
        url: 'https://claude.ai/chat/' + external,
        orgId: org,
        capturePrincipal: ['SyntheticVerifiedAccount', org],
      },
      messages: [{
        role: 'assistant',
        content: 'Visible provider text 🦀',
        createdAt: 1700000000456,
        metadata: { id: 'canonical-provider-upstream-id' },
        parts: [
          { id: 'p-1', type: 'text', text: 'Visible ' },
          { id: 'p-2', type: 'text', text: 'provider text 🦀' },
        ],
      }],
    }],
  };
  const invoke = () => nativeRequest(host, packet, { timeoutMs: 20000, timeoutCode: 'write_unconfirmed' });
  const receipts = await Promise.all([invoke(), invoke()]);
  assert.deepEqual(receipts.map((reply) => reply.created).sort(), [0, 1]);
  assert.deepEqual(receipts.map((reply) => reply.unchanged).sort(), [0, 1]);
  assert.ok(receipts.every((reply) => reply.conversations === 1 && reply.updated === 0));
  writeFileSync(join(process.env.HOME, 'grouped-claude.json'), JSON.stringify(packet), { mode: 0o600 });
} else {
  throw new Error('unknown synthetic check state');
}
console.log('BROWSER_NATIVE_STATE_PASS ' + state);
