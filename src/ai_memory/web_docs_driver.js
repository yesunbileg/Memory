// Run in an authenticated headless Brave worker. Keep private save URLs in this session.
const origin = "https://docs.google.com";
const authuser = state.memoryGoogleAuthuser ?? 0;

function editorUrl(path) {
  const url = new URL(path, origin);
  url.searchParams.set("authuser", String(authuser));
  return url;
}
const cache = (state.memoryWebDocs ??= {});
const creations = (state.memoryWebDocsCreations ??= Object.create(null));
let saveStarted = false;

async function newDocumentPage() {
  const page = await context.newPage();
  // The opt-in audit observes only pages this driver creates in its own session.
  await state.memoryDocsAudit?.watch(page);
  return page;
}

function documentId(url) {
  const parsed = new URL(url);
  return parsed.origin === origin && parsed.pathname.match(/^\/document\/(?:u\/\d+\/)?d\/([\w-]+)\/edit$/)?.[1];
}

function requiresSignIn(page, response) {
  const current = new URL(page.url());
  return response?.status() === 401 || current.hostname === "accounts.google.com"
    || /signin|servicelogin/i.test(current.pathname);
}

function verifyEditorAccess(page, response) {
  if (requiresSignIn(page, response)) {
    throw Object.assign(Error("Google sign-in required"), { name: "DocsAuthRequired" });
  }
}

async function closeDocument(id) {
  const item = cache[id];
  delete cache[id];
  if (item && !item.page.isClosed()) await item.page.close();
}

async function releaseIdlePages() {
  // An ambiguous write can only be retried against its original editor session.
  for (const [id, item] of Object.entries(cache)) {
    if (!item.pending || item.page.isClosed()) await closeDocument(id);
  }
  const exportPage = state.memoryDocsExportPage;
  delete state.memoryDocsExportPage;
  if (exportPage && !exportPage.isClosed()) await exportPage.close();
  return {status: "released", pending: Object.keys(cache).length};
}

async function loadDocument(id, includeText = false, editing = true) {
  try {
    return await loadDocumentModel(id, includeText, editing);
  } catch (error) {
    if (error?.name !== "TimeoutError") throw error;
    // A cold editor load may miss the first bootstrap without writing anything.
    return loadDocumentModel(id, includeText, editing);
  }
}

async function loadDocumentModel(id, includeText, editing) {
  const page = await newDocumentPage();
  try {
    await page.addInitScript(() => {
      let chunk;
      Object.defineProperty(window, "DOCS_modelChunk", {
        configurable: true,
        get: () => chunk,
        set(value) {
          chunk = value;
          if (Number.isSafeInteger(value?.revision)) {
            (window.__aiMemoryDocsChunks ??= []).push(value);
          }
        },
      });
    });
    const bootstrap = editing && page.waitForRequest(request => {
      const url = new URL(request.url());
      return url.origin === origin && url.pathname === `/document/d/${id}/docos/p/uc`
        && url.searchParams.get("id") === id && url.searchParams.has("sid")
        && url.searchParams.has("token");
    }, {timeout: 24000});
    const navigation = page.goto(editorUrl(`/document/d/${id}/edit`).toString(), {waitUntil: "commit"})
      .then(response => verifyEditorAccess(page, response));
    const [request] = await Promise.all([bootstrap, navigation]);
    await page.waitForLoadState("domcontentloaded");
    if (editing) await page.locator(".docs-title-input").waitFor({timeout: 24000});
    const model = await page.evaluate(async includeText => {
      const chunks = window.__aiMemoryDocsChunks ?? [];
      const revision = Math.max(...chunks.map(chunk => chunk.revision));
      if (!Number.isSafeInteger(revision)) throw Error("Document model revision unavailable");
      const inserts = new Map();
      function collect(commands) {
        for (const command of commands) {
          if (command?.ty === "mlti") collect(command.mts);
          if (command?.ty === "ds") throw Error("Unexpected deletion in document snapshot");
          if (command?.ty !== "is") continue;
          const previous = inserts.get(command.ibi);
          if (previous !== undefined && previous !== command.s) throw Error("Conflicting snapshot chunks");
          inserts.set(command.ibi, command.s);
        }
      }
      for (const chunk of chunks) {
        if (chunk.revision !== revision) continue;
        for (const part of chunk.parts ?? []) collect(part.commands ?? []);
      }
      let next = 1;
      const text = [];
      for (const [offset, value] of [...inserts].sort((a, b) => a[0] - b[0])) {
        if (offset !== next || typeof value !== "string") throw Error("Incomplete document model");
        text.push(value);
        next += value.length;
      }
      const content = text.join("");
      const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(content));
      const hash = Array.from(new Uint8Array(digest), byte => byte.toString(16).padStart(2, "0")).join("");
      return includeText ? {revision, hash, content} : {revision, hash};
    }, includeText);
    if (!editing) return {page, revision: model.revision, knownHash: model.hash};
    const url = new URL(request.url());
    url.pathname = `/document/d/${id}/save`;
    url.searchParams.delete("reqid");
    return {page, url: String(url), revision: model.revision, knownHash: model.hash,
      content: model.content, requestId: 0};
  } catch (error) {
    if (!page.isClosed()) await page.close();
    throw error;
  }
}

