# Exclusive archive writer: deployment gate

The current rehearsal does not change normal CLI routing. It exercises
the existing backup, detached Rust import and ordinary show commands against
synthetic archives with a separate copy identity and one process lease.
A surviving holder with an open Python Store prevents authority changes, and
killing that enrolled process releases the lease. A controlled Rust write
then preserves the chosen new inode/identity and commits the transcript
suffix and revision together. Rollback is permitted in the fixture only
when both states still match the unchanged cutover checkpoint.

A publisher that dies while preparing a detached copy cannot promote it:
even if its Rust child commits the isolated SQLite stage, the old route and
the original input remain intact. The next run uses a new stage and never
reuses the unknown result. If a new routed write was acknowledged, preserve
the new archive and reconcile; do not repoint to the older copy.

The inherited lease is advisory. The negative test keeps an unenrolled
legacy Store open, takes the lease anyway, and proves the old Store can
still write its prior inode. SQLite lock acquisition, a private directory
under the **same UID**, or a schema version marker cannot revoke a writable
handle. Separate identity stops that handle from writing the new inode, but
does not stop it from accepting old-archive work.

Do not make Rust the default writer from this evidence alone. First:

1. Stop every archive writer, including collectors, native hooks, background
   sync and any helper that can reopen SQLite. Prove the enrolled leases
   are drained, and shut down or isolate clients that are not enrolled.
2. Ensure all normal user entry points go through the single owner and deny
   direct writes to the selected archive with an enforced service/UID or
   equivalent OS boundary. The owner namespace must not leave an existing
   legacy process with the same access. Establish this before publishing the
   new identity.
3. Under that boundary, revalidate the latest old state, publish a new private
   identity with no old-inode alias, and verify recovery on a portable copy.
   If the stop/access boundary cannot be independently verified, refuse the
   cutover rather than infer exclusivity from an advisory lock.
4. Verify accepted/ambiguous write reconciliation and downgrade behavior with
   the normal installed launcher. Keep the original immutable checkpoint.
   No automatic rollback may discard acknowledged new state.

The test suite verifies process death and local filesystem atomic replacement,
not sudden power failure, arbitrary writers, or deployment on the user's host.
