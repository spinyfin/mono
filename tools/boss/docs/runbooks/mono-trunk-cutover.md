# Mono Trunk Merge Queue: Setup, Cutover, Validation, and Rollback

This runbook covers moving `spinyfin/mono` from GitHub's native merge queue to Trunk's merge queue (`trunk.io`) under Boss: configuring Trunk in the existing `flunge` Trunk org, applying the required `trunk-temp/*` Buildkite filter on `flunge/mono`, replacing mono's GitHub ruleset, flipping Boss's per-product merge mechanism, validating with one real merge and one deliberate eviction, emergency bypass, and symmetric rollback.

- **Investigation:** [`mono-merge-queue-github-to-trunk-2026-10-14.md`](../investigations/mono-merge-queue-github-to-trunk-2026-10-14.md)
- **Architecture:** [`trunk-merge-queue-integration-queue-backed-merges-merging-ui.md`](../designs/trunk-merge-queue-integration-queue-backed-merges-merging-ui.md)
- **Flunge references:** [`flunge-trunk-enforcement-flip.md`](flunge-trunk-enforcement-flip.md), [`trunk-merge-queue-pre-enforcement-validation.md`](trunk-merge-queue-pre-enforcement-validation.md)
- **Required-check contract:** [`.buildkite/REQUIRED_CHECKS.md`](../../../../.buildkite/REQUIRED_CHECKS.md)

**This runbook is executed by the repo admin / repo owner.** It requires admin access on the `spinyfin` GitHub organisation, pipeline write access on Buildkite `flunge/mono`, access to the Trunk web app, and production Boss CLI/app access.

---

## Prerequisites and current-state assumptions

1. **Single Trunk org (confirmed 2026-12-02) and eviction-evidence prerequisite.** `spinyfin/mono` joins the existing `flunge` Trunk org and reuses the single org-level Trunk API token Boss already stores in the OS Keychain (`dev.spinyfin.boss.trunk` / `api-token@trunk.io`, or `BOSS_TRUNK_API_TOKEN`). Queue polling and org-token auth require no Boss change, **but eviction-evidence lookup has a known multi-repo gap**: [`find_trunk_merge_eviction_build`](../../engine/ci-log-reader/src/lib.rs) searches `bk api /builds` org-wide and matches solely on the `trunk-merge/pr-<N>/` branch prefix without filtering by pipeline or repository, and [`CliEvictionEvidence::failing_construction_build`](../../engine/merge-poller/src/trunk_queue_poller.rs) passes only the PR number. Because `mono` and `flunge` share the `flunge` Buildkite org and GitHub PR numbers are repo-local, running both repos on Trunk concurrently risks attaching a failed build from the wrong repo to a `ci-fix` worker. **Recommended pre-cutover Boss prerequisite:** scope `TrunkEvictionEvidence` and `find_trunk_merge_eviction_build` by repository/pipeline before enabling Trunk on `mono` alongside `flunge` (or apply the manual mitigation in §7 until that fix lands).
2. **Mono repo preparation PR is merged on `main`.** Checkleft must already carry generic `trunk-<kind>/pr-<N>/` PR-number recovery so PR-description bypass directives and `boss-ism/pr-text-leakage` scan on `trunk-merge/*` construction branches.
3. **Required checks stay identical.** All three `buildkite/mono/*` commit statuses remain required on both GitHub branch protection (PR head) and Trunk's `main` merge queue (construction branches):
   - `buildkite/mono/bazel-build-test`
   - `buildkite/mono/mac-app-build`
   - `buildkite/mono/checks`
