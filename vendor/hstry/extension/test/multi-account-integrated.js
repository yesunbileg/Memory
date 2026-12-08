import assert from 'node:assert/strict';
import test from 'node:test';
import { PROVIDERS } from '../providers/index.js';
import { syncTabScopes } from '../providers/tab-scopes.js';

const when = 1700000000;
const iso = new Date(when * 1000).toISOString();
const chat = '1'.repeat(32);
const other = '2'.repeat(32);
const entry = (principalId) => ({ principalId, projectIds: [], conversationIds: [chat] });
const reply = (url, value, status = 200) => ({
  status,
  url: String(url),
  body: JSON.stringify(value),
});
const rpc = (id, data) => ")]}'\n" + JSON.stringify([['wrb.fr', id, JSON.stringify(data)]]);

for (const name of ['chatgpt', 'claude', 'gemini']) {
  test(`${name}: real provider scopes keep shared chat IDs isolated and a closed tab retryable`, async (t) => {
    const provider = PROVIDERS[name];
    const accounts = new Map([
      [1, { user: 'synthetic-one', scope: 'workspace-one', gaia: '100000000000000000001' }],
      [2, { user: 'synthetic-two', scope: 'workspace-two', gaia: '100000000000000000002' }],
    ]);
    const tabs = [...accounts.keys()].map((tabId) => ({
      tabId,
      documentId: `fixture-doc-${tabId}`,
      slot: String(tabId),
    }));
    const details = [];
    const exported = [];
    const oldChrome = globalThis.chrome;
    t.after(() => {
      globalThis.chrome = oldChrome;
    });
    let open = new Set([1, 2]);
    const json = (path, account, url) => {
      const root = `/api/organizations/${account.scope}`;
      if (path === '/api/account')
        return { uuid: account.user, memberships: [{ organization: { uuid: account.scope } }] };
      if (path === '/api/organizations') return [{ uuid: account.scope, name: account.scope }];
      if (path === root + '/projects') return [];
      if (path === root + '/chat_conversations_v2')
        return [chat, other].map((uuid) => ({
          uuid,
          name: 'Synthetic',
          updated_at: iso,
          project_uuid: null,
        }));
      assert.equal(path, root + '/chat_conversations/' + chat, String(url));
      details.push(account.user);
      return {
        uuid: chat,
        name: 'Synthetic shared ID',
        created_at: iso,
        updated_at: iso,
        chat_messages: [{ sender: 'human', text: account.user, created_at: iso }],
      };
    };
    t.mock.method(globalThis, 'fetch', async (input, init = {}) => {
      assert.equal(name, 'chatgpt', 'tab-scoped Claude/Gemini must never use default fetch');
      const url = new URL(input);
      assert.equal(url.host, 'chatgpt.com');
      assert.equal(init.credentials, 'omit', 'use the verified tab token, not default cookies');
      const key = Number(init.headers.Authorization.replace('Bearer synthetic-tab-', ''));
      const account = accounts.get(key);
      assert.ok(account && open.has(key));
      if (url.pathname.includes('/accounts/check/'))
        return Response.json({
          accounts: { one: { account: { account_id: account.scope, name: account.scope } } },
        });
      assert.equal(init.headers['chatgpt-account-id'], account.scope);
      if (url.pathname.endsWith('/snorlax/sidebar')) return Response.json({ items: [] });
      if (url.pathname === '/backend-api/conversations')
        return Response.json({
          items: [chat, other].map((id) => ({ id, title: 'Synthetic', update_time: when })),
          total: 2,
        });
      assert.equal(url.pathname, '/backend-api/conversation/' + chat);
      details.push(account.user);
      return Response.json({
        id: chat,
        update_time: when,
        current_node: 'm',
        mapping: {
          m: {
            id: 'm',
            message: {
              author: { role: 'user' },
              content: { content_type: 'text', parts: [account.user] },
            },
          },
        },
      });
    });
    globalThis.chrome = {
      tabs: {
        async sendMessage(tabId, packet, target) {
          if (!open.has(tabId)) throw Error('Fixture tab gone');
          const account = accounts.get(tabId);
          assert.equal(target.frameId, 0);
          assert.equal(target.documentId, `fixture-doc-${tabId}`);
          if (name === 'chatgpt') {
            assert.equal(packet.type, 'GET_CHATGPT_TAB_SESSION');
            return {
              user: { id: account.user },
              account: { id: account.scope },
              accessToken: `synthetic-tab-${tabId}`,
            };
          }
          assert.equal(packet.type, 'FETCH_PROVIDER_TAB');
          const url = new URL(packet.url);
          if (name === 'claude') return reply(url, json(url.pathname, account, url));
          assert.ok(url.pathname.startsWith(`/u/${tabId}/`));
          if (packet.method === 'GET')
            return {
              status: 200,
              url: url.href,
              body:
                '<script>' +
                JSON.stringify({
                  SNlM0e: `synthetic-at-${tabId}`,
                  FdrFJe: `synthetic-sid-${tabId}`,
                  S06Grb: account.gaia,
                  W3Yyqf: account.gaia,
                }) +
                '</script>',
            };
          const rpcId = url.searchParams.get('rpcids');
          const body = new URLSearchParams(packet.body);
          assert.equal(body.get('at'), `synthetic-at-${tabId}`);
          if (rpcId === 'MaZiqc')
            return {
              status: 200,
              url: url.href,
              body: rpc(rpcId, [
                null,
                null,
                [chat, other].map((id) => [`c_${id}`, 'Synthetic', null, null, null, [when, 0]]),
              ]),
            };
          assert.equal(rpcId, 'hNvQHb');
          const args = JSON.parse(JSON.parse(body.get('f.req'))[0][0][1]);
          assert.equal(args[0], 'c_' + chat);
          details.push(account.user);
          return {
            status: 200,
            url: url.href,
            body: rpc(rpcId, [[['turn', null, [[account.user]], null]], null]),
          };
        },
      },
    };
    const ids = (await Promise.all(tabs.map((tab) => provider.principalIds(tab)))).flat();
    assert.equal(new Set(ids).size, 2);
    async function collect(state, continuing, contexts) {
      const progress = [];
      const outcome = await syncTabScopes(provider, contexts, {
        selectedScope: { entries: ids.map(entry) },
        state,
        continuing,
        guard: async () => {},
        report: async (event) => progress.push(event),
        checkpoint: async () => {},
        push: async (_source, _adapter, rows) => {
          exported.push(...rows);
          return rows.length;
        },
      });
      return { ...outcome, final: progress.at(-1) };
    }
    open = new Set([1]);
    const partial = await collect({}, false, [tabs[0]]);
    assert.deepEqual(details, ['synthetic-one'], JSON.stringify(partial));
    assert.equal(partial.hasMore, false, 'an absent account should not spin a continuation');
    assert.equal(partial.final.accountsUnavailable, 1);
    assert.deepEqual(partial.final.scopeResults, [
      { principalId: ids[0], state: 'checked' },
      { principalId: ids[1], state: 'unavailable' },
    ]);
    assert.match(partial.selectionWarning, /signed-in tab/);
    open = new Set([1, 2]);
    let resumed = await collect(partial.state, false, tabs);
    for (let i = 0; resumed.hasMore && i < 4; i++)
      resumed = await collect(resumed.state, true, tabs);
    assert.equal(resumed.hasMore, false);
    assert.equal(resumed.final.accountsUnavailable, 0);
    assert.equal(resumed.final.accountsChecked, 2);
    assert.deepEqual(
      resumed.final.scopeResults,
      ids.map((principalId) => ({ principalId, state: 'checked' })),
    );
    assert.deepEqual(new Set(details), new Set(['synthetic-one', 'synthetic-two']));
    assert.equal(exported.length, 2, 'retry must only import the newly available account');
    for (const record of exported) {
      assert.equal(record.externalId, chat);
      const text = record.messages[0].content;
      const i = ['synthetic-one', 'synthetic-two'].indexOf(text);
      assert.notEqual(i, -1);
      const identity = record.metadata.capturePrincipal
        ? JSON.stringify(record.metadata.capturePrincipal)
        : record.metadata.accountId;
      assert.equal(identity, ids[i]);
    }
    assert.doesNotMatch(
      JSON.stringify(resumed.state),
      /synthetic-tab-|synthetic-at-|synthetic-sid-|fixture-doc/,
    );
  });
}
