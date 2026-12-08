# Rust browser writer deployment boundary (not enabled)

The explicit Linux service binary `memory-rust-browser-writer` binds an
independently provisioned socket with:

```
memory-rust-browser-writer --preprovisioned ARCHIVE_DIRECTORY SOCKET CLIENT_UID
```

It does not initialize an archive, change archive ownership, overwrite a stale
socket, switch the installed native host, or grant permission to migrate live
data. The default native host still uses Python to write. An explicitly
reviewed isolated enrollment uses the service only and does not fall back.

The same arguments with `--check-preprovisioned` check the existing private
layout, WAL schema and archive identity without binding a socket or
committing rows. A successful preflight prints
`writer_preflight_ok_not_activated`. SQLite may coordinate WAL sidecars;
this does not prove migration provenance, authentication, or ownership of all
ordinary writes.

## Preconditions for deployment testing

- Use dedicated, unprivileged service and client UIDs in the same kernel user
  and PID namespaces. Root and same-UID peers are refused. The service UID
  must not run legacy archive writers. Privileged system administrators
  remain trusted.
- An administrator must provision a **new inode** for the service's v3 WAL
  archive behind a service-only 0700 directory, with 0600 archive and WAL
  sidecars. Ownership or permission changes on an existing SQLite inode do
  not close legacy file descriptors and do not qualify. The directory and its
  ancestors must not be mutable by the client. No symlinks, hard links or
  rollback journals are admitted.
- The socket lives in a separate 0711 or 0755 service-owned runtime directory.
  The service binds a new node, then sets mode 0666 so clients can reach the
  kernel credential check. Its pathname is not an authorization mechanism.
  The service authenticates the configured client UID before reading bytes;
  the Python client verifies the configured service UID before sending
  records. No stale path is automatically removed after a crash.
- The client must run the existing native-host origin, principal, and archive
  pairing checks before calling `save_browser_packet`. A peer credential
  does not independently establish browser origin or browser principal.
  Provider-bound, unsupported and conflicting records still fail closed.

## Provision an existing reviewed portable v3 snapshot

A nonroot service account can provision from stdin into an empty, canonical,
service-owned mode-0700 directory without binding a socket or starting the
service:

```
memory-rust-browser-writer --provision-portable EMPTY_PRIVATE_DIRECTORY CLIENT_UID ARCHIVE_ID SHA256 < PORTABLE_ARCHIVE
```

Use a closed DELETE-journal portable v3 backup and the separately reviewed
logical archive identity and SHA-256, not a live SQLite pathname or a
copy missing WAL contents. The command never opens the source by path. If
the old owner and the service have separate permissions, let the approved
operator pass an already-open, read-only input stream; do not widen the
original archive's permissions. Use a local filesystem that supports SQLite
WAL and no-overwrite rename. The command streams at most 4 GiB into an exclusive, mode-0600 staging inode, verifies
the source SHA/SQLite integrity and schema, and rejects provider/sync state
outside the isolated writer scope. SQLite switches **only that stage** to
WAL; a repeat check requires the same schema SHA and all file bytes equal
apart from SQLite's header journal mode, change counter, version-valid-for
number and writer version. SQLite must close with no remaining companions.
The original portable backup remains untouched.

Publication uses no-overwrite rename while holding the private directory
lock and syncs the directory before emitting the two full SHA-256 hashes,
normalized page SHA, schema SHA, archive identity, byte count, and
`activated: false`. A directory-sync or receipt failure after publication is
unconfirmed, not authorization to re-run or overwrite. This does not redirect
any legacy clients. An interrupted unpublished stage may remain in that
private directory and will not be overwritten or automatically adopted.
Cutover still requires an explicit operator review of
which snapshot was captured and whether older writers have drained; any
writes to the legacy archive after the snapshot are **not** included.

### Assess bound snapshots without provisioning

Use the same arguments and reviewed stdin stream with `--assess-portable`
instead of `--provision-portable`. This checks the source SHA, integrity,
logical identity, and schema on a private temporary copy. It does **not**
switch journal mode, publish an archive, or bind a socket. It reports only
fixed blocker names and witness counts, never provider values, source
aliases or receipt tokens, queued titles, transcript data, or filesystem
paths. An offline-scope admission is not deployment authorization.

