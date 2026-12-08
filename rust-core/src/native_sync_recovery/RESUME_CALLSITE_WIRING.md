# A17 ordinary known-ID resume call-site wiring

Public base `1ef3aa82b54915badcdf8c6ec9b31b61d361738c` plus
`A17-ordinary-resume-1ef3aa8.patch` (SHA-256
`9991f90549b0bfc06c12e25260acdf83b6dfa53b9546f1a8736cf936b981f5de`).
Unpublished leader changes were not inspected or replaced. Apply these hunks
selectively if the leader has moved the ordinary dispatcher/ready-link writer.

The ordinary Python `_process_scoped` intercepts first-publication known-ID
ambiguous restarts **before** snapshot migration, terminal recovery or upload
selection. It invokes `resume_known_source`, which has no mutation-capable
provider API. On missing/unproved evidence it raises the caller's existing
`_DispatchDeferred` path; no portable upload fallback. A successful handoff
returns with `cleanup` durable and leaves ordinary cleanup to the next dispatch.
Known-ID recovery of replacements/predecessors, ID-less adoption, fresh sends,
normal ready jobs and Docs/cold-plan work are not changed by this increment.

## Leader-owned session connection

At ordinary `SyncEngine` construction, pass `authenticated_resume_session=`
with a factory that **borrows the already authenticated provider session**
for this owner/drain. It must not log in, refresh into another account, infer a
subject from email, acquire another archive fence, or grant send authority.
It returns an async context manager holding that same session through the
existing sealed ready-link writer's durable readback. The existing production
adapter/leader owns implementation of this read-only capability:

* `session.identity()` returns the live, previously authenticated identity
  `{issuer, subject, notebook, account_email}`. `subject` is the stable provider
  subject, not the mutable email. The same identity is returned after reads.
* `await session.read_inventory()` returns `{complete: true, session: identity,
  sources: [{id,title,ready}, ...]}` only for a complete current authenticated
  inventory; no partial/truncated listings may claim completeness.
* `await session.read_source_text(source_id)` returns `{session: identity,
  text: exact_text}` from that same session. Neither callback may send, register,
  delete, or otherwise mutate remote state.

This is a call-site capability interface, not new transport/authentication.
The pinned public baseline does not expose a previously authenticated stable
subject or durable per-attempt binding; therefore the factory defaults to
`None` and the scoped ambiguous restart holds instead of inventing identity.
The leader must supply the capability from its integrated owner, and its claim
transaction must already persist the exact FAST-03 binding marker. Do not
backfill historical attempts. If integrated marker encoding differs, adapt
explicitly with the leader; do not infer binding from current settings.

## Atomic linkage

The existing `--link-sync-ready` private memfd command accepts version 2 only
with the resume proof; v1 packets and the existing adoption followup remain
unchanged. The trusted parent compares actual fetched bytes with the stored
snapshot, then sends the digest (not unbounded raw text), complete unique IDs,
exact target facts and session identities. It checks job/marker/snapshot/settings
again after observation and keeps the borrowed session pinned through readback.
The existing owner_transaction checks the private archive, inode and inherited
publisher flock. Inside that transaction the existing writer validates the
original row, snapshot and map; A17 `prepare_sealed` reuses `prepare` and its
strict marker/ownership/phase guard; then the existing three ready-link writes
run unchanged in the **same transaction**. No standalone adopted ready, no
independently committed phase repair, and no clearing `finalize_uncertain`
except with atomic receipt/mapping/cleanup. A rollback removes all writes; a
lost reply is handled by the existing exact durable readback, including full
snapshot SHA for v2. A reopened cleanup row never re-enters this call site.

No new executable or alternate upload command. The existing v1 ready-link and
adopt-retained APIs remain for other lanes; leader must preserve its independent
fresh-inventory guard and binding checks there. A17 does not change cleanup or
fresh claim/registration/body paths. The earlier candidate module is included
by the ready-link writer; its test child name is now derived from module_path
so its restart test works when nested in that binary.

## Verification

`python3 rust-core/src/native_sync_recovery/resume_callsite_probe.py -v` tests
actual parent capture, marker/session checks, callback ordering, exact content,
duplicates, rebind and one writer handoff with a synthetic adapter and stubbed
writer/fence. It is not a Rust executable, SDK or installed route test. Cargo
and rustfmt are absent in the worker; Rust compilation, the new v2 wire and
combined ordinary route are not run here. Leader builds the integrated code
as part of its combined validation, not a separate A17 acceptance gate.
