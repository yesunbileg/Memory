# A17 authenticated fresh Markdown claim boundary

Public base `1ef3aa82b54915badcdf8c6ec9b31b61d361738c`, compatible with the
marker format in the earlier A17 resume and call-site artifacts. Later leader
changes are not available to this worker. Merge only the named fresh-claim and
registration-guard hunks. No resume writer, TUI, transport, SDK authentication
flow or upload dispatch is changed by this patch.

## What the pinned adapter can prove

Memory `pyproject.toml` pins `notebooklm-py==0.8.6` (blob
`0b0107cc99516182a7c8792f4aada5abf09f092d`). `src/ai_memory/notebook.py` (blob
`31caab555acc5deca0dabe325a6ab8f727b7b89b`) `_inspect_notebook` calls
`client.get_account_email()`, lists the requested notebook, and tries to obtain
its details and owner/editor role. The stored identity is `{id,title,account,
role,can_write,checked_at}`. A role and notebook identifier are not a stable
account subject.

Read-only source review of `teng-lin/notebooklm-py` tag `v0.8.6`:

* `src/notebooklm/client.py`, blob `692e3eff59b2cb7b3e78747d6a6ce60c3ca9cd5f`,
  lines 1057–1112: public `get_account_authuser()` is a routing index and
  `get_account_email()` first consults in-memory or persisted metadata, then
  optional email discovery. Neither supplies a verified subject.
* `src/notebooklm/_auth/tokens.py`, blob `9609fb49df1fcfcbe6008e160586fc89f617922f`,
  account routing fields are `authuser` and `account_email`.
* `src/notebooklm/_auth/storage.py`, blob `f93ce679bedbb2c3d71e244a7355d00e9ed6c093`,
  lines 914–945: `resolve_account_identity()` returns persisted email/authuser.
* `src/notebooklm/_auth/account.py`, blob `c6505fbb736a139e613098f66924af0505369b0f`,
  lines 48–103: account probe extracts email only. No new probe is invoked.

The inspected public interfaces do not provide a documented stable verified
subject for the *same* NotebookLM publishing session. Email can be cached and
can change; authuser can reorder. Notebook identity, storage path, account
email, guessed subject, hash of email and a separately authenticated unrelated
OAuth session are not sufficient. `NotebookLMAdapter.authenticated_claim_session`
therefore returns `None` without reading credentials or calling a provider.
This is not an assertion that no identity service could ever provide evidence.
The leader/provider owner must supply an authorized, independently verified,
same-session issuer/subject binding or keep this lane held. Do not inspect
cookies, scrape internal identity fields, or add undocumented endpoints.

## Existing fresh claim, version 2

`capture_attempt_binding(store, session, adapter, job, raw, sha, notebook_id,
inventory)` builds an in-process capability only. The `session` is borrowed
from the trusted existing authenticated owner; `identity()` is the same dict
shape used by the A17 resume call site `{issuer,subject,notebook,account_email}`.
The new synchronous `owns_upload_adapter(adapter)` must attest that this exact
adapter object will use that same already-authenticated pinned session for the
whole claim, tracked registration, body and settlement. Both methods are
read-only, network-free; no reauthentication, account-changing refresh or
session substitution is allowed. This is a trusted internal capability, not a
cryptographic verifier of arbitrary dictionaries or a new login mechanism.

The same owner supplies its current complete, uniquely identified inventory
as `{complete: true, session: identity, sources: [{id,...}, ...]}`. The prior
IDs passed to the existing claim must exactly equal that listing (including
order); a partial or different-session listing cannot produce a bound claim.
The archive publisher lock must already be held before reading binding or
inventory, and remain held through the whole lease. An existing
`archive_instance_id` is required (use the existing Store initialization
contract, not a backfilled historical marker). Validate current
`notebook_identity` account/notebook/write access against the proved session,
not the reverse. Only fresh first-publication Markdown, masking policy 3 and
exact current immutable snapshot are eligible. The Python parent never writes
the marker. It refuses stale markers, scope expiry and changed job/settings.

Leader integration at the existing fresh claim site (not a new send route):

```python
# Inside the already-held owner and verified session scope, using the exact
# approved bytes and existing preflight inventory from that same session:
binding = capture_attempt_binding(store, session, adapter, job, raw, sha,
                                  notebook_id, inventory)
# Always pass this argument, even if binding is None (explicit HOLD).
with claim_markdown(store, job, raw, sha, old, prior, notebook_id, pool,
                    attempt_binding=binding) as lease:
    # Existing caller handles False as deferred. Only a confirmed existing
    # MarkdownLease is eligible for its original tracked callback/body flow.
    # Do not introduce a second SDK call, body permit or portable fallback.
    ...
```

Do not enable ordinary A17 routing simply by constructing this class; the
verified owner must actually guarantee identity throughout the existing SDK
callback/body. The pinned adapter cannot do so. The existing unmodified call
sites omitting the keyword retain v1 behavior for unbound legacy claims; they
are NOT authenticated v2 producers and cannot create a marker. When integrating
A17, the fresh dispatcher must supply the keyword explicitly, not silently
omit it on missing evidence. Existing historical unresolved attempts without
markers hold; never synthesize their identity from today's settings. An old
job with a retained marker cannot be reclaimed by either v1 or v2; explicit
terminal attempt retirement/retry policy belongs to A02. No automatic marker
replacement/deletion is introduced.

The bound path sends a v2 packet over the existing sealed
`--claim-markdown-upload` memfd. The same owner transaction validates exact
raw settings and the marker fields against the approved claim, checks absence
of the marker, performs the existing `pending -> uploading` update and inserts
`markdown-attempt-binding:<job_id>` with the earlier resume-compatible JSON
schema. The two writes commit together; conflicts/failure drop the transaction.
The marker persists through ambiguity and is not cleared by settlement.

The existing live `after_claim` registration writer receives the immutable
binding from that claim, validates marker/settings inside the same transaction
that records the provider ID before body. Standalone v1 registration cannot
attach a new ID to a marked attempt. The existing Python durable readback is
additionally fenced by the original active lease, scope, exact snapshot and
identity; repeated bound callbacks return explicit conflict instead of letting
a lost-ACK readback authorize a second body. The existing `finish_body` writer
checks the same marker and raw binding before its ordinary transition. Bound
claims cannot reuse a paired legacy writer slot. No marker or upload permit
is minted on restart. `processing/finalize_uncertain` remains untouched by
this change except the existing body-failure settlement; only ready-link may
clear it atomically. Marker identity is durable, but session authentication
itself remains the provider owner's responsibility.

## Validation and integration

Worker command: `python3 rust-core/src/native_sync_recovery/claim_binding_probe.py -v`.
Eight synthetic parent capability tests, real pinned v3 schema and real pinned
archive lock, fixture simulates commit for post-commit guard checks. They are
not SDK, Rust process, crash, installed-route or live acceptance tests. Two
Rust unit tests exercise marker insert rollback/conflict and binding checks;
not compiled in this worker. Build together with other integrated changes,
using the pinned toolchain (e.g. `CARGO_BUILD_JOBS=2 cargo +1.100.1 test
--manifest-path rust-core/Cargo.toml --locked --offline --bin
memory-rust-sync-clock claim_attempt_binding`). No full clone or Rust toolchain
was available here; only exact connector source hunks and synthetic fixtures.
The leader must integrate the small `after_claim` signature change with any
unpublished callers, preserve existing ready/adopted inventory guard and
supply the real verified session from the provider owner before live routing.
