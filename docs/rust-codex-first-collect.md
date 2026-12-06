# Reviewed private Codex first-rollout import

This opt-in test surrounds the real vendored Node Codex collector with a
Rust WAL transaction candidate and compares against ordinary
`python -m ai_memory collect codex` on its default
`data/conversations.sqlite` in a disposable private directory. No user
rollout, default archive, enrolled service, or account is used.

The admitted fixture is one existing standalone, closed, regular JSONL
rollout outside Codex's indexed `sessions` trees. It normalizes one
conversation with dense messages and no source aliases, into an empty
offline v3 archive. The candidate records exact Python Codex ordering and
rank JSON, per-message ranks and source times, the rollout stat fingerprint,
and the selected file's known-conversation receipt in one SQLite write
transaction. It rechecks the held file's inode/stat and content SHA before
the transaction and after all SQL, before commit.

## Explicit ordinary CLI route

The ordinary command can use the standalone `memory-rust-codex-first` Cargo
helper after explicit local owner review. This helper is not automatically
bundled or enabled. Supply three pins independently verified against the
exact reviewed binary and entire closed rollout:

```sh
AI_MEMORY_RUST_CODEX_FIRST_BINARY=/absolute/private/memory-rust-codex-first \
AI_MEMORY_RUST_CODEX_FIRST_BINARY_SHA256=REVIEWED_BINARY_SHA256 \
AI_MEMORY_RUST_CODEX_FIRST_SOURCE_SHA256=REVIEWED_WHOLE_ROLLOUT_SHA256 \
ai-memory collect codex /absolute/private/rollout.jsonl
```

The command requires an unprivileged Linux owner, mode-0700 private archive,
source and executable directories under non-writable ancestor paths,
mode-0600 source/archive files, and a mode-0500 or 0700 executable. Only the
canonical current directory's default WAL, account `local`, one standalone
alias-free rollout, and a fresh archive or a verified unchanged replay are
accepted. A bound, indexed, aliased, or changed rollout is refused. Symlinks,
hard links and unrelated archive state are not admitted. The caller passes
the already-held cooperative archive flock to the worker; execution and
request bytes are sealed memfds. Rust pins the database inode and checks
the whole source again inside the write transaction.

When no pins are set, ordinary Python routing is unchanged. An explicitly
requested native attempt never falls back after refusal, timeout, unexpected
exit or uncertain acknowledgement. A reviewed replay reparses the pinned
source to revalidate the file contents and exact archived rows; it is not
a parse-less performance claim. No provider-bound writer is activated.
Known rollout updates, indexes, aliases, merged histories, additional
platforms, and packaged runtime onboarding still need migration.

## Verification

The rehearsal covers actual alias-bearing adapter output refusal, a
post-write source change, SIGKILL before commit and after commit but before
acknowledgement, exact typed rows across all 14 SQLite tables, and a parse-less unchanged replay that doesn't duplicate rows. Changed
known sources fail closed. The separate Rust test helper is deliberately not packaged. The explicit
CLI smoke (`scripts/check_reviewed_codex_first_collect.py`) additionally
verifies exact first/replay outputs and durable SQLite rows through the
ordinary command with a sealed native helper; it tests bad pins, unknown
worker exit, aliases, provider-bound state and a corrupt rank receipt.

To run after building the Rust library test executable and with Node 24 on
PATH:

```sh
PYTHONPATH=src python scripts/check_private_codex_first_rollout.py \
  --test-executable /absolute/path/to/rust-lib-test \
  --work-parent /absolute/path/to/disposable/private-work
```

## Wheel-paired first import

A Linux native wheel built with `AI_MEMORY_BUILD_NATIVE_CODEX_FIRST` can use
the same transaction for the ordinary `ai-memory collect codex /path/file.jsonl`
command without environment pins. The selected, closed regular **file** is the
input authorization. The bridge measures its whole SHA-256 around the read-only decoder
and Rust verifies the same bytes and file stamps under the writer transaction. The SHA is a consistency witness, not a signature or a provenance
claim about the file contents.

The worker must be adjacent to the active installed package in the interpreter's
installation directory, with a unique protected wheel RECORD and an exact
SHA-256 and size entry. The worker and RECORD must each have a single link (use
a copy installation if needed). The package and RECORD may not be symlinked or writable
by other accounts. Rust dispatch executes a sealed memfd snapshot after the
digest check. Wheel installation under a nonstandard or unsafe path, missing
metadata, or altered artifact does not authorize a native writer.