async function openDocument(id) {
  if (cache[id] && !cache[id].page.isClosed()) return cache[id];
  const idle = Object.keys(cache).filter(key => key !== id && !cache[key].pending);
  while (idle.length > 1) await closeDocument(idle.shift());
  return (cache[id] = await loadDocument(id));
}

async function currentModel(id) {
  const item = await loadDocument(id, false, false);
  try {
    return {hash: item.knownHash, revision: item.revision};
  } finally {
    await item.page.close();
  }
}

async function exportPage() {
  let page = state.memoryDocsExportPage;
  if (!page || page.isClosed()) {
    page = await newDocumentPage();
    try {
      const response = await page.goto(origin + "/robots.txt", {timeout: 12000});
      if (!response?.ok() || new URL(page.url()).origin !== origin) {
        throw Error("Docs origin unavailable");
      }
      state.memoryDocsExportPage = page;
    } catch (error) {
      await page.close();
      throw error;
    }
  }
  return page;
}

async function exportMatches(page, {id, known}) {
  try {
    const hash = await page.evaluate(async ({id, authuser}) => {
      const route = new URL("/document/d/" + id + "/export", location.origin);
      route.searchParams.set("format", "txt");
      route.searchParams.set("authuser", String(authuser));
      const response = await fetch(route, {
        cache: "no-store", signal: AbortSignal.timeout(10000),
      });
      if (!response.ok || !response.headers.get("content-type")?.startsWith("text/plain")) {
        return null;
      }
      if (!response.body) return null;
      // Managed parts are at most one million UTF-16 units. Four MiB
      // accommodates their UTF-8 and CRLF representation, while bounding
      // memory even when several responses omit Content-Length.
      const limit = 4 * 1024 * 1024;
      const reader = response.body.getReader();
      let bytes = new Uint8Array(4096);
      let length = 0;
      let finished = false;
      try {
        for (;;) {
          const {done, value} = await reader.read();
          if (done) {
            finished = true;
            break;
          }
          const nextLength = length + value.byteLength;
          if (nextLength > limit) return null;
          if (nextLength > bytes.length) {
            const next = new Uint8Array(Math.min(limit, Math.max(nextLength, bytes.length * 2)));
            next.set(bytes.subarray(0, length));
            bytes = next;
          }
          bytes.set(value, length);
          length = nextLength;
        }
      } finally {
        if (!finished) await reader.cancel().catch(() => {});
        reader.releaseLock();
      }
      const text = new TextDecoder("utf-8", {fatal: true})
        .decode(bytes.subarray(0, length)).replaceAll("\r\n", "\n");
      const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(text));
      return Array.from(new Uint8Array(digest), byte => byte.toString(16).padStart(2, "0")).join("");
    }, {id, authuser});
    return hash === known;
  } catch {
    return false;
  }
}

async function inspectMany(entries) {
  if (!Array.isArray(entries) || entries.length < 1 || entries.length > 4
      || entries.some(entry => typeof entry?.id !== "string" || !/^[\w-]{20,150}$/.test(entry.id)
          || typeof entry.known !== "string" || !/^[a-f0-9]{64}$/.test(entry.known))) {
    throw Error("Invalid document proof batch");
  }
  const page = await exportPage();
  const matches = await Promise.all(entries.map(entry => exportMatches(page, entry)));
  return {status: "inspected", matches};
}

async function inspectDocument(id, known) {
  // A matching plain-text export skips editor startup. A mismatching or
  // unavailable export is never evidence of drift; use the actual editor.
  try {
    if (await exportMatches(await exportPage(), {id, known})) {
      return {status: "ready", hash: known};
    }
  } catch {
    // Fall back to the editor when the export page could not be opened.
  }
  return inspectEditor(id, known);
}

async function inspectEditor(id, known) {
  const {hash} = await currentModel(id);
  return {status: hash === known ? "ready" : "changed", hash};
}

