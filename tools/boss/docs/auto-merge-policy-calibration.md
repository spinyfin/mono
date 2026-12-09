# Initial automatic-merge policy calibration

Date: December 8, 2026 (America/Chicago); collected December 9, 2026 UTC.

The proposed policy remains **observe-only**. The ceilings of **1–8 files and at most 200 additions plus deletions** are conservative review-surface bounds, not proven safety thresholds. This replay measures potential coverage, not authorization to merge or regression risk. The leaf crate has no engine consumers or merge side effects. Activation requires the owner to merge an enforce-mode policy and enable the runtime switch after engine integration, backend head-binding validation, and acceptance evidence are complete.

## Sample and reproducibility

The sample contains 983 PRs in `spinyfin/mono` created during the 30 UTC calendar days from November 9 through December 8, 2026, inclusive, across all PR states. Selection is by creation time, not merge time. Older PRs updated or merged during this window are not included. The search was collected around midnight UTC, so late indexing or concurrent publication can omit PRs; this is the available sample, not a claim of a transactional repository census.

Collection used the existing authenticated GitHub CLI:

```sh
gh pr list -R spinyfin/mono --state all --search 'created:>=2026-11-08 created:<2026-12-09' --limit 1000 --json number,createdAt,additions,deletions,changedFiles
gh api 'repos/spinyfin/mono/pulls/<number>/files?per_page=100'
```

The initial query returned 986 entries, below the 1,000-result search cap. Filtering out the three November 8 entries produced the 983-entry window. File inventories were collected for all 189 PRs within both size ceilings. Each returned inventory matched its summary's file count and additions-plus-deletions total; none required a second page. PRs already excluded by size did not require path collection.

Frozen evidence lives beside the crate:

- [Size tuples](../engine/auto-merge-policy/fixtures/size-distribution-2026-12-08.json): each tuple is `[PR number, changed files, additions, deletions]`.
- Inventories ([part 1](../engine/auto-merge-policy/fixtures/calibration-2026-12-08-part1.json), [part 2](../engine/auto-merge-policy/fixtures/calibration-2026-12-08-part2.json), [part 3](../engine/auto-merge-policy/fixtures/calibration-2026-12-08-part3.json), [part 4](../engine/auto-merge-policy/fixtures/calibration-2026-12-08-part4.json)): PR number, current and previous paths, change status, and line counts. The four files keep each formatted fixture within the repository file-size limit.
- [Replay tests](../engine/auto-merge-policy/tests/calibration.rs): verify the distribution, cohort membership, overlapping exclusion counts, and exact size/path-only match list using the production evaluator.

The snapshots deliberately omit patches, titles, descriptions, and conversations. GitHub file inventories alone do not establish regular-file modes, generated status, full patch coverage, or unchanged comparison identities before and after collection. These fields are recorded as unknown/incomplete, not invented positive evidence. Historical root effort, repair ancestry, final-head review, CI, writer state, and owner controls are also unavailable in this sample.

Run the frozen replay through Bazel's test sandbox:

```sh
bazel test //tools/boss/engine/auto-merge-policy:calibration_test --test_output=all --test_arg=--nocapture
```

The evaluated policy identity is `sha256:f4bdf8be28e026248b7995cf366d44f38d727e39cabc2438b4879a52d02f2839`, with friendly criteria version `2026-12-08.initial`. The digest covers exact policy bytes, including whitespace. A later policy change requires a new calibration interpretation; the frozen evidence remains unchanged.

## Distribution and exclusions

Percentiles use the nearest-rank method. Lines count additions plus deletions, never net additions; no generated, whitespace, test, documentation, or lockfile discount is applied.

| Measure       | 25th percentile | Median | 75th percentile | 90th percentile | 95th percentile | Maximum |
| ------------- | --------------: | -----: | --------------: | --------------: | --------------: | ------: |
| Changed files |               6 |     12 |              22 |              29 |              30 |     341 |
| Changed lines |             268 |    674 |           1,682 |           3,029 |           4,140 | 223,892 |

