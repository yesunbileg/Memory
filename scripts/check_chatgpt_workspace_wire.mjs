// Synthetic upstream responses, real unmodified ChatGPT ordinary adapter.
import assert from 'node:assert/strict';
import { syncChatGPT } from '../vendor/hstry/extension/providers/chatgpt.js';

const userId = 'synthetic-user';
const accountId = '7AbC1234-workspace';
const id = 'd'.repeat(32);
const calls = [];
const captures = [];
let signedInUser = userId;
globalThis.fetch = async (input, init) => {
  const path = new URL(input).pathname;
  if (path === '/api/auth/session')
    return Response.json({ user: { id: signedInUser }, account: { id: accountId }, accessToken: 'fixture' });
  if (path.includes('/accounts/check/'))
    return Response.json({ accounts: { active: { account: { account_id: accountId, structure: 'workspace' } } } });
  calls.push([path, init.headers['chatgpt-account-id']]);
  if (path === '/backend-api/conversations')
    return Response.json({ items: [{ id }], total: 1 });
  assert.equal(path, '/backend-api/conversation/' + id);
  return Response.json({
    id, title: 'Synthetic workspace chat', update_time: 1700000100,
    current_node: 'node1',
    mapping: { node1: { id: 'node1', message: {
      id: 'upstream-message-id', author: { role: 'user' }, create_time: 1700000000,
      content: { content_type: 'text', parts: ['Visible workspace text 🦀'] },
    } } },
  });
};
const run = () => syncChatGPT({
  state: {},
  chatgptSyncList: { version: 1, entries: [{ userId, accountId, conversationIds: [id], projectIds: [] }] },
  captureTypes: { recents: true },
  push: async (source, adapter, conversations) => {
    captures.push({ source, adapter, conversations });
    return conversations.length;
  },
});
await run();
assert.equal(captures.length, 1);
const [capture] = captures;
assert.equal(capture.source, 'chatgpt-web-7abc1234');
assert.equal(capture.adapter, 'chatgpt-web');
assert.deepEqual(capture.conversations[0].metadata, {
  url: 'https://chatgpt.com/c/' + id, accountId,
});
assert.equal(capture.conversations[0].messages[0].metadata.id, 'upstream-message-id');
assert.ok(calls.every(([, account]) => account === accountId));
assert.ok(calls.some(([path]) => path.startsWith('/backend-api/conversation/')));
// The producer itself verifies this binding but does not pass it to the host.
const before = calls.length;
signedInUser = 'another-synthetic-user';
await run();
assert.equal(calls.length, before);
assert.equal(captures.length, 1);
console.log(JSON.stringify(capture));