The default admits a first write, exact replay, or strict suffix append of one
previously checkpointed canonical source. Replay re-parses the pinned source.
Append requires all old rows in order and identical conversation metadata except
the update clock. The clock may stay identical or advance if the normalized
suffix timestamps are canonical UTC milliseconds, start after the old clock, and
end at the new clock without going backwards. Rust reconstructs and verifies
every prior row and rank/order/version receipt, and rechecks the current
whole-file fingerprint just before commit. A conflicting receipt is not repaired
implicitly. Directory collection, indexed trees, edits, unsupported clocks,
noncanonical archives, aliases, nonlocal accounts and provider-bound stores keep
the Python route. Only pre-dispatch ineligibility can choose Python in wheel
mode; a dispatched Rust error cannot. The explicit-review configuration never
silently falls back.

## Native decoding of a canonical standalone rollout

The wheel may normalize a simple explicit rollout without Node. Its separate
read-only decoder sees only the pinned rollout, verifies the exact source
bytes and file stamps, and never opens an archive. It admits one known session
metadata record, scalar model contexts, and stable-ID visible user/assistant
response messages with recognized text parts. It preserves concatenated
text exactly, source record order (even when clocks go backwards), commentary
kind, known UTC clocks, model order and ECMAScript one-line title formatting.
The same archive transaction still verifies and writes rank, order, message
versions and source receipts.

Potentially private visibility, reasoning, routing, aliases, reserved bootstrap
envelopes, unknown event/field types and ambiguous clocks use the existing
Node adapter; the native decoder does not partially project those files.
Indexed Codex history and compressed inputs remain outside this scope. The
explicit external pin route still uses the established Node adapter.

The public installed-wheel smoke runs eligible first imports, strict appends
and replays with Node absent on PATH, comparing every archive table to the
real Node reference. Use `--decode-binary PATH` with
`scripts/check_private_codex_first_rollout.py` to verify native normalized
records match Node before running transaction fault tests.

## Configured but unpublished local archives

The ordinary wheel route can admit the same exact scalar Codex cases with a
stored NotebookLM ID if the default archive passes the
[configured-only local policy](rust-opencode-json-collect.md#configured-only-notebooklm-archive).
This requires the canonical schema, an app receipt key, explicit
`tui_auto_sync=false`, an unchanged local binding witness and no recorded
provider/segment state. It never validates the external notebook or uses
provider credentials. First writes, strict appends and exact replays all
retain their normal source and receipt tests. Native success in this scope
does not wake the publisher, including after a concurrent auto-sync enable.
An explicit external binary/source-pin configuration does not open this scope.

Run `scripts/check_wheel_opencode_configured_local.py --platform codex` with
the installed native and portable commands to validate this path against the
real Node collector. The smoke compares all typed SQLite rows, verifies
rebinding or newly queued work is refused without falling back, and tests that
publisher wake suppression survives an auto-sync toggle after commit.

## Existing multi-conversation local archives

An eligible canonical v3 archive can already contain unrelated conversations,
profiles, message histories and local segment caches. The normal wheel route
can import a disjoint Codex source or verify/replay/strictly append an existing
exact source. The older file receipt must name only the same Codex thread in
the archive's typed source-to-conversation checkpoint. A competing source,
unpaired legacy receipt, indexed metadata, uncertain alias history,
noncanonical schema, or any provider queue/map/receipt/outbound state leaves
this larger scope on the existing route. A stored NotebookLM ID is eligible
only under the same configured-only policy above: explicit auto-sync off,
no segment caches or provider rows, and an unchanged app-owned local binding
witness verified before and after SQL in the same immediate transaction.
That witness says nothing about external notebook authority, which the
collector never uses.

Before and after SQL, the writer checks the local scope under the owner lease
and the same immediate transaction. A disjoint first import touches no old
cache. An append clears only the selected conversation's open cache, following
Python's Store. Other conversations, their profiles and row IDs, sealed cache
rows, segment membership, metadata and parent relations stay unchanged.
Such a validated local success also does not wake the publisher.

The installed `scripts/check_wheel_codex_scoped_local.py` smoke verifies the
public native ELF, its sealed worker, and a separate Python-only wheel over all
logical tables/row IDs with Node absent on the native side. Add `--configured`
to seed unrelated local conversations and a separate account in an archive
with the configured-only policy, then repeat first import, append and replay.
It also checks binding-race refusal and publisher suppression after commit.
Its optional
`--test-executable` and `--decode-binary` arguments exercise appending with
source changes, pre-commit SIGKILL, and a lost acknowledgment after commit.