4. **Required `trunk-temp/*` Buildkite filter on `flunge/mono` (correctness, not capacity).** Trunk's FAQ ([Common problems](https://docs.trunk.io/merge-queue/reference/common-problems)) says `trunk-temp/*` branches are intermediate assembly branches that CI must ignore; Trunk waits only on required statuses from its draft test PRs or `trunk-merge/**` pushes. A `trunk-temp/*` build shares the construction commit with the gating `trunk-merge/*` build, so it overwrites the same three `buildkite/mono/*` GitHub commit statuses (last-writer-wins). That happened on flunge's `flunge-ci` pipeline on 2026-12-02: a flaky `trunk-temp/*` failure overwrote a passing `trunk-merge/*` status and Trunk ejected a PR whose real merge build had passed. Apply the same pipeline-level filter to `flunge/mono` **before Trunk starts testing any mono PR** (§4 step 3). Skipped, empty, or in-pipeline early-exit builds are not substitutes — they still post those statuses. Do not treat this as an optional follow-up "if `macos-arm64` backs up".
5. **How `.buildkite/pipeline.yml` behaves on Trunk branches today (owner decision required).** `.buildkite/pipeline.yml` runs `bazel-build-test` and `checks` on every branch the pipeline actually builds. After the §4 step 3 filter, that is every branch except `trunk-temp/*`. For `mac-app-build`, `pipeline.yml` runs the static full step only on `main`, `gh-readonly-queue/*`, `release*`, and tags, and routes all other built branches — including `trunk-merge/*` and `trunk-conflict-investigation/*` — through `mac-app-build-decide`. On a Trunk construction branch, `mac-app-build-decide` still guarantees `buildkite/mono/mac-app-build` is reported, but it uploads `pipeline-mac-app-build-skipped.yml` (a skipped pass) whenever no macOS/installer/engine/CI input changed (uploading `pipeline-mac-app-build.yml` only when inputs changed or `merge-base` is unreachable). **This makes the Trunk merge-queue gate weaker than today's GitHub merge queue**, where `gh-readonly-queue/*` always runs the full `mac-app-build` step. Before cutover, the repo owner should decide between:
   - **Accepting the `mac-app-build-decide` path on `trunk-merge/*`** (no `.buildkite/pipeline.yml` change needed, with the caveat that non-macOS/engine changes report `buildkite/mono/mac-app-build` as a skipped pass in the queue), or
   - **Preserving full-step parity in a `.buildkite/pipeline.yml` follow-up** by adding `|| build.branch =~ /^trunk-merge\//` to the static `mac-app-build` step's `if` condition and `&& build.branch !~ /^trunk-merge\//` to `mac-app-build-decide`'s negated `if` condition.
     Note also that `.buildkite/steps/mac-app-build.sh` skips `Boss.app` assembly only for `gh-readonly-queue/*` and PR builds (`BUILDKITE_PULL_REQUEST != "false"`), so whenever `mac-app-build` does run on a Trunk branch it currently runs with full `Boss.app` assembly.
6. **Caveat on `boss engine trunk status`.** The live `getQueue` smoke check in [`tools/boss/engine/app/src/app/trunk_auth.rs`](../../engine/app/src/app/trunk_auth.rs) probes only the first `trunk_queue`-mechanism product it finds. With `flunge` already configured, a green `boss engine trunk status` confirms the org token works against `flunge`, not that `spinyfin/mono`'s queue is reachable — real validation of mono comes from §4 step 8.

---

## 1. Trunk setup

Perform these steps in GitHub (organisation settings for `spinyfin`) and the Trunk web app:

