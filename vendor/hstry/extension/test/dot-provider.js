import assert from 'node:assert/strict';
import test from 'node:test';

import { fetchDotConversation } from '../providers/dot.js';

const dotId = 'SyntheticDot~fixture';
const roomId = 'SyntheticRoom';
const dotPath = '/backend-api/tbo/' + dotId;
const roomPath = '/backend-api/messaging/rooms/' + roomId;
const historyPath = roomPath + '/messages?limit=32';
const principal = { id: dotId, userId: 'fixture-user', accountId: 'fixture-account' };
const time = (hour) => '2026-01-02T' + String(hour).padStart(2, '0') + ':00:00Z';
const detail = {
  id: dotId,
  messaging_room_id: roomId,
  display_name: 'Synthetic Dot',
  created_at: time(0),
  updated_at: time(9),
};
const room = {
  id: roomId,
  members: [
    { account_user_id: 'room-human', aeon_id: null },
    { account_user_id: 'room-assistant', aeon_id: dotId },
  ],
};
const message = (id, hour, text, overrides = {}) => ({
  id,
  role: 'user',
  account_user_id: 'room-human',
  created_at: time(hour),
  content: { text },
  ...overrides,
});

function fake(children, details = detail, metadata = room) {
  const calls = [];
  return {
    calls,
    read: async (...args) => {
      const [path] = args;
      assert.equal(args.length, 1, 'no auth fields are passed as payload');
      calls.push(path);
      if (path === dotPath) return details;
      if (path === roomPath) return metadata;
      assert.ok(Object.hasOwn(children, path), 'must follow only observed cursor paths');
      return children[path];
    },
  };
}

test('reads exact room history through its oldest ID pages and exports only visible text', async () => {
  const { calls, read } = fake({
    [historyPath]: {
      items: [
        message('m-4', 4, '  Visible assistant 🐎\r\n', {
          account_user_id: 'room-assistant',
          updated_at: time(5),
          content: {
            text: '  Visible assistant 🐎\r\n',
            attachments: [
              { type: 'widget', hidden_input: 'Never serialize this' },
              { type: 'file', file: { download_url: 'https://do-not-fetch.invalid/file' } },
            ],
          },
        }),
        message('m-5', 5, 'Wrong sender', { account_user_id: 'outsider', hidden: true }),
        message('m-6', 6, 'No envelope', { role: 'tool' }),
      ],
    },
    [historyPath + '&before=m-4']: {
      items: [
        message('m-0', 0, 'Removed', { deleted_at: time(1) }),
        message('m-1', 1, 'Visible human'),
        message('m-2', 2, 'Do not export internal', { visibility: 'hidden' }),
        message('m-3', 3, '', { content: { attachments: [{ type: 'call' }] } }),
      ],
    },
    [historyPath + '&before=m-0']: { items: [] },
  });
  const result = await fetchDotConversation({ ...principal, read });
  assert.deepEqual(calls, [
    dotPath,
    roomPath,
    historyPath,
    historyPath + '&before=m-4',
    historyPath + '&before=m-0',
  ]);
  assert.equal(result.omitted, 6, 'one count per missed or partially captured message');
  const { conversation } = result;
  assert.equal(conversation.externalId, 'dot:' + dotId);
  assert.equal(conversation.provider, 'openai');
  assert.equal(conversation.title, 'Synthetic Dot');
  assert.equal(conversation.createdAt, Date.parse(time(0)));
  assert.equal(conversation.updatedAt, Date.parse(time(9)));
  assert.deepEqual(conversation.metadata, {
    url: 'https://chatgpt.com/dots/' + dotId,
    accountId: principal.accountId,
    capturePrincipal: [principal.userId, principal.accountId],
  });
  assert.deepEqual(
    conversation.messages.map((row) => [
      row.role,
      row.content,
      row.createdAt,
      row.updatedAt,
      row.metadata.id,
    ]),
    [
      ['user', 'Visible human', Date.parse(time(1)), null, 'm-1'],
      ['assistant', '  Visible assistant 🐎\r\n', Date.parse(time(4)), Date.parse(time(5)), 'm-4'],
    ],
  );
  for (const notExported of ['hidden_input', 'Wrong sender', 'download_url', 'Removed']) {
    assert.ok(!JSON.stringify(result).includes(notExported));
  }
});

