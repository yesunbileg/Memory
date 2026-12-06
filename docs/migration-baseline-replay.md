# Lane 03 — Python reference capture and replay

Status: **HOLD (runtime evidence pending)**. Baseline:
`bf23e61d4b2d472866daa73f2adb9610afd74250`. This lane does not change
production code, shared entrypoints, manifests, workflows, or the extension.

## Reuse and scope

The baseline already has many narrowly scoped Python/Rust oracles in
`rust-core/tests/fixtures` and integration tests, including
`tests/test_rust_mcp_protected_offline_replay.py`,
`tests/test_rust_mcp_protocol_replay.py`, and
`rust-core/tests/sync_cleanup_replay.rs`. Preserve those tests rather than
replacing their domain assertions. The prior whole-app migration document
explicitly identifies the writable Python pager-header difference and
requires no unexpected same_failure or missing cases.

The added `tests/test_migration_baseline_replay.py` exercises the Python
CLI directly (not the Rust-first installed wrapper), using the existing
synthetic Codex visible fixture and fresh private HOME/database. It records
actual command return codes, base64 stdout/stderr and SHA-256 hashes, all
closed SQLite logical table rows and columns, schema version, persistent
files' relative paths, modes, sizes and hashes before/after each command.
Blob values and the generated receipt key are represented by hashes.
Provider checks use an in-process stand-in whose open/list/close effects
are written to a synthetic event file. No real account is configured.

| Case group | Assertions | Replay scope |
| --- | --- | --- |
| init / collect / unchanged repeat / build | success, 1 conversation, 5 visible messages, no hidden marker, Markdown files exist | record only; raw side effects retained |
| status / show / auto status | expected success and exact output | replay on a byte-identical seed, unchanged logical rows |
| missing archive / unbound ask | exact documented error code and nonzero exit | replay on identical seed |
| fake bind / check success / auth refusal | expected exit, connectivity, actual fake calls and persisted local state | record only |
| missing case / same unexpected failure | comparator rejects both | negative unit tests |

Only primary SQLite file SHA-256 is exempt from the read replay comparison,
because the prior documented Python pager header difference is intentional.
Database size/mode/existence, sidecars, all other file deltas and logical
rows remain checked. Raw hashes are always recorded; differences are not
claimed as byte parity. The immutable snapshot refuses a nonempty WAL or
rollback journal instead of silently ignoring it. Read replay is not a
concurrent-WAL test. The Python socket/DNS audit hook is defense in depth,
not an OS-level network sandbox for the existing Node collector.

## Run and evidence

From a disposable GitHub/cloud checkout of this branch, with Node 24 and
Python 3.12, use the existing locked setup:

```sh
uv sync --frozen --python 3.12 --extra login
uv run --frozen --extra login pytest -q tests/test_migration_baseline_replay.py \
  --basetemp /tmp/memory-lane03-replay
```

Use a new disposable basetemp, never an archive or an existing directory of
personal files. Pytest writes `reference.json`, `replay.json` and
`fake-provider.json` beneath its per-test directories. The repository's
existing offline CI invokes the complete pytest suite through
`scripts/check.py`; no new shared workflow is included. Existing CI does
not upload these per-test receipt files. If the leader approves, a separate
receipt upload step for synthetic data only can supply durable CI artifacts.

## Downstream handoff

The test-only receipt format and the read comparator are proposals, not a
shared production API. The self-replay checks the recorder and comparison
logic. A final Rust candidate must run from its **ordinary installed**
entrypoint on equivalent seed copies and provide independently captured
receipts with the same named coverage. It must not call this Python oracle
as fallback. Fake provider cases require an agreed offline candidate
transport; they cannot yet be replayed as Rust parity. No automatic
normalization of timestamps, random archive identities or missed cases is
authorized. Mutating cases need an explicit deterministic seed/clock and
side-effect contract before candidate replay. Lane 02 can reuse this
coverage map; lane 20 owns the final lift.

Remaining HOLD: execute tests and inspect exact CI receipts; extend
candidate replay to mutating/archive recovery, fake provider writes,
collectors (OpenCode), native messaging, MCP and interactive TUI using the
existing domain oracles. No whole-app gate passes on this test alone.
