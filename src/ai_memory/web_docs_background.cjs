const fs = require("node:fs");
const readline = require("node:readline");
const vm = require("node:vm");

const [playwright, brave, storage, channel] = process.argv.slice(2);
const correlated = channel === "--correlated-v1";
const resultPrefix = "AI_MEMORY_DOCS_RESULT=";

function operation(line) {
  if (!correlated) return {path: line};
  const frame = JSON.parse(line);
  if (!frame || typeof frame !== "object" || Array.isArray(frame)
      || Object.keys(frame).length !== 2 || typeof frame.id !== "string"
      || !/^[0-9a-f]{48}$/.test(frame.id)
      || typeof frame.path !== "string" || !frame.path.startsWith("/")) {
    throw Error("Invalid local worker request");
  }
  return frame;
}

async function run() {
  let cookies, authuser;
  try {
    const saved = JSON.parse(fs.readFileSync(storage, "utf8"));
    cookies = saved.cookies;
    // notebooklm-py persists the selected account alongside Playwright cookies.
    const accountSlot = saved.notebooklm?.account?.authuser;
    if (accountSlot != null && (!Number.isSafeInteger(accountSlot) || accountSlot < 0)) throw Error();
    authuser = accountSlot ?? 0;
    if (!Array.isArray(cookies) || !cookies.length) throw Error();
    // The saved cookie export can label non-Secure cookies SameSite=None.
    // Chromium rejects that combination. Lax retains same-site editor access.
    for (const cookie of cookies) {
      if (cookie.secure === false && cookie.sameSite === "None") cookie.sameSite = "Lax";
    }
  } catch {
    process.stdout.write("auth_required\n");
    return;
  }

  const { chromium } = require(playwright);
  const browser = await chromium.launch({ executablePath: brave, headless: true });
  const input = readline.createInterface({ input: process.stdin, terminal: false });
  try {
    const context = await browser.newContext({ storageState: { cookies, origins: [] } });
    const state = Object.create(null);
    state.memoryGoogleAuthuser = authuser;
    process.stdout.write(correlated ? "ready-correlated-v1\n" : "ready\n");
    for await (const line of input) {
      const {id, path} = operation(line);
      let output;
      try {
        const log = (line) => {
          if (typeof line === "string" && line.startsWith(resultPrefix)) output = line;
        };
        const code = fs.readFileSync(path, "utf8");
        await new vm.Script("(async () => {\n" + code + "\n})()").runInNewContext({
          context,
          state,
          console: { log },
          Buffer,
          URL,
          URLSearchParams,
          require,
        });
      } catch {
        output = undefined;
      }
      if (!correlated) {
        process.stdout.write((output ?? resultPrefix + "{}") + "\n");
      } else {
        const result = output === undefined ? {} : JSON.parse(output.slice(resultPrefix.length));
        process.stdout.write(JSON.stringify({id, result}) + "\n");
      }
    }
  } finally {
    input.close();
    await browser.close();
  }
}

run().catch(() => {
  process.exitCode = 1;
});
