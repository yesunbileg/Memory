# Local session capture

Set this up on the computer running Codex or OpenCode. The Codex plugin provides both session capture and the memory MCP server. The OpenCode event integration is separate. Neither requires a browser or a Google sign-in to save conversations.

## Prepare the archive

From this checkout, install the locked dependencies and choose one archive for capture, MCP and any future sync. Use the path of your existing archive if you have one.

```bash
uv sync --frozen
.venv/bin/ai-memory --db "$PWD/data/conversations.sqlite" init
python3 config/install_hooks.py --db "$PWD/data/conversations.sqlite"
```

For the Rust-first Linux installation, [install the native wheel in the same environment](local-testing.mn.md#1-кодоо-шинэчлэх) after syncing dependencies. The integration calls the installed `ai-memory` executable. Keep the checkout, virtual environment and archive available at their configured paths. If you move them, run the setup command again. It records paths under `~/.config/ai-memory/hooks.json`. Use `--account NAME` to match a non-default account label used for your manual imports. The installer runs on your machine. Updating the repository elsewhere does not install or enable anything in your personal clients.

## Codex

Use a Codex CLI with support for local plugin marketplaces and Stop hooks. From this checkout:

```bash
codex plugin marketplace add "$PWD"
codex plugin add ai-memory@yesko-memory-local
```

Start a new Codex session, open `/hooks`, review the plugin's Stop handler and trust it to enable capture. Do not separately register a second AI Memory MCP server. On an upgrade, if you previously registered the same standalone server, remove only your old AI Memory entry first. If you installed a local collection service yourself, stop and disable it before enabling the new integration (`systemctl --user disable --now ai-memory.service` for the former example unit). This is unnecessary on a fresh installation.

At the end of a Codex turn, the Stop handler reads the transcript identified by that event and checks its session ID. Sessions without a persisted transcript are skipped. It does not search other sessions. To remove the plugin, run `codex plugin remove ai-memory@yesko-memory-local`. To remove the local catalog as well, run `codex plugin marketplace remove yesko-memory-local`. Neither action deletes your archive.

## OpenCode

Use OpenCode 2.x or version 1.18.29 or later in the 1.x series. Pass the absolute path to the SQLite database **used by OpenCode**, not the AI Memory archive. This installs the separate OpenCode event integration in addition to configuring the shared archive. For the default Linux location:

```bash
python3 config/install_hooks.py --db "$PWD/data/conversations.sqlite" \
  --opencode-db "$HOME/.local/share/opencode/opencode.db"
```

If setup reports an occupied plugin path during an upgrade, inspect the file it names. If it is your previous AI Memory bridge, move it out of the OpenCode plugins directory as a backup, rerun setup, then restart OpenCode. Setup never replaces a modified bridge or a custom plugin at that path; keep custom files and resolve the conflict separately.

Restart OpenCode to load the integration. A `session.idle` event selects that native session ID from the configured database. Other sessions are not imported. For retrieval, register the [OpenCode MCP server](agent-instructions.md). Older JSON-only histories can still be imported manually. On OpenCode 2, `opencode debug paths` helps locate the database. To remove the event integration, remove only the installed `plugins/ai-memory.js` file at the path printed by setup, then restart OpenCode.

## Check a local capture

Finish a short test turn in the configured client. Run `status` against the
same database to check the archive counts. To find the conversation and inspect
its original text, open `mem` using the same database and run `/chats`.

```bash
.venv/bin/ai-memory --db "$PWD/data/conversations.sqlite" status
mem --db "$PWD/data/conversations.sqlite"
```

An event can only save what its client has already written. If a turn is missing, check the client loaded the integration, the machine has access to the configured paths and the event completed. Repeated native message IDs are deduplicated. A configured notebook and enabled automatic sync allow captures to wake the publisher. Use `/auto off` to pause automatic publication. For missed events or historical data, run an explicit [one-time import](../README.md#import-existing-histories-once).

### Native local lifecycle intake on Linux

The installed native wheel can handle a first `hook codex` Stop or
`hook opencode` idle event without Python or Node when it targets the
private default archive under the `local` account. It admits first writes
in an empty transcript archive and an exact replay of the sole matching
session. Codex requires a
closed, standalone, canonical unindexed JSONL rollout; OpenCode requires a
closed, standalone canonical v1/v2 SQLite donor with exactly one session.
The event's session ID must match the source; event text is not archived.
An ephemeral Codex Stop can also succeed without writing a transcript.

The Hook writer uses the existing archive lock and one SQLite transaction
to verify the schema, inode and safe local scope. A stored NotebookLM ID
qualifies only with explicit auto-sync off and no queued, mapped, registered
or other local evidence of provider activity. The native success has the
same empty stdout and exit 0 as the existing hook and does not wake the
publisher. Unknown event encodings, indexed Codex rollouts, active or
multi-session donors, custom accounts, updated or partial transcripts, and
backfills still use the existing hook with the exact original stdin. Exact
replays first verify the entire existing transcript, versions and Codex rank
and order records, then retain Python's identical checkpoint replacement
order (including row IDs) without revising the conversation. The hook does
not store a donor fingerprint or source ownership receipt. A longer snapshot
from a second path may match every old message, but that alone does not prove
same-source suffix ownership. Once a concrete native
transaction is selected, a changed source or storage failure does not
switch writers.

`scripts/check_wheel_local_lifecycle_hook.py NATIVE PORTABLE` compares the
installed commands against disposable paired archives, including the
16 MiB stdin boundary, unsupported events, foreign session IDs and
configured archive refusal when work is already queued.