1. **Install the Trunk.io GitHub App** (app id `120106`, slug `trunk-io`) on the `spinyfin` organisation, granting it access to `spinyfin/mono`. This is the same app exempted on `brianduff/flunge`, so Trunk merges using the same bot identity.
2. **Add `spinyfin/mono` to the existing `flunge` Trunk org** in the Trunk web app.
3. **Create a merge queue on `main` for `spinyfin/mono`:**
   - **Required statuses (exact names):**
     - `buildkite/mono/bazel-build-test`
     - `buildkite/mono/mac-app-build`
     - `buildkite/mono/checks`
   - **Merge method:** squash (matching mono's ruleset, which allows squash only).
   - **Batching, concurrency, and timeouts:** start with Trunk's defaults. Note that `bazel-build-test` plus `mac-app-build` wall time bounds queue throughput, and if Trunk batching is enabled, checkleft's `merge-base(origin/main, HEAD)` diff on a batched construction branch can include an earlier batched PR's files (safe as a gate, but can mis-attribute `change/file-count` or `changed_lines_only` findings — disable batching in Trunk if that occurs).
4. **Confirm the org-level API token.** Because `spinyfin/mono` joins the existing `flunge` Trunk org, the token already stored in Boss needs no change. Only if a new org token is issued for any reason, update it with `boss engine trunk set-token` (reading from stdin) and re-check `boss engine trunk status`.

---

## 2. GitHub rulesets and branch protection on `spinyfin/mono`

Do not apply these edits until the GitHub merge queue is drained (§4 step 5).

Snapshot current state before editing:

```sh
gh api repos/spinyfin/mono/rules/branches/main
gh api repos/spinyfin/mono/branches/main/protection
```

Target state (mirroring `brianduff/flunge`'s verified ruleset configuration):

1. **Remove the `merge_queue` rule** from mono's "Merge Queue" ruleset (or replace the ruleset). This disables GitHub's native merge queue.
2. **Add an `update` rule** (restrict updates to `main`) alongside the existing `deletion` and `non_fast_forward` rules, with the **Trunk.io GitHub App (`trunk-io`, app id `120106`) as the sole exempt bypass actor**. This is the actual enforcement: only Trunk can move `main`.
3. **Keep the `pull_request` rule** (squash only, 0 approvals). Trunk merges through the PR, so this remains compatible and prevents direct commits to `main` even if the `update` restriction is ever loosened.
4. **Keep the three required status checks on `main` with `strict: false`** (`buildkite/mono/bazel-build-test`, `buildkite/mono/mac-app-build`, `buildkite/mono/checks`). "Require branches to be up to date before merging" must stay **off**: the Trunk queue owns freshness, and leaving it on double-serializes merges and can wedge the queue.
5. **Keep the ruleset scoped to `~DEFAULT_BRANCH` only**, so Trunk's `trunk-merge/*`, `trunk-temp/*`, and `trunk-conflict-investigation/*` working branches remain unencumbered.
6. **Repository merge settings:** keep squash merges allowed; allow auto-merge and delete-branch-on-merge are unaffected.

Re-run both `gh api` snapshots above after saving to verify the active ruleset and required status checks match target state.

---

## 3. Boss product flip

Run only **after** §1 and §2 are complete, the §4 step 3 `trunk-temp/*` filter has been applied and read back, and no mono card remains in Boss's Merging lane (§4 step 5):

```sh
boss product set-merge-mechanism <mono-product-slug> --mechanism trunk_queue
boss engine trunk status
```

(Confirm the exact product slug first with `boss product list` if unsure.)

**Misconfiguration backstops (why ordering matters):**

- Flipping the GitHub ruleset before flipping Boss is safe and loud: `direct` merges fail with a push-restriction error, which [`tools/boss/engine/core/src/merge_mechanism.rs`](../../engine/core/src/merge_mechanism.rs) upgrades to a `direct_merge_push_restriction` attention item naming the fix.
- Flipping Boss before replacing the ruleset lets Trunk accept a submit that it cannot merge while GitHub's native `merge_queue` rule still owns `main`, surfacing as an eviction or stuck `not_ready` entry.

Follow the order in §4 (ruleset first, then Boss flip) to avoid both.

---

## 4. Cutover sequence

Execute these steps in order:

1. **Confirm the mono prep PR is merged on `main`.** Checkleft's `trunk-<kind>/pr-<N>/` PR-number recovery is inert until a `trunk-*` branch builds.
2. **Complete Trunk setup (§1).** While GitHub's native `merge_queue` rule still owns `main`, Trunk is inert as long as nothing is submitted to the Trunk queue. Do not submit any PR to Trunk yet.
3. **Apply the required `trunk-temp/*` filter on `flunge/mono` before Trunk tests any mono PR.** Do **not** change these settings from a worker session; a pipeline admin applies them. This is the same pair of values applied to flunge's `flunge-ci` pipeline via the Buildkite REST API on 2026-12-02:
   - `branch_configuration` = `* !trunk-temp/*`
   - GitHub provider settings: `pull_request_branch_filter_enabled` = `true`, `pull_request_branch_filter_configuration` = `* !trunk-temp/*`
   - Leave every other pipeline setting unchanged (branch builds, pull-request builds, and GitHub commit-status publishing stay on). Do **not** exclude `trunk-conflict-investigation/*`.
   - Skipped, empty, or in-pipeline early-exit builds are **not** acceptable substitutes: they still post `buildkite/mono/*` statuses onto the shared construction commit.
   - Never create a manual or API build of a `trunk-temp/*` branch; Buildkite's branch filter does not block those.

   Apply and read back with `bk` configured for the `flunge` organization (payload is [`.buildkite/trunk-temp-branch-filter.json`](../../../../.buildkite/trunk-temp-branch-filter.json)):

   ```sh
   bk api /pipelines/mono --method PATCH --data "$(cat .buildkite/trunk-temp-branch-filter.json)"
   bk api /pipelines/mono | jq '{
     branch_configuration,
     pull_request_branch_filter_enabled: .provider.settings.pull_request_branch_filter_enabled,
     pull_request_branch_filter_configuration: .provider.settings.pull_request_branch_filter_configuration
   }'
   ```

   The read-back must show exactly the three values above. Committing the JSON file does not apply the settings.

4. **Pre-flight the CI shape without Trunk.** Push a throwaway branch named `trunk-merge/pr-<N>/preflight` (where `<N>` is a real open mono PR) to `spinyfin/mono` (this prefix is still built after the filter):
   - Confirm Buildkite starts a build automatically.
   - Check the `checks` step log for:
     - `classified CI scenario` = `PushToBranch` (confirming `BUILDKITE_PULL_REQUEST` is `"false"` rather than unset/falling to `Local`),
     - a plausible changed-file count, and
     - the PR-description surface resolving cleanly (not `not applicable`).
   - Confirm all three commit statuses (`buildkite/mono/bazel-build-test`, `buildkite/mono/mac-app-build`, `buildkite/mono/checks`) land on the commit.
   - Delete the throwaway `trunk-merge/pr-<N>/preflight` branch afterwards.
5. **Freeze merges in Boss and drain the GitHub queue.**
   - Stop clicking merge on mono cards in Boss.
   - Let any PRs currently `QUEUED` finish merging, or — if GitHub's native merge queue is stalled — dequeue them in the GitHub UI.
   - Wait until **no mono card remains in the Merging lane** in Boss. Each dequeue is observed by [`clear_github_merge_intent_on_observed_dequeue`](../../engine/merge-poller/src/merge_queue.rs) and clears the row's queue columns. Once mono is flipped to `trunk_queue`, the GitHub probe stops rewriting those columns, so flipping while a card is still marked queued would leave it stranded in Merging until its PR merged or closed.
6. **Replace the GitHub ruleset (§2).** Confirm with `gh api repos/spinyfin/mono/rules/branches/main` and `gh api repos/spinyfin/mono/branches/main/protection`.
7. **Flip the Boss product (§3).** Run `boss product set-merge-mechanism <mono-product-slug> --mechanism trunk_queue`.
8. **Validate end-to-end before re-enabling normal merging:**
   - **Check enforcement (optional quick check):** running `gh pr merge --auto --squash <pr-url>` on a throwaway PR must now fail with a push-restriction / rule-violation error.
   - **Validation merge (required):** click merge on one small, low-risk, green mono PR in Boss. Confirm:
     - the action reports `trunk_enqueued` ("Submitted to Trunk merge queue"),
     - the card moves into the **Merging** section of the Done column,
     - `MergeQueueBadge` progresses (`pending` / position → `Testing` → `Merging…`) at Hot-tier cadence, and
     - once Trunk merges the PR, Boss observes GitHub-side `merged` and moves the task to Done.
   - **First queue entry — `trunk-temp/*` filter (required):** on that first episode's construction commit SHA, confirm the filter held:
     - `bk api "/pipelines/mono/builds?commit=<construction-sha>"` lists a `trunk-merge/pr-<N>/...` build and **no** `trunk-temp/*` build.
     - The three GitHub statuses `buildkite/mono/bazel-build-test`, `buildkite/mono/mac-app-build`, and `buildkite/mono/checks` on that SHA have `target_url`s pointing at the `trunk-merge` build (not a `trunk-temp` build).
     - That `trunk-merge` build still ran all three required steps (`bazel-build-test`, `mac-app-build` or the `mac-app-build-decide` upload, and `checks`).
   - **Deliberate eviction (strongly recommended):** mono's three-status shape has not yet been exercised through Trunk eviction evidence. Use a scratch PR that **passes its own head-branch CI but fails against `main` on the construction branch** (a PR whose head CI fails is never admitted by Trunk). For example, merge a small commit to `main` that conflicts semantically with an assertion in the scratch PR (after the scratch PR's head CI is green), then click merge on the scratch PR in Boss. Confirm:
     - Trunk runs `trunk-merge/pr-<N>/<uuid>` and evicts the PR,
     - the card snaps back from Merging to Review with `blocked: ci_failure`,
     - Boss spawns a `ci-fix` revision (`failure_kind = 'trunk_queue_eviction'`) whose prompt cites a `https://buildkite.com/flunge/mono/builds/<build>#<job>` URL — explicitly verify the URL is under `flunge/mono` (not a colliding `flunge` build for the same PR number if the repo-scoping fix for [`find_trunk_merge_eviction_build`](../../engine/ci-log-reader/src/lib.rs) has not landed yet), and
     - pushing the fix causes Boss to auto-resubmit and land the PR cleanly.
9. **Re-enable merging.** Any mono PRs dequeued in step 5 need one merge click each in Boss to enter the Trunk queue.
10. **Optional Buildkite cleanup.** Once mono is steady on Trunk, the Buildkite pipeline's GitHub `merge_group` provider settings (`build_merge_group_checks_requested` and `cancel_when_merge_group_destroyed`, documented in [`.buildkite/README.md`](../../../../.buildkite/README.md)) can be turned off in **Pipeline Settings > GitHub > Merge queue checks**. Leaving them on is harmless since GitHub no longer emits `merge_group` events. Do **not** remove the `trunk-temp/*` filter as part of this cleanup.

---

## 5. Emergency bypass

Use this when a repo admin must land a change on `spinyfin/mono`'s `main` immediately without waiting for the Trunk queue (incident response, Trunk outage, etc.):

1. **Pause the `spinyfin/mono` queue first** in the Trunk web app (`PAUSED`) so Trunk does not race a direct merge.
2. **Temporarily exempt the admin** on the `main` ruleset's `update` rule in GitHub (`https://github.com/spinyfin/mono/settings/rules`) — prefer adding the single admin actor over removing the rule outright.
3. **Merge the emergency change** via `gh pr merge` (or a direct push if required).
4. **Restore the ruleset** immediately so only the Trunk.io app is exempt.
5. **Unpause the Trunk queue** (`RUNNING`).
6. **Boss reconciliation is automatic.** Terminal merge detection is GitHub-side, not Trunk-side: if the bypassed PR had an active `trunk_merge_intents` row, the merge poller observes GitHub `merged` on the next Hot-tier sweep (~15 s) and moves the task to Done.

---

## 6. Rollback

`boss product set-merge-mechanism <mono-product-slug> --mechanism direct` only updates `products.merge_mechanism`; it does **not** retire existing active `trunk_merge_intents` rows. [`list_active_trunk_merge_intents`](../../engine/work-db/src/trunk_merge_intents.rs) selects active intents independent of `merge_mechanism`, and [`TrunkQueuePoller`](../../engine/merge-poller/src/trunk_queue_poller.rs) continues probing and calling `submitPullRequest` for any intent in `boss:awaiting_resubmit` (evicted or mid-queue-conflict cards whose remediation finishes) even after the product is flipped back to `direct`. Freeze and drain/cancel all active mono Trunk intents **before** flipping `merge_mechanism` and restoring GitHub rules:

1. **Freeze merges and pause the Trunk queue.**
   - Stop clicking merge on mono cards in Boss.
   - Pause the `spinyfin/mono` queue in the Trunk web app (`PAUSED`) so Trunk does not start new merges while draining.
2. **Drain or cancel all active `spinyfin/mono` Trunk intents (including remediation / `boss:awaiting_resubmit`).**
   - Cancel any queued mono PRs using Trunk's supported cancellation workflow (cancel in the Trunk web app or comment `/trunk cancel` on the PR) and wait for `TrunkQueuePoller` to observe `cancelled` and retire each intent.
   - Check for mono cards currently in eviction or conflict remediation (`blocked: ci_failure`, conflict-resolution revisions, or `boss:awaiting_resubmit`). Do not let a remediation finish and auto-resubmit into Trunk after the flip: withdraw or cancel those entries via Trunk's cancellation workflow (or pause/stop in-flight remediation revisions before they land) so no `boss:awaiting_resubmit` intent remains active.
   - Verify that `spinyfin/mono` has **no active Trunk merge intents** before proceeding (no mono cards in Boss's Merging lane and no active mono `trunk_merge_intents` rows awaiting remediation or resubmit).
3. **Switch Boss back to `direct`:**

   ```sh
   boss product set-merge-mechanism <mono-product-slug> --mechanism direct
   ```

4. **Restore the GitHub ruleset:** remove the `update` rule and its Trunk bypass actor, and re-add the `merge_queue` rule with the previous parameters (squash, `ALLGREEN`, 5/5, 60-minute check timeout, 5-minute wait). If GitHub's native merge queue is the broken component, leave the `merge_queue` rule off for the interim: `direct` with no queue rule runs `gh pr merge --auto --squash` as soon as the three required checks are green.
5. **Leave the `flunge/mono` `trunk-temp/*` filter in place.** Keep `branch_configuration` and the GitHub pull-request branch filter at `* !trunk-temp/*`. The filter is harmless under GitHub's native merge queue (no `trunk-temp/*` branches exist) and remains required if Trunk is turned back on. If you must restore the previous unfiltered values, do that only after Trunk is no longer creating `trunk-temp/*` branches, and never create a manual or API build of a `trunk-temp/*` branch while those refs exist.
6. **Leave Trunk app, repo, and checkleft code in place.** Once all active `trunk_merge_intents` for `spinyfin/mono` have been retired and `merge_mechanism` + the GitHub ruleset are reverted, the Trunk app and checkleft code are inert, making re-enabling Trunk later straightforward.

**Residual limitation when Trunk is unavailable:** if rollback happens during a Trunk outage where Trunk's API cannot confirm cancellations, `TrunkQueuePoller` cannot retire active `trunk_merge_intents` (including `boss:withdraw` or `boss:awaiting_resubmit` rows) via Trunk until Trunk becomes reachable again. Those intents will continue to be polled (and an `awaiting_resubmit` intent will retry `submitPullRequest` once Trunk recovers) unless their PRs merge directly or close on GitHub — once a task reaches a terminal status on GitHub, `TrunkQueuePoller` retires its moot intent automatically on the next pass.

---

## 7. Operational notes and troubleshooting

- **Cross-repo eviction-evidence collision risk (`find_trunk_merge_eviction_build`).** Until [`find_trunk_merge_eviction_build`](../../engine/ci-log-reader/src/lib.rs) and `TrunkEvictionEvidence` are scoped by repository/pipeline, an org-wide `bk api /builds` lookup for `trunk-merge/pr-<N>/` can match a failed `flunge` build with the same PR number (or vice versa) and hand the wrong logs to a `ci-fix` worker. Until that Boss follow-up lands, inspect any `trunk_queue_eviction` `ci-fix` revision's cited Buildkite URL and verify it is under `https://buildkite.com/flunge/mono/` before trusting its diagnosis.
- **`mac-app-build` parity on `trunk-merge/*`.** As noted in Prerequisites item 5, `trunk-merge/*` branches currently route through `mac-app-build-decide` and can report `buildkite/mono/mac-app-build` as a skipped pass rather than running the full step. If full-step parity with `gh-readonly-queue/*` is desired, add `build.branch =~ /^trunk-merge\//` to the static `mac-app-build` step's `if` (and negate it on `mac-app-build-decide`) in `.buildkite/pipeline.yml`.
- **Three statuses, one eviction budget.** Trunk waits for all three `buildkite/mono/*` statuses on `trunk-merge/*`. A flake in any one of them causes an eviction and spends one `ci_attempt_budget` slot (default 3); Boss auto-resubmits after remediation rather than requiring a manual re-enqueue.
- **`trunk-temp/*` filter is required for correctness.** Do not "start by building everything" and add the filter only if `macos-arm64` backs up. All three required `buildkite/mono/*` statuses share a GitHub commit with the non-gating `trunk-temp/*` branch, so a later `trunk-temp/*` build overwrites the gating result the same way `buildkite/flunge-ci` did on 2026-12-02. The pipeline-level filter (§4 step 3) is the fix; skipped/empty/early-exit builds still post statuses and are not substitutes. Manual and API builds must never target `trunk-temp/*`. Remaining `macos-arm64` load on `trunk-merge/*` (full `Boss.app` assembly when `mac-app-build` actually runs) can still be reduced later by aligning `trunk-merge/*` with `gh-readonly-queue/*` in `.buildkite/steps/mac-app-build.sh`.
- **Rate limits.** `boss_trunk_client` honours integer-second `Retry-After` on HTTP 429. Watch for `trunk_queue_unreachable` attention items during the first week at mono's higher PR volume.
- **Bot comments.** `trunk-io[bot]` will comment on every mono PR (`/trunk merge` instructions). Workers must not run `/trunk merge` or `gh pr merge` themselves (enforced by worker rules and eviction prompts).
- **Card stuck in "queued" or `direct_merge_push_restriction` attention firing.** Check `boss engine trunk status` and the Trunk web app queue state (`PAUSED` / `DRAINING`), and confirm `boss product set-merge-mechanism <mono-product-slug> --mechanism trunk_queue` was applied after the ruleset swap.