async function readRepairBase(id) {
  await closeDocument(id);
  const item = await loadDocument(id, true);
  try {
    // The private file stays inside this invocation's 0700 temporary directory.
    // Keep manual text out of the worker output and archive journal.
    require("node:fs").writeFileSync(input.output, item.content, {mode: 0o600, flag: "wx"});
    delete item.content;
    cache[id] = item;
    return {hash: item.knownHash, revision: item.revision};
  } catch (error) {
    await item.page.close();
    throw error;
  }
}

async function createDocument(title) {
  if (creations[title]) return {id: creations[title]};
  const page = await newDocumentPage();
  try {
    await page.goto(`${origin}/document/u/${authuser}/create`, {waitUntil: "commit", timeout: 18000});
    await page.waitForURL(url => Boolean(documentId(url)), {waitUntil: "commit", timeout: 22000});
    const id = documentId(page.url());
    if (!id) throw Error("Google Docs did not return a document ID");
    creations[title] = id;
    return {id};
  } finally {
    if (!page.isClosed()) await page.close();
  }
}

async function readDocumentTitle(page, id) {
  const url = editorUrl(`/document/d/${id}/edit`);
  // Fetch a new editor document instead of reading the title the previous page set locally.
  url.searchParams.set("memory_title_check", String(Date.now()));
  const response = await page.goto(url.toString(), {waitUntil: "commit", timeout: 14000});
  if (!response?.ok() || documentId(page.url()) !== id) throw Error("Document unavailable");
  await page.locator("title").waitFor({state: "attached", timeout: 6000});
  return page.title();
}

async function confirmDocumentTitle(id, title) {
  const page = await newDocumentPage();
  const matches = actual => {
    const suffix = actual.lastIndexOf(" - ");
    return actual === title || (suffix >= 0 && actual.slice(0, suffix) === title);
  };
  try {
    if (!matches(await readDocumentTitle(page, id))) {
      const name = page.locator(".docs-title-input");
      await name.click({timeout: 8000});
      // The window title and the general save badge can change before the rename commits.
      const titleForms = [title, encodeURIComponent(title), title.replaceAll(" ", "+")];
      const saved = page.waitForResponse(response => {
        const url = new URL(response.url());
        const request = response.request();
        return url.origin === origin && url.pathname === `/document/d/${id}/chrome`
          && request.method() === "POST"
          && titleForms.some(form => request.postData()?.includes(form));
      }, {timeout: 13000}).catch(() => null);
      await name.fill(title, {timeout: 4000});
      await name.press("Enter", {timeout: 3000});
      const response = await saved;
      if (response) await response.finished();
      if (!matches(await readDocumentTitle(page, id))) {
        // After an acknowledged rename, Drive metadata can take a moment to catch up.
        if (!response?.ok() || !matches(await readDocumentTitle(page, id))) {
          return {status: "title_unconfirmed"};
        }
      }
    }
    for (const [creationTitle, createdId] of Object.entries(creations)) {
      if (createdId === id) delete creations[creationTitle];
    }
    return {status: "named"};
  } finally {
    if (!page.isClosed()) await page.close();
  }
}

async function findDocument(title) {
  if (creations[title]) return {ids: [creations[title]]};
  const page = await newDocumentPage();
  try {
    const url = new URL(`https://drive.google.com/drive/u/${authuser}/search`);
    url.searchParams.set("q", 'title:"' + title.replaceAll('"', ' ') + '"');
    await page.goto(url.toString(), {waitUntil: "commit"});
    // The search box also echoes the query. Only a Drive file tile/row owns a file ID.
    const matches = page.locator("[data-id]").getByText(title, {exact: true});
    await matches.first().waitFor({state: "attached", timeout: 22000});
    const ids = await matches.evaluateAll(elements => Array.from(new Set(elements.map(element =>
      element.closest("[data-id]")?.getAttribute("data-id")
    ).filter(id => typeof id === "string" && /^[\w-]{20,150}$/.test(id)))));
    return {ids};
  } finally {
    if (!page.isClosed()) await page.close();
  }
}

