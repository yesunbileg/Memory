# Wheel-owned OpenCode collection

On qualified Linux native wheels, the ordinary command
`ai-memory collect opencode /path/storage/session/project/ses_session.json`
can write a fresh transcript or an exact suffix append in the private default
`data/conversations.sqlite`. It requires the local account, an unbound v3 WAL,
and one protected modern JSON graph (owner-only dependency directories and
source files, 0700 and 0600 respectively). Append uses one existing source checkpoint
and conversation, an unchanged ordered prefix and metadata, and a matching or
reviewed newer aware conversation timestamp.

For a narrow modern JSON shape, the paired Rust decoder can replace the Node
adapter before the archive writer runs. The bridge fingerprints the selected
session JSON and only its message/part dependencies, with no arbitrary tree scan. It independently measures all dependency bytes and records directory
identity and timestamps as well as file stamps. The directory witness detects
a transient file addition and removal even when the normal file list and file
stat fingerprint are restored. Input and package permissions, format and size
are bounded. The paired worker is verified by the installed wheel's RECORD and
executed from a sealed snapshot.

The decoder consumes the same independently checked dependency image, opens no
archive, and returns only the normalized record. It admits scalar user/assistant
messages with stable IDs, visible text, integer UTC milliseconds from 1970
through 2099, and uniquely ordered message timestamps. A single native part
may use any eligible stable ID; multipart messages require equal-width ASCII
digit tails to avoid guessing the adapter's locale collation. It concatenates
text without altering Unicode or line endings and carries the latest known edit
clock. Unknown/duplicate fields, hidden or synthetic shapes, other parts, tied
message times and nonportable order go to the existing Node normalizer before
any writer is started. Modern JSON imports and strict appends in the admitted
shape work with no Node on PATH.

The Rust worker verifies the archive's live inode, optional current instance
ID, owner flock and source graph, then verifies the prior transcript and all its
known version checkpoints inside an immediate transaction. It writes the suffix,
conversation clock/revision, message version checkpoints, and legacy-format
source receipt atomically. The source graph is checked again before commit. The
receipt permits the **existing no-Node unchanged path** on retry. A dispatch
error never authorizes a fallback write. A source writer is not locked by the
archive owner; do not treat the consistency witness as a cross-filesystem lock.

Directory and live or WAL-format OpenCode SQLite inputs, legacy JSON layouts, content edits,
aliases, metadata changes, nonlocal accounts, restored archives, and currently active or uncertain
provider archives remain on the existing route. The Rust helper does not
send provider requests or stage work on NotebookLM. No feature switch is needed
for an eligible wheel and source; unsupported or Python-only installs retain
legacy behavior.

`scripts/check_wheel_opencode_collect.py` compares an installed wheel against a
separately installed Python-only wheel and audits sealed helper invocation.
`scripts/check_opencode_json_crash.py` exercises the real transaction seam with
an independently normalized Node fixture: transient dependency removal,
SIGKILL before commit, and a lost acknowledgment after commit.

A similarly protected, standalone `opencode.db` in closed rollback/DELETE form
qualifies for one canonical conversation in the v1 or v2 OpenCode layout.
This is a **donor file**, not the live OpenCode database. The raw SQLite header,
absence of WAL/SHM/journal companions, whole-file hash, and parent directory
stamp are checked by Python and by the Rust writer. The decoder opens no
donor pathname as SQLite: it deserializes the exact witnessed bytes into a
read-only in-memory database, with trusted schema disabled.

Eligible SQLite v1/v2 first imports and strict appends can now run without
Node as well. The narrow decoder checks ordinary tables, stable identities
and exact plain visible text, preserves the v1 SQL creation/part order or
v2 authoritative sequence, and retains exact model and edit-clock fields.
It declines hidden or synthetic markers, special blocks, uncertain ordering,
unrecognized fields or schema, and multi-session donor images; the existing
Node adapter handles those instead. With an exact current source receipt and
eligible archive, the Rust worker also verifies an unchanged donor without
Node or logical writes. Extra alias/ownership state keeps the prior route.
Live WAL remains ineligible even when its companions are currently absent.