Bound archives remain unsupported for cutover. A new message append in the
Python Store invalidates the cached hash of any affected open segment even
when no existing message edits; a service-owned migration cannot ignore
that effect. It must also preserve immutable sealed/outbound snapshots,
segment membership and parent graph, provider mappings and source receipts,
pending and completed job state and acknowledgements, Docs revisions, and
automatic sync ownership. An assessment witnesses which contracts exist in
the selected snapshot; it does not claim parity or publish an archive for
any of them.

A separate synthetic guest rehearsal (`scripts/check_isolated_bound_append.py`)
proved one exact existing-conversation append without broadening admission.
In that case SQLite invalidated the affected open segment while preserving
all sealed, mapped, receipt, immutable snapshot, and pending-job rows. All
14 typed tables, row IDs, schema, and the acknowledgement matched an
independent Python Store on a cloned fixture. The production preflight
still rejected the bound fixture, and the helper runs only in Rust's test
executable.

A second guest rehearsal (`scripts/check_isolated_bound_edit.py`) proved a
single newer-clock text replacement, with all message IDs, order, role,
model and conversation metadata unchanged. Affected sealed/open **cache
hashes** cleared, but immutable outbound snapshots, source alias/map and
receipt rows, and the pending job did not change. The edited clock and an
unchanged sibling clock reproduced Python's checkpoint row ID changes.
Stale/tied edits were refused rather than silently replacing data. This
component is also test-only; arbitrary edits, reorders, Docs state, and
provider cutover remain unsupported.

A third guest rehearsal (`scripts/check_isolated_bound_tie.py`) proved a narrow,
same-clock text conflict. It retains the alternate privately with the same
canonical SHA and exact JSON as Python, increments the conversation revision
only on first retain, and acknowledges the repeated conflict without changing
any other logical row. Canonical messages, both segment caches, aliases,
mappings, source receipts and immutable outbound snapshots are unchanged.
Other clocks/metadata, different existing alternates, siblings requiring
version writes, and general conflict merges are not admitted. This rehearsal
also runs only in Rust's test executable; neither the ordinary writer nor
its browser receipt handling is changed.

A separate two-UID guest rehearsal (`scripts/check_isolated_bound_binding.py`)
checks a local NotebookLM Markdown binding witness before mutation. It keeps
an opaque hash of bounded SQLite settings with one owner's connection and
revalidates that hash and SQLite's per-connection change counter in the
write transaction. A peer commit between review and write, including a
binding change then restoration, refuses before running the mutation
callback. The test-only response marks `provider_binding_changed` as
retryable only after a new reviewed witness; no automatic retry or fallback
is authorized. It proves neither external authentication nor stability of
the credential files named by the settings. Production binding and receipt
ownership still require independent review.

The integrated guest rehearsal (`scripts/check_isolated_bound_pipeline.py`)
exercises these narrow candidates on one authenticated socket and one WAL
owner. Each declined candidate rolls back its savepoint before trying
another. The test compares every typed SQLite table, row ID, schema and
receipt against Python after each phase: binding change-and-restore denial,
append, binding swap denial, injected rollback after full edit SQL, edit,
tie, and replay. Sealed/mapped provider metadata and immutable histories
stay protected. This is not a production cutover: the ordinary bound
preflight still refuses the same fixture, the conflict receipt extension is
test-only, and external provider identity/pending-work reconciliation is
not qualified by these synthetic experiments.

The separate receipt handshake rehearsal
(`scripts/check_isolated_bound_receipt.py`) associates a bound local append with
one exact linked NotebookLM cleanup job, sealed segment, registered source,
ready receipt, and immutable Markdown snapshot at the current masking policy.
The job must have no unresolved predecessor set; the captured conversation
must already belong to the same segment. The service rehashes the snapshot and
takes this read in the same SQLite snapshot as the local binding and
connection-scoped change counter.

A **service-side synthetic adapter**, not the socket caller, supplies notebook
and source identity, readiness and exact snapshot bytes. Only a match arms a
single-use random ticket for the reviewed payload. The commit contains no new
payload and is authenticated by the Unix peer UID again. Wrong archive,
expired or spent ticket, and changed receipt scope fail closed. The owner
rechecks the receipt before and after the SQLite write; an independently
committed queue change and restoration invalidates the kept witness even when
the final SQL bytes agree. The fixture compares full tables against Python,
including the unchanged pending cleanup job, mappings, registered sources,
receipts and both immutable snapshot tables. It makes no provider calls or
writes.