async function send(item, input) {
  if (item.pending && item.pending.transaction !== input.transaction) return {status: "uncertain"};
  // The editor endpoint can transform and commit stale writes before returning
  // an ambiguous acknowledgement. A cached hash is not evidence of the current
  // server revision. Check a newly opened model before sending any packet.
  // This reduces the conflict window; it is not an atomic server-side CAS.
  const actual = await currentModel(input.id);
  if (actual.hash === input.after && (input.recover || item.knownHash !== input.before)) {
    await closeDocument(input.id);
    return {status: "committed", bytes: 0};
  }
  if (actual.hash !== input.before || actual.revision !== item.revision) return {status: "conflict"};
  item.knownHash = actual.hash;
  if (input.recover) return {status: "uncertain"};
  const pending = (item.pending ??= {
    transaction: input.transaction,
    body: new URLSearchParams({
      rev: String(item.revision),
      bundles: JSON.stringify([{
        commands: input.commands,
        sid: new URL(item.url).searchParams.get("sid"),
        reqId: item.requestId,
      }]),
    }).toString(),
  });
  saveStarted = true;
  const ack = await item.page.evaluate(async ({address, body}) => {
    let signal, response, raw;
    try {
      signal = AbortSignal.timeout(20000);
      response = await fetch(address, {
        method: "POST", credentials: "same-origin", signal,
        headers: {"content-type": "application/x-www-form-urlencoded;charset=UTF-8"}, body,
      });
      if (!response.ok) return {diagnostic: "save_http_failure"};
      raw = (await response.text()).replace(/^\)\]\}'\n?/, "");
    } catch (error) {
      const timedOut = signal?.aborted && signal.reason?.name === "TimeoutError";
      return {diagnostic: timedOut ? "save_timeout" : "save_connection_failed"};
    }
    let json;
    try {
      json = JSON.parse(raw);
    } catch {
      return {diagnostic: "save_response_invalid_json"};
    }
    if (!json || typeof json !== "object" || Array.isArray(json)) {
      return {diagnostic: "save_ack_invalid"};
    }
    const ranges = json.revisionRanges;
    return {http: response.status, metadata: {
      needsTransformOnClient: json.metadata?.needsTransformOnClient,
      serverRevision: json.metadata?.serverRevision,
    }, revisionRanges: Array.isArray(ranges) && ranges.every(range =>
      Array.isArray(range) && range.length === 2 && range.every(Number.isSafeInteger)
    ) ? ranges : null};
  }, {address: item.url, body: pending.body});
  if (ack.diagnostic) return {status: "uncertain", diagnostic: ack.diagnostic};
  const previous = item.revision;
  const next = previous + 1;
  const range = ack.revisionRanges?.[0];
  if (ack.metadata?.needsTransformOnClient === false && ack.metadata.serverRevision === previous
      && ack.revisionRanges?.length === 1 && range?.[0] === next && range?.[1] === next) {
    item.revision = next;
    item.requestId++;
    item.knownHash = input.after;
    item.pending = null;
  }
  return {status: "submitted", previous, ack, bytes: Buffer.byteLength(pending.body)};
}

async function checkAccess() {
  const page = await newDocumentPage();
  try {
    const response = await page.goto(`${origin}/document/u/${authuser}/`, {
      waitUntil: "domcontentloaded", timeout: 20000,
    });
    const current = new URL(page.url());
    if (requiresSignIn(page, response)) return {status: "auth_required"};
    const accountPath = `/document/u/${authuser}`;
    if (current.origin !== origin || !response || response.status() >= 400
      || (current.pathname !== accountPath && !current.pathname.startsWith(accountPath + "/"))) {
      return {status: "unavailable"};
    }
    return {status: "ready"};
  } finally {
    if (!page.isClosed()) await page.close();
  }
}

async function execute() {
  if (input.action === "ping") return checkAccess();
  if (input.action === "release") return releaseIdlePages();
  if (input.action === "create") return createDocument(input.title);
  if (input.action === "find") return findDocument(input.title);
  if (input.action === "inspect_many") return inspectMany(input.entries);
  if (!/^[\w-]{20,150}$/.test(input.id)) throw Error("Invalid document identifier");
  if (input.action === "title") return confirmDocumentTitle(input.id, input.title);
  if (input.action === "close") return closeDocument(input.id);
  if (input.action === "check") return currentModel(input.id);
  if (input.action === "inspect") return inspectDocument(input.id, input.known);
  if (input.action === "inspect_editor") return inspectEditor(input.id, input.known);
  if (input.action === "read_repair_base") return readRepairBase(input.id);
  const item = await openDocument(input.id);
  if (input.action === "prepare") {
    return {status: item.knownHash === input.known ? "ready" : "conflict"};
  }
  if (input.action === "write") return send(item, input);
  throw Error("Unknown Google Docs action");
}

try {
  const output = await execute();
  console.log("AI_MEMORY_DOCS_RESULT=" + JSON.stringify(output ?? {}));
} catch (error) {
  const status = error?.name === "DocsAuthRequired" && !saveStarted ? "auth_required"
    : input.action === "write" ? (saveStarted ? "uncertain" : "not_sent")
    : input.action === "title" ? "title_unconfirmed" : "unavailable";
  const diagnostic = input.action === "write"
    ? saveStarted ? "save_bridge_failed" : "preflight_failed"
    : undefined;
  console.log("AI_MEMORY_DOCS_RESULT=" + JSON.stringify({status, diagnostic}));
}
