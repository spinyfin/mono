# Example design

A design with a generated implementation plan.

## Proposed implementation task breakdown

Breakdown size: 2 entries (1 in-scope, 1 deferred) — Storage first. Then the CLI.

### Add storage

Implement storage.

Task kind: project_task

Major deliverables:

1. Implement the feature
2. Verify the behavior

Likely changed files:

- `src/storage.rs`
- `tests/*.rs` (~2 files)

Estimated size: ~3 files / ~250 changed lines

Generated deletions: ~50 lines (old/Cargo.lock)

Reasoning: Keep the change independently reviewable.

Scope: in-scope

Effort: small

Dependencies: none

### Wire the CLI

Implement cli.

Task kind: project_task

Major deliverables:

1. Implement the feature
2. Verify the behavior

Likely changed files:

- `src/cli.rs`
- `tests/*.rs` (~2 files)

Estimated size: ~3 files / ~250 changed lines

Reasoning: Keep the change independently reviewable.

Scope: deferred (future / not a v1 blocker)

Effort: small

Dependencies: Add storage

Dependencies involving existing tasks:

- existing-task depends on Wire the CLI

Non-blocking merge-order hints:

- Add storage / Wire the CLI: Shared integration coverage.