The installed-wheel smoke checks modern JSON and SQLite v1/v2 no-Node
first/append, exact Unicode and ordering, intentional Node fallbacks and
WAL/bound/alias exclusions. Pass `--sqlite-donor 1` or `--sqlite-donor 2` to
the crash harness for SQLite. Optional `--decode-binary PATH` compares the
sealed native normalized records to real Node before the crash test stages
SQL, adds and removes a transient journal, or kills the worker.


## Configured-only NotebookLM archive

An explicit closed SQLite donor with a native plain-text projection can also
write a fresh import or strict append if the private default archive has a
stored NotebookLM ID but **no local evidence of publication**. The current v3
schema must match the app's schema exactly. The only admitted settings are the
valid app receipt key, optional archive instance ID, NotebookLM ID,
`tui_auto_sync=false` explicitly, and an optional empty import-failure ledger.
Every segment/assignment, registered source, map, receipt, immutable snapshot
and job table must be empty. Google Docs, restored state, cold archive state,
credentials/storage configuration and unclassified settings are excluded.

The writer holds the existing archive fence, checks the opaque local binding
witness, and repeats the exact empty-publication checks under its
`BEGIN IMMEDIATE` transaction before and after updating only local transcript
rows and their import checkpoints. The optional local instance ID and on-disk
inode still match. This does **not** establish the external notebook's identity
or history, or authorize any provider access. A proved local-only success
does not call the publisher, even if a concurrent process enables auto-sync
after commit. An already active archive, ambiguous binding, or unsupported
provider workflow does not enter this path.

Unrelated platforms and foreign OpenCode accounts can coexist in this
configured-only archive. Because the legacy OpenCode checkpoint stores a
fingerprint without conversation membership, the native writer still allows
at most one OpenCode conversation under the selected `local` account. Fresh
writes need no prior local claim; appends need the exact existing donor
receipt and typed transcript. Competing receipts, local sessions without
paired provenance, or alias history stay on the portable path. Unchanged
configured replays retain the existing no-decoder compatibility path.

The installed test `scripts/check_wheel_opencode_configured_local.py` compares
normal command receipts and complete SQLite state to the Python path. Its
audit injects a rebinding or new job before the native transaction, a binding
change/restoration during decode, and an auto-sync enable after commit. The
fixture makes no provider calls or writes. Use `--multi-profile` (and
`--sqlite-version 2` for v2) to test unrelated same-ID conversations,
portable fallback on ambiguous OpenCode source ownership, and exact archive
parity with Node removed from the normal native first-write and append runs.

## Larger standalone SQLite donors

The plain SQLite decoder admits up to 2,048 messages and 4,096 v1 parts or v2
text blocks in one donor, without changing which archive, account, layout, or
publication state can use the native writer. The independent limits are
16 MiB for the complete closed donor, 8 MiB of retained SQLite text, 256 KiB
per selected SQLite text cell or normalized message, and 12 MiB serialized
normalization. Rows are bounded while fetching; the v1 parser reads the
selected parts once in the same SQL order as Node. Over-limit and ambiguous
inputs still go through the existing Node decoder before any writer starts.

`scripts/check_wheel_opencode_large_donor.py` compares real installed commands
on v1 and v2 first imports of 1,024 messages, strict appends of one more message
and unchanged replay with Node absent on the native side, then tests fallback
for 2,049 rows and ambiguous ordering. Use `--decode-binary PATH` to measure
peak RSS of the decoder child on a separate 2,048-message synthetic fixture
near the raw donor cap. In one Linux run, 15,671,296-byte donors produced
about 7.1 MB of normalized JSON; observed child peaks were 65,740 KiB (v1) and
54,688 KiB (v2). These figures are measurements, not process memory limits or
benchmarks for every donor.
