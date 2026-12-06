import test from 'node:test';
import assert from 'node:assert/strict';
import { accountPlan } from '../account-overview.js';

const owner = (user, scope) => JSON.stringify([user, scope]);
const selection = (principalId, chats = [], more = {}) => ({
  principalId,
  conversationIds: chats,
  projectIds: [],
  ...more,
});

test('Claude counts people, not workspaces; equal workspace or chat IDs stay independent', () => {
  const first = owner('person-one', 'workspace-one');
  const second = owner('person-one', 'workspace-two');
  const third = owner('person-two', 'workspace-one');
  const plan = accountPlan(
    'claude',
    {
      entries: [
        selection(third, ['chat']),
        selection(second, ['chat']),
        selection(first, ['chat']),
      ],
    },
    {
      progress: {
        accountsUnavailable: 1,
        scopeResults: [
          { principalId: first, state: 'checked' },
          { principalId: second, state: 'unavailable' },
          { principalId: owner('old-person', 'workspace-one'), state: 'checked' },
        ],
      },
    },
    [{ principalId: first, title: 'Local workspace title' }],
  );
  assert.equal(plan.accountCount, 2);
  assert.equal(plan.selectedAccountCount, 2);
  assert.equal(plan.scopeCount, 3);
  assert.equal(plan.unavailableCount, 1);
  assert.deepEqual(
    plan.groups.map((group) => [
      group.label,
      group.items.map(({ label, chats, state }) => [label, chats, state]),
    ]),
    [
      [
        'Account 1',
        [
          ['Local workspace title', 1, 'checked'],
          ['Workspace 2', 1, 'unavailable'],
        ],
      ],
      ['Account 2', [['Workspace 1', 1, 'unknown']]],
    ],
  );
  assert.doesNotMatch(JSON.stringify(plan), /person-one|person-two|old-person/);
});

test('ChatGPT keeps per-workspace Recents and selected project counts', () => {
  const first = owner('person-one', 'space-one');
  const second = owner('person-one', 'space-two');
  const third = owner('person-two', 'space-one');
  const plan = accountPlan(
    'chatgpt',
    {
      entries: [
        selection(second, [], { includeRecents: true }),
        selection(first, [], { projectIds: ['project'] }),
      ],
    },
    { progress: { accountsUnavailable: 1 } },
    [{ principalId: third, title: 'Available account' }],
  );
  assert.equal(plan.accountCount, 2);
  assert.equal(plan.selectedAccountCount, 1);
  assert.equal(plan.scopeCount, 2);
  assert.equal(plan.unavailableCount, 1);
  assert.deepEqual(
    plan.groups
      .flatMap((g) => g.items)
      .map(({ projects, recents, selected, state }) => [projects, recents, selected, state]),
    [
      [1, false, true, 'unknown'],
      [0, true, true, 'unknown'],
      [0, false, false, 'unknown'],
    ],
  );
});

test('a Gemini session is not counted as a known account', () => {
  const account = 'gemini-account-' + 'a'.repeat(64);
  const session = 'gemini-session-' + 'b'.repeat(64);
  const plan = accountPlan('gemini', {
    entries: [selection(session, ['chat']), selection(account, ['chat'])],
  });
  assert.equal(plan.accountCount, 1);
  assert.equal(plan.unverifiedCount, 1);
  assert.equal(plan.selectedUnverifiedCount, 1);
  assert.equal(plan.unavailableCount, null);
  assert.deepEqual(
    plan.groups.map((g) => g.label),
    ['Account 1', 'Session 1'],
  );
});

test('duplicate status is unverified and untrusted labels never fall back to raw identity', () => {
  const first = owner('internal-owner', 'internal-workspace');
  const plan = accountPlan(
    'claude',
    { entries: [selection(first, ['chat'])] },
    {
      progress: {
        accountsUnavailable: 0,
        scopeResults: [
          { principalId: first, state: 'checked' },
          { principalId: first, state: 'unavailable' },
        ],
      },
    },
    [{ principalId: first, title: 'Invalid\u202E label' }],
  );
  assert.equal(plan.unavailableCount, 0);
  assert.equal(plan.groups[0].items[0].label, 'Workspace 1');
  assert.equal(plan.groups[0].items[0].state, 'unknown');
  assert.equal(plan.groups[0].items[0].result, null);
});

test('known discovery without a safe title still has a distinct no-selection row', () => {
  const first = owner('bound-user', 'bound-workspace');
  const plan = accountPlan('chatgpt', undefined, undefined, [{ principalId: first }]);
  assert.equal(plan.accountCount, 1);
  assert.equal(plan.selectedAccountCount, 0);
  assert.equal(plan.groups[0].items[0].label, 'Workspace 1');
  assert.equal(plan.groups[0].items[0].selected, false);
  assert.equal(plan.groups[0].items[0].state, 'unknown');
});

test('malformed and noncanonical identities cannot merge with a verified account', () => {
  const first = owner('bound-user', 'bound-workspace');
  const alias = '[ "bound-user", "bound-workspace" ]';
  const plan = accountPlan('chatgpt', {
    entries: [selection(first, ['one']), selection(alias, ['two'])],
  });
  assert.equal(plan.accountCount, 1);
  assert.equal(plan.unverifiedCount, 1);
  assert.equal(plan.groups.length, 2);
  assert.equal(
    plan.groups.every((g) => g.items[0].chats === 1),
    true,
  );
});