test('returns omissions without creating a record when nothing was visible', async () => {
  const { read } = fake({
    [historyPath]: { items: [message('m-1', 1, 'invisible', { is_hidden: true })] },
    [historyPath + '&before=m-1']: { items: [] },
  });
  assert.deepEqual(await fetchDotConversation({ ...principal, read }), {
    conversation: null,
    omitted: 1,
  });
});

test('a matching timestamp across pages preserves provider order', async () => {
  const { read } = fake({
    [historyPath]: { items: [message('m-2', 1, 'newer')] },
    [historyPath + '&before=m-2']: { items: [message('m-1', 1, 'older')] },
    [historyPath + '&before=m-1']: { items: [] },
  });
  const { conversation } = await fetchDotConversation({ ...principal, read });
  assert.deepEqual(
    conversation.messages.map((m) => m.metadata.id),
    ['m-1', 'm-2'],
  );
});

test('identity admission prevents path traversal, mismatched rooms, and ambiguous members', async () => {
  const denied = fake({});
  await assert.rejects(
    fetchDotConversation({ ...principal, id: '../malicious', read: denied.read }),
  );
  await assert.rejects(fetchDotConversation({ ...principal, userId: '', read: denied.read }));
  assert.deepEqual(denied.calls, []);
  for (const [details, metadata] of [
    [{ ...detail, id: 'unexpected' }, room],
    [{ ...detail, messaging_room_id: '..' }, room],
    [detail, { ...room, id: 'unexpected' }],
    [detail, { ...room, members: [...room.members, room.members[0]] }],
    [detail, { ...room, members: [{ ...room.members[0], aeon_id: true }] }],
  ]) {
    const { calls, read } = fake({}, details, metadata);
    await assert.rejects(fetchDotConversation({ ...principal, read }));
    assert.ok(!calls.some((path) => path.includes('/messages')));
  }
});

test('the roster must identify one human and the selected Dot before reading any history', async () => {
  const [human, assistant] = room.members;
  for (const members of [
    [human],
    [assistant],
    [human, { ...assistant, aeon_id: 'WrongDot~fixture' }],
    [human, assistant, { account_user_id: 'foreign', aeon_id: 'WrongDot~fixture' }],
    [human, assistant, { ...assistant, account_user_id: 'duplicate-dot' }],
    [human, assistant, { ...human, account_user_id: 'another-human' }],
  ]) {
    const { calls, read } = fake({ [historyPath]: { items: [] } }, detail, { ...room, members });
    await assert.rejects(fetchDotConversation({ ...principal, read }), /Dot room/);
    assert.deepEqual(calls, [dotPath, roomPath]);
  }
});

test('rejects a partially matched visible history instead of archiving a partial roster', async () => {
  const { read } = fake({
    [historyPath]: { items: [message('m-2', 2, 'Verified human')] },
    [historyPath + '&before=m-2']: {
      items: [message('m-1', 1, 'Visible outsider', { account_user_id: 'unmatched' })],
    },
    [historyPath + '&before=m-1']: { items: [] },
  });
  await assert.rejects(fetchDotConversation({ ...principal, read }), /Dot room roster/);
});

test('broken, overlapping, duplicate, or explicitly unfinished pages fail closed', async () => {
  for (const pages of [
    { [historyPath]: { items: [message('new', 2, 'n'), message('old', 1, 'o')] } },
    { [historyPath]: { items: Array(33).fill(message('special', 2, 'x')) } },
    {
      [historyPath]: { items: [message('m-1', 3, 'newer')] },
      [historyPath + '&before=m-1']: { items: [message('m-1', 2, 'repeated ID')] },
    },
    {
      [historyPath]: { items: [message('m-1', 3, 'newer')] },
      [historyPath + '&before=m-1']: { items: [message('m-0', 4, 'overlap')] },
    },
    {
      [historyPath]: { items: [message('m-1', 3, 'newer')] },
      [historyPath + '&before=m-1']: { items: [], has_more: true },
    },
    { [historyPath]: { items: [message('m-1', 3, 'newer', { room_id: 'another-room' })] } },
    { [historyPath]: { items: [message('m-1', 3, 'newer', { created_at: 'not-a-date' })] } },
  ]) {
    const { read } = fake(pages);
    await assert.rejects(fetchDotConversation({ ...principal, read }), /Dot/);
  }
});

