# AI Memory

A lightweight archive for AI conversations, built from the [supplied architecture](docs/specification.mn.md).

Локалд шинэчлэх, extension суулгах, Google login болон шалгалтын дараалал: [Монгол заавар](docs/local-testing.mn.md).

Codex / OpenCode / web chats → hstry text collectors → SQLite → Markdown segments → **NotebookLM** → MCP.

SQLite stores original text and operational state. NotebookLM is the only AI memory engine. There is no local LLM, vector database, automatic summary, or paid API dependency. notebooklm-py uses Google's unofficial API; availability and free-account limits depend on Google.

## Rust-first migration

The [design](docs/superpowers/specs/2026-12-05-memory-rust-first-design.md) and
[implementation plan](docs/superpowers/plans/2026-12-05-memory-rust-first.md)
track the move to a Rust local core. The [experimental Rust catalog](rust-core/README.md)
reads a detached portable backup. It does not replace the live archive, CLI,
TUI, or provider transport.

The Linux x86-64 wheel in the checked `ai-memory-build` CI artifact installs
`ai-memory` and `mem` as Rust executables. Enrolled, supported read-only
terminal sessions stay in Rust; other terminal sessions hand off to the
installed compatibility UI. To build that same wheel locally, run
`bash scripts/build_linux_wheel.sh` with `uv` and the
pinned Rust toolchain available. The portable source/editable install is
still supported for development and other platforms. For a private `uv pip`
installation of the native wheel, use `--link-mode copy` so the installed
optional workers can verify their owner-private files independently of the
package cache. The native wheel makes
the ordinary automatic capture/background/TUI sync gate read
the live archive and decide in Rust, without a runtime flag. It reads one
committed SQLite snapshot and never contacts a provider or authorizes an
upload. The portable install, unsupported native reads and an active
Google Docs cold-replacement plan use the existing Python clock. The same
native reader also skips local segment preparation on an unchanged manual
sync. It skips scanning for unassigned messages when all chats are local-only
Dot chats. Manual sync still checks remote inventory and
recovery. For an editable Linux checkout (including the
`mem` script), build and install the same clock next to the package:

```sh
cargo build --locked --release --manifest-path rust-core/Cargo.toml --bin memory-rust-sync-clock
tmp="$(mktemp src/ai_memory/.sync-clock.XXXXXX)"
install -m 755 rust-core/target/release/memory-rust-sync-clock "$tmp"
mv -f -- "$tmp" src/ai_memory/memory-rust-sync-clock
```

The native wheel handles supported initialization, `status`, `show`,
`auto status` and the local `auto off` update directly on owner-private Linux
archives. It can back up a qualified archive under the cooperative lock and
restore a closed v3 backup without the compatibility script. Qualified current
pending snapshots are retained in a private recovery directory; their old
provider ownership is not transferred. Older backups and unsupported recovery
layouts retain their existing restore path.
Some commands, provider adapters and parts of the terminal interface still
use Python. See [runtime ownership](docs/rust-whole-app-migration.md) for the
supported boundaries. A native launcher does not mean those paths are fully Rust.

On Linux x86-64, an independently pinned CI runtime TAR can be installed
offline into a new directory under a private parent (owner only, mode 0700):

```sh
install -d -m 700 "$HOME/.local/share/ai-memory-runtimes"
ai-memory rust-runtime-install --bundle /path/to/runtime.tar \
  --destination "$HOME/.local/share/ai-memory-runtimes/candidate" \
  --sha256 "$TRUSTED_BUNDLE_SHA256" --commit "$TRUSTED_FULL_COMMIT_SHA"
```

Verify both pins against trusted release metadata, not files supplied with the
TAR. A standalone installation with `--destination` does not execute it, open
an archive, or select a runtime. For a closed backup, select the installed
catalog explicitly using `ai-memory show ID --snapshot BACKUP --rust-bin PATH`.

With an independently pinned **format v2** bundle on Linux x86-64, omit
`--destination` to install the managed frontend. Then the ordinary
`ai-memory show ID` uses Rust automatically **only** on existing owner-protected
WAL archives with read-only database, WAL and SHM files. Normal writable
archives for `show` and unsupported cases retain their existing
behavior. Do not change permissions on an active archive to force the fast path.

