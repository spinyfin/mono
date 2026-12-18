# Cube integration for divergence repair

Post-merge review of [PR #5187](https://github.com/spinyfin/mono/pull/5187)
identified a missing Cube entry path. Boss can repair divergence when invoked,
but Cube's `workspace local-rebase` calls Boss only when its conflict listing
contains `conflicts=true`. A differing divergent copy can rebase cleanly,
particularly with jj 0.26, so successful file resolution alone does not prove
that branch ancestry has unique change identities.

The Cube implementation belongs in its owning scope and is not delivered by
the Boss repair. The required follow-up is:

- In `tools/cube/src/app/workspace_local_rebase.rs`, invoke the Boss resolver
  whenever it is available in a Boss session, or detect divergent branch
  ancestry independently of file conflicts and invoke it then.
- Preserve the live `conflict_divergence_repair` switch. If repair is disabled
  or unavailable, report unresolved divergence instead of returning success.
- After repair, verify that the branch ancestry contains no same-change copies.
- Add real-jj integration tests for jj 0.26 and 0.46: construct a differing
  divergent copy, rebase it without file conflicts through Cube, and assert
  both patches survive and branch ancestry contains no same-change copies.
  Cover disabled and unavailable repair as unsuccessful outcomes that retain
  the original history.

This remainder was submitted as a later-work candidate for review; it is not
an implemented Cube fix or an automatically created task.
