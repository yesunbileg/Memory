import assert from 'node:assert/strict';
import { test } from 'node:test';
import { captureOutcome, captureProgress, statusForPairing } from '../ui.js';
import { checkConnection } from '../worker-auth.js';
import { PROVIDERS } from '../providers/index.js';
import { runtimeId, popup, providerSyncScopes } from './fixtures/worker-popup.js';

const archiveId = 'a'.repeat(32);
const settings = {
  archiveId,
  nativeHost: 'org.ai_memory.archive_' + archiveId,
  account: 'browser-local',
  providers: { chatgpt: true },
  captureTypes: { recents: true },
};
const ready = { status: 'ok', service: 'ai-memory', schema: 2, archive_instance_id: archiveId };

test('a silent check times out and a late failure is ignored', async (t) => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  let fail;
  const pending = checkConnection(settings, {
    timeoutMs: 40,
    sendNative: () =>
      new Promise((_, reject) => {
        fail = reject;
      }),
  });
  await Promise.resolve();
  t.mock.timers.tick(40);
  assert.equal((await pending).code, 'connection_timeout');
  fail(new Error('late native response'));
});

test('Stop abandons only the pending read, and a lost write receipt stays unconfirmed', async () => {
  let storage = {},
    listener,
    alarmListener,
    checks = 0,
    failures = 0,
    reads = 0,
    writes = 0,
    finishOldCheck,
    failWrite;
  let loseReceipt = true;
  globalThis.chrome = {
    storage: {
      local: {
        get: async (key) =>
          structuredClone({
            [key]: { settings, providerSyncScopes, ...storage }[key],
          }),
        set: async (data) => Object.assign(storage, structuredClone(data)),
      },
    },
    runtime: {
      id: runtimeId,
      sendNativeMessage: async (_, request) => {
        if (request.op === 'check') {
          if (++checks === 1)
            return new Promise((done) => {
              finishOldCheck = done;
            });
          return ready;
        }
        ++writes;
        if (loseReceipt)
          return new Promise((_, reject) => {
            failWrite = reject;
          });
        return { conversations: 1, created: 0, updated: 0, unchanged: 1, capture_conflicts: 1 };
      },
      onInstalled: { addListener() {} },
      onStartup: { addListener() {} },
      onMessage: {
        addListener(fn) {
          listener = fn;
        },
      },
    },
    alarms: {
      get: async () => null,
      create: async () => {},
      clear: async () => {},
      onAlarm: {
        addListener(fn) {
          alarmListener = fn;
        },
      },
    },
    action: {
      setBadgeBackgroundColor: async () => {},
      setBadgeText: async ({ text }) => {
        if (text === '!') failures++;
      },
    },
  };
  PROVIDERS.chatgpt.sync = async ({ push }) => {
    ++reads;
    await push('chatgpt-web', 'chatgpt-web', [{ externalId: 'synthetic' }]);
    return { state: { watermark: 123 }, conversations: 1 };
  };
  await import('../background.js?native-sync-lifecycle');
  const send = (type) =>
    new Promise((resolve) => listener({ type, provider: 'chatgpt' }, popup, resolve));
  const until = async (condition) => {
    for (let i = 0; i < 200 && !condition(); i++) await new Promise((done) => setTimeout(done, 1));
    assert.ok(condition(), 'worker did not reach expected state');
  };
  const entry = () => storage.status?.chatgpt;
  const visible = () => statusForPairing(storage.status, settings);

  const first = send('syncProvider');
  await until(() => finishOldCheck && entry()?.connection?.running);
  assert.match(captureProgress(visible(), settings.providers).text, /Connecting/);
  assert.equal(reads, 0);
  assert.equal((await send('syncProvider')).code, 'already_syncing');
  assert.equal((await send('stopSync')).ok, true);
  assert.equal((await first).code, 'sync_stopped');
  assert.equal(visible().chatgpt.lastErrorCode, 'sync_stopped');

  assert.equal((await send('syncProvider')).ok, true);
  await until(() => failWrite && entry()?.writePending);
  finishOldCheck(ready);
  assert.equal(reads, 1, 'the detached native reply did not restart old work');
  assert.equal((await send('stopSync')).ok, true);
  assert.equal(entry().running, true, 'a sent write is still awaiting its receipt');
  assert.equal(entry().stopRequested, true);
  failWrite(new Error('lost response after dispatch'));
  await until(() => entry()?.lastErrorCode === 'write_unconfirmed');
  assert.equal(entry().running, false);
  assert.equal(entry().nextRetryMs, null);
  assert.deepEqual(entry().state, {});
  assert.match(captureOutcome(visible(), settings.providers).actions, /did not confirm/);
  const previousFailures = failures;
  alarmListener({ name: 'hstry-sync' });
  await until(() => checks === 3 && failures > previousFailures);
  assert.equal(reads, 1, 'an automatic run does not retry an uncertain write');

  loseReceipt = false;
  assert.equal((await send('syncProvider')).ok, true);
  await until(() => entry()?.running === false && entry().progress.captureConflicts === 1);
  assert.equal(writes, 2);
  assert.deepEqual(entry().state, { watermark: 123 });
  assert.match(captureOutcome(visible(), settings.providers).actions, /Review alternate versions/);

  Object.assign(entry(), { running: true, stopRequested: true, writePending: true });
  await import('../background.js?restart-with-unconfirmed-write');
  await until(() => entry()?.lastErrorCode === 'write_unconfirmed');
  assert.equal(entry().running, false);
  assert.equal(entry().continuationPending, false);
  assert.equal(writes, 2, 'worker restart does not silently replay a pending write');
});