test('safety cap stops a seemingly endless history without sending a partial record', async () => {
  let pages = 0;
  const read = async (path) => {
    if (path === dotPath) return detail;
    if (path === roomPath) return room;
    pages += 1;
    return {
      items: [
        message('version-' + pages, 0, 'text', {
          created_at: new Date(Date.parse(time(3)) - pages * 1000).toISOString(),
        }),
      ],
    };
  };
  await assert.rejects(fetchDotConversation({ ...principal, read }), /safety limit/);
  assert.equal(pages, 256);
});

test('rejects an oversized visible UTF-8 history rather than capturing a partial prefix', async () => {
  const { read } = fake({
    [historyPath]: { items: [message('m-1', 1, '𐍈'.repeat(2 ** 21 + 1))] },
  });
  await assert.rejects(fetchDotConversation({ ...principal, read }), { code: 'body_too_large' });
});

test('documents bounded JSON expansion and refuses invalid UTF-8 text', async () => {
  const oversized = fake({
    [historyPath]: { items: [message('m-1', 1, 'a' + '\x00'.repeat(2 ** 22))] },
    [historyPath + '&before=m-1']: { items: [] },
  });
  await assert.rejects(fetchDotConversation({ ...principal, read: oversized.read }), {
    code: 'body_too_large',
  });
  const broken = fake({
    [historyPath]: { items: [message('m-1', 1, 'bad\ud800text')] },
  });
  await assert.rejects(fetchDotConversation({ ...principal, read: broken.read }), /Dot/);
});

test('fails closed when a visible user-role history has no matching roster sender', async () => {
  const { read } = fake({
    [historyPath]: {
      items: [
        message('m-1', 1, 'Unverified sender', { account_user_id: 'unmatched' }),
        message('m-2', 2, 'Known but invisible', { visibility: 'hidden' }),
      ],
    },
    [historyPath + '&before=m-1']: { items: [] },
  });
  await assert.rejects(fetchDotConversation({ ...principal, read }), /Dot room roster/);
});

test('refuses malformed or timezone-ambiguous timestamps before capturing history', async () => {
  for (const created_at of [
    '2026-02-30T06:00:00Z',
    '2025-02-29T06:00:00-04:00',
    '2026-01-02T06:00:00',
    '2026-01-02',
    '2026-01-02T24:00:00Z',
    '1',
  ]) {
    const { read } = fake({
      [historyPath]: { items: [message('m-1', 1, 'Visible', { created_at })] },
      [historyPath + '&before=m-1']: { items: [] },
    });
    await assert.rejects(fetchDotConversation({ ...principal, read }), /timestamp/, created_at);
  }
});

test('keeps explicit offsets, valid leap days and provider precision on the same timeline', async () => {
  const instant = Date.parse('2024-02-29T11:29:59.123Z');
  const { read } = fake({
    [historyPath]: {
      items: [
        message('offset', 0, 'offset', { created_at: '2024-02-29T16:59:59.123456789+05:30' }),
        message('tuple', 0, 'tuple', {
          created_at: [Math.floor(instant / 1000), 123_456_789],
        }),
        message('numeric', 0, 'numeric', { created_at: instant }),
      ],
    },
    [historyPath + '&before=offset']: { items: [] },
  });
  const { conversation } = await fetchDotConversation({ ...principal, read });
  assert.deepEqual(
    conversation.messages.map(({ createdAt }) => createdAt),
    [instant, instant, instant],
  );
});