| Size result                                      |    PR count |
| ------------------------------------------------ | ----------: |
| More than 8 files                                |         622 |
| More than 200 changed lines                      |         779 |
| Exceed both ceilings (overlap of preceding rows) |         608 |
| Empty inventory                                  |           1 |
| Pass both size ceilings and are nonempty         | 189 (19.2%) |
| Excluded by size or empty inventory              | 794 (80.8%) |

Among the 189 size-qualified inventories, exclusion counts overlap:

| Inventory exclusion                         | PR count |
| ------------------------------------------- | -------: |
| At least one denied path                    |      141 |
| At least one unlisted path                  |       65 |
| Rename or deletion                          |        2 |
| Missing comparison-completeness attestation |      189 |
| Missing patch-completeness attestation      |      189 |
| Unknown file-kind evidence                  |      189 |

Ignoring only the three explicitly unavailable evidence classes yields **22 size/path/change-only matches** (11.6% of size-qualified PRs; 2.2% of the whole sample). Their path categories are seven documentation-only, two dashboard-only, and thirteen containing app source paths, often with tests. Source-path matches do not establish comment-only edits, and dashboard-path matches do not establish presentation-only edits. No content or semantic eligibility is inferred from these categories.

For audit, those PR numbers are 4452, 4393, 4372, 4352, 4327, 4293, 4266, 4245, 4221, 4210, 4209, 4205, 4196, 4143, 4113, 4079, 3990, 3931, 3892, 3698, 3542, and 3540. The complete evaluator reports **manual required for all 189 replayed inventories**, because their missing evidence cannot authorize a pass. The 22 are candidates for further inspection only, not historical auto-merge candidates.

## Rationale and activation evidence

Eight files excludes most broad changes while allowing a focused change with companion tests or documentation. Two hundred added-plus-deleted lines restricts the amount of content to understand and prevents deletion-heavy changes from looking small. The ceilings together retain roughly one fifth of this sample before paths; the narrow allowlist reduces that to roughly one fiftieth before content and readiness. This establishes an intentionally limited initial coverage envelope. It does not establish that a larger change is dangerous or that a smaller change is safe.

Retain the proposed ceilings in observe mode. Before enforcement, collect complete, stable comparisons for current PRs; apply category-specific content checks; record semantic judgments, exact-head review/CI, repair history, writers, owner controls, and backend head binding. The owner should review both accepted and rejected observations, including misleading comments, operational Markdown, weakened tests, and dashboard query changes. Measure actual correction/revert outcomes with complete observation windows before arguing that thresholds are safe or should expand.

## Crate contract

`Policy::parse` rejects absent/malformed policy, unknown fields and category kinds, unsupported schema versions, invalid globs, empty required rules, duplicate categories, and duplicate allow patterns. Different globs that overlap across categories fail closed when a path matches both. Paths are case-sensitive and anchored; `*` cannot cross a slash, while `**` can match zero or more components. Noncanonical paths, including traversal and backslashes, are rejected instead of normalized into an allowed path. Denies take precedence, including on the previous path of a rename.

`evaluate_inventory` is the historical inventory prefilter. `evaluate` additionally checks root kind, effort, and known repair history. Results carry a mode, exact policy digest, sorted categories, and sorted/deduplicated typed reasons. Unknown facts cannot become defaults that pass. A positive result is named `EligibleForFurtherReview`: callers still owe content analysis and every mandatory engine admission gate. Neither observe nor enforce mode changes that contract. Policy bytes and the validated document are read-only; the future loader owns default-branch provenance and freshness.

Boundary tests cover inclusive ceilings, deletion-heavy changes, overflow, empty/duplicate inventories, root-relative globs, deny precedence, old rename paths, unsupported file kinds, missing patches, unknown effort/history, malformed policy/input, ambiguous categories, deterministic ordering, and policy digest changes without version bumps. Existing `serde_json`, `globset`, `sha2`, and repository builder/error conventions are reused; the crate has no engine or database dependency.
