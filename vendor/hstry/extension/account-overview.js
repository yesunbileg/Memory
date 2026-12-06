import { hasScopeItems, scopeFor, validOwner } from './popup-scope.js';

const providers = new Set(['chatgpt', 'claude', 'gemini']);
const nativeId = /^[A-Za-z0-9_-]{1,256}$/;
const geminiAccount = /^gemini-account-[a-f0-9]{64}$/;
const geminiSession = /^gemini-session-[a-f0-9]{64}$/;
const order = (a, b) => (a < b ? -1 : a > b ? 1 : 0);
const results = new Map([
  ['checked', 'Checked in last sync'],
  ['unavailable', 'Signed-in tab unavailable in last sync'],
  ['pending', 'Not yet checked in this sync'],
  ['attention', 'Needs review from last sync'],
]);

function identity(provider, id) {
  if (provider === 'gemini') {
    if (geminiAccount.test(id)) return ['account', id];
    if (geminiSession.test(id)) return ['session', id];
  } else {
    try {
      const pair = JSON.parse(id);
      if (
        Array.isArray(pair) &&
        pair.length === 2 &&
        pair.every((part) => typeof part === 'string' && nativeId.test(part)) &&
        JSON.stringify(pair) === id
      ) {
        // Both adapters bind a person AND a workspace. Account headings
        // group those scopes, but routing/results always use the full ID.
        return ['account', pair[0]];
      }
    } catch {
      // Old or unknown identities can still be described without guessing
      // that they belong to a particular account.
    }
  }
  return ['unknown', id];
}

function safeTitle(title) {
  if (typeof title !== 'string') return null;
  const trimmed = title.trim();
  return trimmed.length > 0 &&
    trimmed.length <= 96 &&
    !/[\p{Cc}\u061c\u200e\u200f\u202a-\u202e\u2066-\u2069]/u.test(trimmed)
    ? trimmed
    : null;
}

function exactRows(items, read) {
  const map = new Map();
  if (!Array.isArray(items) || items.length > 128) return map;
  for (const item of items) {
    if (!validOwner(item?.principalId)) continue;
    const id = item.principalId;
    // Duplicate evidence is ambiguous, even when both copies agree.
    map.set(id, map.has(id) ? null : read(item));
  }
  return map;
}

// scope is the saved list; catalog is an optional, already-verified discovery
// from this provider. Passive renders must not fetch a catalog to invent names.
// run must already have been restricted to the current archive connection.
// All outputs are display values: no raw provider principal or workspace IDs.
export function accountPlan(provider, scope, run, catalog) {
  const scopes = providers.has(provider)
    ? scopeFor(provider, { [provider]: scope }).scope.entries
    : [];
  const descriptions = providers.has(provider)
    ? exactRows(catalog, ({ title }) => ({ title: safeTitle(title) }))
    : new Map();
  const progress = run?.progress;
  const states = exactRows(progress?.scopeResults, ({ state }) =>
    results.has(state) ? state : null,
  );
  const entries = new Map(scopes.map((entry) => [entry.principalId, entry]));
  for (const [id, entry] of descriptions) {
    // A verified discovery can display an ordinal even if its title is
    // unavailable, but duplicate catalog rows don't add account evidence.
    if (entry && !entries.has(id))
      entries.set(id, { principalId: id, conversationIds: [], projectIds: [] });
  }

  const byIdentity = new Map();
  let scopeCount = 0;
  for (const [id, entry] of [...entries].sort(([a], [b]) => order(a, b))) {
    const [kind, key] = identity(provider, id);
    const groupingKey = JSON.stringify([kind, key]);
    let group = byIdentity.get(groupingKey);
    if (!group) {
      group = { kind, items: [], selected: false };
      byIdentity.set(groupingKey, group);
    }
    const selected = hasScopeItems(entry);
    const state = selected ? states.get(id) || 'unknown' : 'unknown';
    scopeCount += Number(selected);
    group.selected ||= selected;
    group.items.push({
      label: descriptions.get(id)?.title ?? null,
      chats: entry.conversationIds.length,
      projects: entry.projectIds.length,
      recents: entry.includeRecents === true,
      selected,
      state,
      result: results.get(state) ?? null,
    });
  }

  const counters = { account: 0, session: 0, unknown: 0 };
  let selectedAccountCount = 0;
  let selectedUnverifiedCount = 0;
  const groups = [];
  for (const { kind, selected, items } of byIdentity.values()) {
    const number = ++counters[kind];
    const noun = { account: 'Account', session: 'Session', unknown: 'Saved scope' }[kind];
    const label = `${noun} ${number}`;
    if (kind === 'account') selectedAccountCount += Number(selected);
    else selectedUnverifiedCount += Number(selected);
    groups.push({
      label,
      selected,
      items: items.map((item, i) => ({
        ...item,
        label:
          item.label ||
          (kind === 'account' && provider !== 'gemini' ? `Workspace ${i + 1}` : label),
      })),
    });
  }
  const unavailable = progress?.accountsUnavailable;
  return {
    accountCount: counters.account,
    selectedAccountCount,
    unverifiedCount: counters.session + counters.unknown,
    selectedUnverifiedCount,
    scopeCount,
    groups,
    unavailableCount: Number.isSafeInteger(unavailable) && unavailable >= 0 ? unavailable : null,
  };
}