This is **not a shipping RPC or external login proof**. The real adapter still
needs an independently authenticated binding to the reviewed account and
notebook, and pending-work ownership across a deployment/restart still requires
qualification. The shipping bound-state preflight stays closed.

## Protocol and durability

Version 1 sends one big-endian 32-bit length followed by UTF-8 JSON and a
write half-close. The packet names the expected archive identity and carries
up to 100 normalized conversations, bounded at 16 MiB. Invalid, extra or
incomplete frames do not apply. A bounded reply carries the correlated
archive identity and all receipt counts only after SQLite commit. A transport
failure after the client attempts to write means commit is unconfirmed, not
permission to invoke another writer. There is no automatic retry or fallback.

The authenticated Python client can discover or check the identity without
opening SQLite:

```python
identity = query_browser_writer_identity(socket_path, service_uid)
query_browser_writer_identity(socket_path, service_uid, identity)
```

These read-only RPCs expose only the archive instance ID and readiness. The
second form returns `archive_changed` on a mismatch without revealing the
actual ID. The caller must first apply the native-host origin and pairing
checks appropriate to the operation. Transport failure is not a successful
check and does not permit opening the protected archive as a fallback.

Canonical local read clients may also call:

```python
status_bytes = read_browser_writer_status(socket_path, service_uid, identity)
show_bytes = read_browser_writer_show(socket_path, service_uid, identity, chat_id)
```

Both require an expected archive identity and a kernel-authenticated client.
They never open the protected SQLite file on the client. The service uses the
same bounded Rust projections as local CLI status and show, returning their
exact UTF-8 JSON bytes from one read-only WAL snapshot. The response cap is
16 MiB including its wire envelope. An oversized or unsupported projection
returns a fixed error, not a partial result. Show includes the original
transcript and stored metadata, just as ordinary show does; the client UID
must therefore be authorized for owner-level archive reads. The browser
extension's Native Messaging commands do not expose these two read RPCs.

## Verification

Synthetic WAL tests cover commit, replay, exact Python rows, transaction
rollback, sidecar checks, competing owners, and SIGKILL on either side of
commit. Socketpair tests cover same-UID denial and malformed messages.

An independent, network-disabled Debian Linux guest under user-mode QEMU TCG
(10.0.13, Linux 6.12.117) verified the actual filesystem Unix socket and kernel
credentials. Rust ran under guest UID 23001 and the Python client under UID
23002, with no authentication bypass. The client could not open the private
SQLite file. Wrong UID and archive identity failed, and create, append and
replay matched the Python Store rows exactly. The generated Native Messaging
launcher also passed discovery, binding check, origin denial, and capture
replay without changing stored rows. The same guest verified status/show
against Python byte-for-byte, with no writes, and denied unauthorized show
requests before returning any data. The guest finished with
`DUAL_UID_IDENTITY_STATUS_PASS`, `DUAL_UID_ENROLLED_LAUNCHER_PASS`,
`DUAL_UID_PROJECTIONS_PASS`, `DUAL_UID_WRITER_SMOKE_PASS`, and `SMOKE_EXIT=0`.

To reproduce on a disposable Linux guest, copy the built service, source
package, test script and schema fixture into the guest. Run as guest root
solely to create and clean up synthetic data and drop child privileges:

```
PYTHONPATH=/path/to/Memory/src python3 scripts/check_isolated_writer_dual_uid.py \
  --binary /absolute/path/to/memory-rust-browser-writer \
  --schema /absolute/path/to/import_writer_v3.sql \
  --work-parent /run --disposable-guest
```

Add `--cli-binary /absolute/path/to/memory-rust-cli` to run the compiled
Rust client under the same distinct guest UID. The optional check compares
its canonical output to the Python reference and tests wrong archive,
missing conversation, wrong service UID, and an unauthorized guest UID.

Use `--provision-only` to qualify a populated portable backup, compare the
SHA/schema/page witnesses and canonical projections, and test non-overwrite,
wrong identity, wrong digest and unauthorized users. The harness starts the
already provisioned service only in the disposable guest to verify reads.
The smoke test does not deploy the service to a live user archive. Ordinary
native-host routing, inventory migration/reconciliation, and support for
records outside the exact Rust subset are separate cutover work.