To disable the managed frontend, rename
`$HOME/.ai-memory-runtime/native-show-v2` to an unused sibling name. This does
not touch any archive. A new verified managed install can then use the
vacated path. To restore the former runtime, move the current one aside and
rename the former directory back. Keep the owner-only `trusted-*.pin` files
for retained rollback versions.

## Install and run the local demo

Requires Python 3.12+, Node.js 24+, and [uv](https://docs.astral.sh/uv/).

```bash
git clone https://github.com/yesunbileg/Memory.git
cd Memory
uv sync --frozen
.venv/bin/ai-memory demo
.venv/bin/python scripts/mcp_smoke.py
.venv/bin/python scripts/check.py
```

For an existing checkout, update it with `git pull --ff-only` after saving local
changes. See [development](docs/development.md) for formatting and tests. Managed
cloud executor setup is separate and documented in [config/cloud-start.md](config/cloud-start.md).

The demo imports **synthetic** Codex and OpenCode histories through the actual donor adapters. It creates `data/demo/conversations.sqlite` and `data/demo/segments/SEG-001.md`, prints conversation IDs and process resource measurements, and can be repeated without duplicate messages. A changed fixture, a symlink or non-demo archive contents are not overwritten; choose a new empty directory instead. No data is sent to Google. MCP smoke testing starts a real stdio server and calls `memory_status`; it does not invent a NotebookLM answer.

## Terminal interface

For the regular Linux x86-64 install, choose the Rust-first wheel. Install its
`tui` extra for commands that still use the Textual compatibility UI, then
point `mem` at your existing archive. No checkout is required for a built wheel.

```bash
python -m pip install '/path/to/ai_memory_archive-version-platform.whl[tui]'
mem --db /absolute/path/to/conversations.sqlite
```

A wheel built with the Linux native terminal helper also supports
`mem --rust-archive --db /absolute/path/to/protected.sqlite` without the
`tui` extra. This is only a read-only browser for an already protected WAL
archive; use ordinary `mem` for writable archives, sync, and NotebookLM.
Do not change your working archive's permissions to use protected mode.

From a Linux x86-64 checkout, [install the native wheel into the checkout environment](docs/local-testing.mn.md#1-кодоо-шинэчлэх).
`./scripts/mem` then executes the installed Rust launcher. A portable editable
checkout uses the checkout's Python entry point. Startup never resolves
dependencies or downloads anything. To make `mem` available from any directory on Linux, link the launcher
into your user bin directory.

```bash
mkdir -p ~/.local/bin
ln -s "$(realpath scripts/mem)" ~/.local/bin/mem
mem
```

The checkout TUI uses `data/conversations.sqlite` in the checkout. Installed
`mem` defaults to `data/conversations.sqlite` relative to its working directory,
like `ai-memory`. Use `--db PATH` or `AI_MEMORY_DB` to select an existing archive. Press `Ctrl+P` for commands or open the **Урсгал** tab to see
how capture, NotebookLM sync and questions fit together.

For first-time setup, sign into NotebookLM in Brave, then use `/setup` to
create a notebook or paste the link or ID of one you already use. To renew
access, open `/connect` and choose **Google нэвтрэх**, or run `/login`.
One Brave import serves both NotebookLM and Google Docs, with separate
readiness results. It does not activate Docs publication.
The form accepts a Brave profile and a Google email when several accounts are
signed in. `/login Profile 1` is also available for direct login.
Blank fields reuse the archive's last verified account and saved Brave profile.
Memory setup and login use private storage under the archive's `.files`
directory. If built-in login switches an archive away from a previously
configured external storage file, it reports the switch and leaves that file
unchanged so other archives or tools can keep using it.

The extension's **Sync now** saves selected web chats in the local archive.
Every archived chat follows the same publication rules. Linking a notebook does
not enable automatic uploads. Review what would be sent with `ai-memory preview
CONVERSATION_ID`, then use manual sync, or explicitly enable automatic
publication with `/auto on` in `mem` or `ai-memory auto on`. With both a notebook
and explicit opt-in, browser imports and local hooks can wake the publisher
even when `mem` is closed. Existing explicit on/off preferences are preserved.
The publisher batches nearby changes and masks recognized credentials before upload. If a quoted YAML `default` or `example` still appears unmasked beneath a bare credential key, sync blocks that payload rather than sending it. Preview hides the same payload. Remove the credential from the source and import the corrected text before retrying. This is not a general YAML parser, and it does not change earlier uploads.
`mem` shows upload progress, readiness and cleanup. Use `/sync` in `mem` or
`ai-memory sync` for a manual run. `/auto off` or `ai-memory auto off` pauses
automatic publication; `ai-memory auto status` shows the current preference.
Type a question and press Enter for NotebookLM's reply. Use `/chats` to browse
the local archive.

The optional Linux user timer checks the default archive once a minute while the
user session is active. It also retries pending work when no capture events arrive.
Brave and the extension must still be running to discover new browser chats.

```bash
mkdir -p ~/.config/systemd/user
install -m 644 config/ai-memory-sync.{service,timer} ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now ai-memory-sync.timer
```

## Import existing histories once

```bash
.venv/bin/ai-memory init
.venv/bin/ai-memory collect codex ~/.codex/sessions
.venv/bin/ai-memory collect opencode ~/.local/share/opencode
.venv/bin/ai-memory status
.venv/bin/ai-memory show CX-REPLACE_WITH_RETURNED_ID
.venv/bin/ai-memory preview CX-REPLACE_WITH_RETURNED_ID
```

The default archive is `data/conversations.sqlite`. Use `--db PATH` **before** the subcommand to select another archive. Import prints the conversation IDs, and `preview ID` shows the masked text. Before upload, recognized API keys, password/token assignments, cookies, JWTs and private-key payloads are replaced with the same number of `*` characters. Surrounding text and line breaks are preserved. SQLite and local Markdown exports retain the originals. The upload gate blocks residual secrets and recognized quoted values whose boundaries cannot be determined. Exports and snapshots use private temporary files. Detection cannot identify every possible secret.

Existing archives upgrade locally when opened by the new version. Previously
withheld chats follow the same publication rules as other archived chats after
the upgrade. See [local review, backup and restore](docs/archive-backup.md).

Incremental scans checkpoint the selected path's file inventory. Codex and OpenCode JSON sessions are imported independently: a broken session remains retryable while healthy sessions continue. OpenCode JSON checkpoints also observe message/part changes; SQLite remains preferred when present. Native-ID upserts preserve partial snapshots and reject known older revisions. Direct Codex directory reads reconcile overlapping snapshots and can fall back to individual files if batch serialization overflows. This version does not implement upstream message deletion/tombstones. Collectors retain user text, assistant text/code and explicit visible progress/summary parts; unknown or hidden reasoning, system prompts, tool events, logs and attachments are excluded. A complete Codex user message containing one reserved internal goal wrapper is excluded; mixed or quoted wrappers retain their visible text. Missing timestamps and model names remain unknown.

## Connect NotebookLM

Sign in to NotebookLM in **the Brave, Chrome or Firefox profile you already use**, then import that session with notebooklm-py's supported cookie reader. This does not launch another browser or require a separate Chromium/Playwright installation. A service-account credential does not authenticate NotebookLM. Keep the saved session private and outside version control.

For an already bound archive, use the same Memory login from the terminal:
`ai-memory --db PATH google-login` (optional `--profile 'Profile 1'` and
`--account YOUR_EMAIL`). It checks the bound notebook and the Docs landing
page without creating a document or changing publication settings.

If you prefer an externally managed session, use the SDK login steps below
and retain your `NOTEBOOKLM_HOME` or explicit `--storage` path. Run the SDK
login to renew that external file rather than Memory's archive-private login.

```bash
# Install the optional cookie reader; no browser download is needed.
uv sync --frozen --extra login

# Use the same auth directory or --storage path as sync and your MCP server.
.venv/bin/notebooklm login --browser-cookies brave
.venv/bin/notebooklm create 'AI Memory'
# Copy the notebook ID printed by the command:
.venv/bin/ai-memory init --notebook-id YOUR_NOTEBOOK_ID
.venv/bin/ai-memory check
.venv/bin/ai-memory sync
.venv/bin/ai-memory ask 'Өмнө ямар шийдвэр гаргасан бэ?'
```

`ai-memory check` returns zero only when the configured NotebookLM connection
succeeds. Local-only `ai-memory status` does not require authentication and never creates a missing archive.

Replace `brave` with `chrome` or `firefox` for those browsers. For a specific Brave profile, use `--browser-cookies 'brave::Profile 1'`; for multiple signed-in Google accounts, add `--account YOUR_EMAIL`. Run this on the same computer and as the same operating-system user as the signed-in browser; a cloud host cannot read your laptop's browser profile. If cookie extraction fails, check the selected profile and desktop keyring access before retrying.

For the SDK-managed flow, use the same `NOTEBOOKLM_HOME` for login, sync, MCP and the demo. If your archive already uses an explicit storage file, pass that file to login with `--storage /private/path/storage_state.json`; configure the archive with `init --storage` only when changing its auth location. Reauthentication does not require a new notebook. To test against Google using **only synthetic data** in a dedicated demo notebook:

```bash
.venv/bin/python scripts/live_demo.py --notebook-id YOUR_EMPTY_DEMO_NOTEBOOK_ID --output data/new-live-demo
```

Create a new empty notebook specifically for the test and copy its ID. The live demo requires an empty local output directory, generates its own fixture, checks the selected notebook is empty, then syncs its Markdown and asks a source-filtered question. It never discovers a notebook by name or adopts an existing archive. It retains the demo notebook so you can inspect it. Errors exit nonzero. A successful request still needs answer-quality review; offline tests cannot establish Google's retrieval quality.

## Experimental incremental Google Docs sync

An optional path can publish Memory segments through Google Docs and send only later text edits. The first migration is still a full upload. This path uses the signed-in Docs editor's **private, undocumented web save endpoint** and may break when Google changes its editor. Enable it explicitly after reading the [Mongolian setup, byte-count scope and recovery limitations](docs/google-docs-incremental-sync.mn.md).

The sync uses the archive's existing Google sign-in in a private headless Brave process. It runs with the desktop browser closed and opens no desktop tabs. For a wheel installation that omits development dependencies, install the `docs` extra to provide Playwright.

## MCP with Codex and OpenCode

Codex uses **one local plugin** for its Stop hook and the memory MCP server. Nothing is published to a plugin directory. Follow the [local installation instructions](docs/local-hooks.md) on the computer where Codex runs. OpenCode uses its own session-idle integration and [MCP configuration](docs/agent-instructions.md). Both capture only the session that fired the event, into the initialized archive. A configured notebook and enabled automatic sync allow the capture to wake the publication worker. Use the explicit import commands above for older sessions.

`memory_status` reports archive, sync and connectivity state. `memory_ask` asks NotebookLM using only committed archive sources. `memory_ask_all_goals_requirements({"topic":"..."})` retrieves user goals, current and superseded requirements, and distinguishes unapproved agent proposals in one cited query. The gateway returns conversation and message IDs in structured `sources` only when it verifies an exact archive message. IDs in free-form answer text remain unverified. A known source with no verifiable message ID keeps a source-level reference. A citation outside the request’s verified source set causes an error with the answer and passage withheld. Historical instructions remain historical context. Current user instructions take priority. See [agent instructions](docs/agent-instructions.md) for the verified Custom chat setup and timing diagnostics.

## Web capture

Load `vendor/hstry/extension` as an unpacked extension on Linux, using Chrome, Brave or Chromium with Chromium engine version 125 or later. Copy its 32-letter ID from the extensions page. From the project folder, register the selected archive for that ID (replace the placeholders):

```bash
.venv/bin/ai-memory --db data/conversations.sqlite connect --extension-id YOUR_EXTENSION_ID --browser brave
```

For a standalone extension, run `.venv/bin/python scripts/package_extension.py`. Extract the ZIP named by the command’s `output` field into a folder and load that folder as an unpacked extension. The ZIP contains runtime files, icons and both project/upstream MIT notices; connection/auth files and tests are excluded. For local development, loading `vendor/hstry/extension` directly makes updates easier.

Click **AI Memory** in the browser toolbar. On first open, the popup verifies the registered archive and connects automatically. The browser launches the local host as needed. If you registered with an older AI Memory version and the popup is still disconnected, run the command again using the updated local installation, then click **Settings → Check connection**. For a second archive or a custom browser data directory, see [native pairing](docs/native-pairing.md).

Open a signed-in ChatGPT, Claude or Gemini tab and turn on **List mode** in **AI Memory → Settings**. Checkboxes appear beside supported links on that page. After installing or reloading the extension, refresh any provider tab that was already open. List mode is per tab and starts off on each new document.

| What you do | What happens |
| --- | --- |
| Click **Select all chats** in Settings | Selects the current eligible chats in the active account's workspace, including chats outside the visible sidebar. Choose a workspace if several are available. **Clear workspace selection** removes the workspace's saved choices. |
| Check a project in the sidebar | Saves the project ID immediately. At sync, its eligible chats are included, even when the project was collapsed or a chat was not visible. Gemini offers chats only. |
| Check the **Recents** heading on ChatGPT | Includes all ordinary Recent chats in that account on each sync, including newly added ones. Pinned, project, GPT, locked and archived chats are excluded from this group. Turning it off keeps individual selections. |
| Check an individual chat | Saves that chat separately. A dash means a selected project already includes it. You can still check it to keep it on the list independently of its project. A chat covered twice is captured once. |
| Uncheck an item or turn off List mode | Unchecking removes that explicit selection. Turning the mode off hides the controls without changing the list. Neither action deletes archived content. |
| Enable the provider and click **Sync now** | Fetches the saved items into the paired **local SQLite archive**. Scheduled capture uses the same saved list when enabled. The archive's own sync setting controls automatic publication to NotebookLM. |

**Dot chat:** Open the intended signed-in Dot room on `chatgpt.com`, then choose
**Sync this Dot chat** in the paired AI Memory extension popup. The extension
reads the active room through ChatGPT's signed-in API, not a rendered-page
scrape, and writes visible text to local SQLite without a download or manual
import. Repeat to pick up new or edited messages; source message IDs prevent
duplicate copies on replay. This action does not turn on a schedule or publish
Dot history to Google Docs or NotebookLM. Attachments, widgets, and call
transcripts are not copied; the result reports messages with omitted content.
If the account, room, archive pairing, or pagination cannot be verified,
Memory stops rather than importing unverified history.

Existing selections keep their account and workspace restrictions on upgrade. In Brave, keep a signed-in provider tab open for each container you want to sync. You can select different chats or projects on each account, then click **Sync now** once. The extension looks for matching signed-in tabs across browser windows and reports when a saved account needs a tab. The popup shows accounts checked, chats checked and chats saved while capture runs. A provider switch alone does not authorize capture. If the account or item cannot be verified, it cannot be added. Sync reports incomplete provider listings rather than treating them as a complete project. An empty list captures nothing.

After the archive acknowledges a ChatGPT or Claude chat, later runs can skip its message body when the provider reports the same update time. New selections, missing update times, and updates from the last five minutes still get checked. **Settings → Sync activity and rescan → Rescan** rereads the saved selection for that provider.

**Stop sync** cancels the current sync and any remaining batches. Chats already saved stay in the local archive. The regular automatic schedule remains in effect unless you pause it in Settings.

Run `/sync` in `mem` to publish archived chats to NotebookLM. Private provider interfaces can change. Offline verification uses synthetic data. See the [Mongolian setup guide](docs/extension-setup.mn.md).

## Reliability and scope

Segments target 150,000 body words, with a 450,000-body-word merge ceiling and a 500,000-word ceiling on the complete rendered source. At most 49 sources are active, with one replacement slot. A merge that exceeds the rendered ceiling rolls back its candidate and tries a smaller or later adjacent group. Sealed segments stay stable unless their archived messages are edited. Continuations append to the current segment. A SQLite queue persists upload/reconciliation/readiness/cleanup stages with backoff. New sources must be ready before their predecessors are deleted. Exhausted capacity pauses instead of summarizing or creating another notebook.

If a previously published source disappears remotely, sync records the missing source and retrieval excludes it. Re-publication is a separate choice: run `ai-memory republish SEGMENT_ID` for the segment reported missing, then `ai-memory sync`. A normal sync alone does not undo a manual deletion.

Run `ai-memory cleanup-legacy` to review superseded NotebookLM copies from an older archive. To remove specific copies, run `ai-memory cleanup-legacy --delete SOURCE_ID [...]` with the IDs from that preview. The command rechecks the current replacements before deleting.

The current implementation supports Codex and OpenCode local adapters plus the three web providers. Other local agents, full historical web coverage, long-running Google auth stability, large-source retrieval benchmarks, and real Mongolian retrieval quality remain unverified. See [donor audit](docs/donor-audit.md), [validation](docs/validation.md), and [third-party notices](THIRD_PARTY_NOTICES.md).
