import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { setTimeout } from 'node:timers/promises';
import { runInNewContext } from 'node:vm';
import { test } from 'node:test';

const driver = readFileSync(new URL('../../src/ai_memory/web_docs_driver.js', import.meta.url), 'utf8');
const origin = 'https://docs.google.com';
const entries = Array.from({length: 4}, (_, i) => ({
  id: 'synthetic-document-id-0000' + i,
  known: 'b'.repeat(64),
}));

function fakeBrowser({failRead = true, latency = 15, exportChunks = null, realDigest = false} = {}) {
  const state = {memoryGoogleAuthuser: 7};
  const stats = { peak: 0, active: 0, requests: [], pages: 0, cancelled: 0, digests: 0 };
  const page = {
    goto: async () => ({ok: () => true}),
    url: () => origin + '/robots.txt',
    isClosed: () => false,
    evaluate: (cb, payload) => runInNewContext('(' + cb + ')(payload)', {
      payload, location: {origin}, URL, TextEncoder, TextDecoder, AbortSignal,
      crypto: {subtle: {digest: async (_, value) => {
        stats.digests++;
        return realDigest ? createHash('sha256').update(value).digest() : new Uint8Array(32).fill(0xbb);
      }}},
      fetch: async (route, opts) => {
        assert.equal(opts.cache, 'no-store');
        assert.ok(opts.signal);
        assert.equal(route.searchParams.get('format'), 'txt');
        stats.requests.push(String(route));
        stats.peak = Math.max(stats.peak, ++stats.active);
        await setTimeout(latency);
        stats.active--;
        if (failRead && route.pathname.includes(entries[2].id)) throw Error('synthetic timeout');
        const chunks = exportChunks ?? [new TextEncoder().encode('synthetic \r\n')];
        let index = 0;
        return {ok: true, headers: {get: key => key === 'content-type' ? 'text/plain' : null},
          body: {getReader: () => ({
            read: async () => index < chunks.length
              ? {done: false, value: chunks[index++]} : {done: true},
            cancel: async () => {stats.cancelled++;},
            releaseLock: () => {},
          })},
          arrayBuffer: async () => new TextEncoder().encode('synthetic \r\n').buffer};
      },
    }),
  };
  async function run(input) {
    let result;
    await runInNewContext('(async () => {\n' + driver + '\n})()', {
      input, state, URL,
      context: {newPage: async () => {stats.pages++; return page;}},
      console: {log: line => {result = JSON.parse(line.split('AI_MEMORY_DOCS_RESULT=')[1]);}},
    });
    return result;
  }
  return {run, stats};
}

test('clean exports overlap; failed and changed exports are not proof', async () => {
  const sent = entries.map((row, i) => i === 1 ? {...row, known: 'c'.repeat(64)} : row);
  const {run, stats} = fakeBrowser();
  assert.deepEqual(await run({action: 'inspect_many', entries: sent}),
    {status: 'inspected', matches: [true, false, false, true]});
  assert.equal(stats.peak, 4);
  assert.equal(stats.pages, 1);
  assert.equal(stats.requests.length, 4);
  assert.ok(stats.requests.every(route => route.endsWith('authuser=7')));
});

test('invalid or oversized batch never opens the browser', async () => {
  const {run, stats} = fakeBrowser();
  assert.deepEqual(await run({action: 'inspect_many', entries: [...entries, entries[0]]}),
    {status: 'unavailable'});
  assert.deepEqual(await run({action: 'inspect_many', entries: [{...entries[0], id: '../private'}]}),
    {status: 'unavailable'});
  assert.equal(stats.pages, 0);
});

test('all-clean baseline needs four worker invocations; the batch needs one', async t => {
  const serial = fakeBrowser({failRead: false, latency: 40});
  const batched = fakeBrowser({failRead: false, latency: 40});
  let start = performance.now();
  for (const entry of entries) {
    assert.deepEqual(await serial.run({action: 'inspect', ...entry}),
      {status: 'ready', hash: entry.known});
  }
  const serialMs = performance.now() - start;
  start = performance.now();
  assert.deepEqual(await batched.run({action: 'inspect_many', entries}),
    {status: 'inspected', matches: [true, true, true, true]});
  const batchedMs = performance.now() - start;
  assert.equal(serial.stats.pages, 1);
  assert.equal(serial.stats.requests.length, batched.stats.requests.length);
  assert.equal(serial.stats.peak, 1);
  assert.equal(batched.stats.peak, 4);
  t.diagnostic(`fake 40 ms/export: serial ${serialMs.toFixed(1)} ms; batch ${batchedMs.toFixed(1)} ms`);
});

test('oversized streamed text cannot attest an export and cancels its body', async () => {
  const buffer = new Uint8Array(1024 * 1024).fill(0x61);
  const {run, stats} = fakeBrowser({
    failRead: false, latency: 0,
    exportChunks: [buffer, buffer, buffer, buffer, new Uint8Array([0x61])],
  });
  assert.deepEqual(await run({action: 'inspect_many', entries: [entries[0]]}),
    {status: 'inspected', matches: [false]});
  assert.equal(stats.cancelled, 1);
  assert.equal(stats.digests, 0);
});

test('streaming preserves split UTF-8 and newline normalization', async () => {
  const known = createHash('sha256').update('á\n').digest('hex');
  const {run, stats} = fakeBrowser({failRead: false, latency: 0, realDigest: true,
    exportChunks: [Uint8Array.of(0xc3), Uint8Array.of(0xa1, 0x0d), Uint8Array.of(0x0a)]});
  assert.deepEqual(await run({action: 'inspect_many', entries: [{...entries[0], known}]}),
    {status: 'inspected', matches: [true]});
  assert.equal(stats.cancelled, 0);
  assert.equal(stats.digests, 1);
});
