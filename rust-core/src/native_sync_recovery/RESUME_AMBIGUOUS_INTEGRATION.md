# A17 known-ID ambiguous resume — candidate, not routed

Public baseline: `1ef3aa82b54915badcdf8c6ec9b31b61d361738c`. This add-only
module is independent of unpublished leader changes. The prior FAST-02
and leader fresh-inventory guard are not replaced. No existing file is
modified. No new claim, registration, body, mapping, receipt or cleanup writer.

The pinned ordinary writer persists a registration ID before body in
`register_upload_wire.rs` while stage stays `uploading`; `claim_markdown_wire.rs`
settles body success to `registered` or ambiguous timeout/network failure to
`processing/finalize_uncertain`. `sync.py:1214–1489` resumes these rows, and
`link_ready_wire.rs` atomically links `processing/finalize_uncertain` to
`cleanup`. Pinned v1 checks notebook but has no historical account marker.
The FAST-03 marker contract is a proposed dependency, not baseline behavior.

This increment only prepares already known registered IDs in uploading or
uncertain, or previously adopted IDs with durable discovery evidence. It
also recognizes existing `processing/finalize_uncertain` without writing.
For previously adopted `ready` / `processing/readiness`, it restores the
uncertainty fence only after a complete fresh exact-content ready inventory.
A normal registered/ready job, an ID-less uncertain attempt, a predecessor,
Docs, cold plans, missing source, legacy unbound attempt or completed job is
not owned by this slice. ID-less adoption remains in existing adopt-retained
writer with the same binding upgrade; no substitute adoption path added.

Integration (leader/A02 only):
1. Acquire the ordinary `.sync.lock` once before reading configuration. Use
   the existing tracked claim/registration/finish lease for fresh attempts.
   Never mint a body permit from a reopened row; this module has no send API.
2. Capture exact attempt facts from the archive under the same publisher
   fence. Verify the authenticated stable provider subject/issuer and notebook;
   email must match the current `notebook_identity` but is not the subject.
   `Session` is an internal trusted adapter assertion, not an authentication
   mechanism. The provider adapter must pin the same session over all awaits.
   Old/missing marker or unsupported stable identity holds before observation.
3. `observe` performs a no-write preflight, invokes one read-only callback
   outside any SQLite transaction, validates complete globally unique inventory
   with exact source ID, title, ready status and exact snapshot bytes. A ready
   but empty pre-body registration is not enough. The callback must return the
   actually authenticated session, not an ambient or copied setting identity.
4. Pass the consumed observation and independently current authenticated
   session into `prepare` **inside the existing verified immediate owner
   transaction** (the same owner/fence checks as `finish_cleanup_wire.rs`).
   `prepare` checks exact marker, current notebook/identity, job, revision,
   prior inventory, ownership, outbound bytes and no mapping/receipt; it only
   updates stage/phase. All other fields stay unchanged. No lock reacquisition.
   A rejected/unknown owner commit holds; re-read the exact durable state
   before proceeding. Do not treat `Prepared` before commit as a receipt.
   `AlreadyPrepared` is a no-write observation, not permission to send or link.
5. Existing ready-link must independently revalidate the same immutable
   attempt binding, current session/owner and job in its transaction before
   atomic mapping/receipt/cleanup, with complete fresh unique inventory and
   readiness as required by the leader guard. No standalone ready or clearing
   `finalize_uncertain` on the ambiguous path. Pinned v1 ready-link does not
   implement this account gate; do not route through it unmodified. No fallback
   to an old writer or Python write on a potentially committed handoff.

The module is intended for the leader's native in-process ordinary sync owner.
The pinned provider-free clock child cannot invoke a provider callback; if the
leader retains the child boundary, A02 must carry the validated evidence through
its existing sealed binding-aware handoff, not add a second provider route.
A17 does not add a wire command or edit the router. The marker is the exact
FAST-03 v1 proposal, with strict JSON fields. If the leader's integrated
marker uses a different encoding/schema, reconcile it explicitly, do not
backfill or reinterpret older attempts. The preflight is not a transaction;
all SQL guards repeat inside the owner transaction before mutation.

Tests: `resume_ambiguous_sql_probe.py` executes the identical candidate SQL
against the pinned `rust-core/tests/fixtures/import_writer_v3.sql` fixture.
It tests actual child termination before COMMIT and after COMMIT without ACK,
reopen, zero repeated writes, legacy/rebind/stale-row CAS and adopted phase
repair. This verifies SQL only, not Rust binding checks or real owner lock.
Run: `python3 rust-core/src/native_sync_recovery/resume_ambiguous_sql_probe.py`.
Rust tests inside the module exercise callback proof, prebody empty source,
duplicates, rebind and actual process termination. For isolated cargo testing,
leader may temporarily create `rust-core/tests/workflow_a17_ambiguous_resume.rs`
containing exactly:

```rust
#[path = "../src/native_sync_recovery/resume_ambiguous.rs"]
mod resume_ambiguous;
```

Then `CARGO_BUILD_JOBS=2 cargo +1.100.1 test --manifest-path rust-core/Cargo.toml --locked --offline --test workflow_a17_ambiguous_resume -- --test-threads=1`.
Run rustfmt with pinned toolchain before integration. No default or installed
ordinary workflow qualification is asserted by these tests.
