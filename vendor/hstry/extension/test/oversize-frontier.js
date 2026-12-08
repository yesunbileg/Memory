import assert from 'node:assert/strict';
import test from 'node:test';

import { drainSelected } from '../providers/queue.js';

test('local oversize skip never records an archive receipt or blocks a later batch', async () => {
  const run = {
    warnings: [],
    groups: [
      {
        ids: ['over', 'small'],
        failed: [],
        sourceId: 'chatgpt-web',
        adapter: 'chatgpt',
        principalId: 'fixture-principal',
        key: 'fixture-principal',
        lastSyncMs: 1,
      },
    ],
    started: 2,
    detected: 2,
    processed: 0,
  };
  const state = { accounts: {} };
  const checkpoints = [];
  const uploaded = [];
  const result = await drainSelected({
    run,
    state,
    field: 'accounts',
    provider: 'ChatGPT',
    read: async (_, id) => ({ externalId: id }),
    push: async (_, __, chats) => {
      assert.deepEqual(
        chats.map((chat) => chat.externalId),
        ['over', 'small'],
      );
      return { accepted: 1, oversized: [0] };
    },
    onAccepted: (_, chats) => uploaded.push(...chats),
    report: async () => {},
    checkpoint: async (snapshot) => checkpoints.push(structuredClone(snapshot)),
    canResume: true,
    guard: async () => {},
  });
  assert.deepEqual(uploaded, [{ externalId: 'small' }]);
  assert.equal(result.conversations, 1);
  assert.equal(result.hasMore, false);
  assert.equal(checkpoints.at(-1).pending, undefined);
});
