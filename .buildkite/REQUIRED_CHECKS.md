# Required checks for branch protection and merge queue

`pipeline.yml` declares the gating verification steps for ordinary builds. Main schedule/UI/API builds run `boss-release-decide`, which uploads `pipeline-verify.yml` (verification under distinct keys, warm, and publish) only when the run is not a confirmed no-op.

This file is the authoritative list of check names wired into GitHub branch protection on `main` and into the Trunk merge queue for `spinyfin/mono`. It exists so that **renaming a step key in `pipeline.yml` must be accompanied by matching updates in both GitHub branch protection and Trunk** — they are a shared contract. The release fragment keeps the same GitHub contexts under distinct keys.

GitHub's branch protection rule and Trunk's merge queue both reference exact check names. If a step key changes in `pipeline.yml` but this file, branch protection, and Trunk are not updated in lockstep, the gate silently waits forever for a check that will never arrive.

## Format

Buildkite emits check names in the form `buildkite/mono/<step-key>` from the `notify: github_commit_status` context on each gating step. On ordinary builds that context matches the `key:` field in `pipeline.yml`. On a release build the fragment uses distinct keys (`bazel-build-test-release`, `mac-app-build-release`, `checks-release`) with the same contexts.

## Current required checks

These checks are **required** by GitHub branch protection on `main` (on the PR head) and by the Trunk merge queue on `trunk-merge/*` construction branches (block merge if red):

| Check name                        | Step key in pipeline.yml | Release-fragment key in pipeline-verify.yml |
| --------------------------------- | ------------------------ | ------------------------------------------- |
| `buildkite/mono/bazel-build-test` | `bazel-build-test`       | `bazel-build-test-release`                  |
| `buildkite/mono/mac-app-build`    | `mac-app-build`          | `mac-app-build-release`                     |
| `buildkite/mono/checks`           | `checks`                 | `checks-release`                            |

## Trunk merge queue

On Trunk, these same three commit statuses (`buildkite/mono/bazel-build-test`, `buildkite/mono/mac-app-build`, and `buildkite/mono/checks`) are configured as the required statuses on the `main` merge queue. Trunk reads them on each `trunk-merge/pr-<N>/<uuid>` construction-branch build, while GitHub branch protection continues to require them on the PR head (with `strict: false`, since the queue owns freshness). `buildkite/mono/mac-app-build` remains required on the Trunk queue just as it is on branch protection.

Those three contexts are last-writer-wins on a shared GitHub commit. Trunk also pushes a non-gating `trunk-temp/pr-<N>/...` assembly branch that often points at the **same commit** as the `trunk-merge/*` build. A `flunge/mono` build of `trunk-temp/*` overwrites the gating statuses (the 2026-12-02 flunge `flunge-ci` failure mode). The `flunge/mono` pipeline must therefore exclude `trunk-temp/*` at the Buildkite pipeline level (`branch_configuration` and the GitHub pull-request branch filter, both `* !trunk-temp/*`) **before** Trunk tests any mono PR. Skipped, empty, or early-exit builds are not a substitute: they still post these contexts. See [`.buildkite/README.md`](README.md) ("Trunk `trunk-temp/*` branch filter") and [`tools/boss/docs/runbooks/mono-trunk-cutover.md`](../tools/boss/docs/runbooks/mono-trunk-cutover.md) for the cutover, read-back, first-queue-entry verification, and rollback steps.

## How contexts are emitted

Each gating step in `pipeline.yml` carries one explicit `notify: github_commit_status: { context: "buildkite/mono/<name>" }` block, where `<name>` matches the step's `key:` field 1:1, decoupling the context from the step `label:` (which may include emoji and can be changed freely without affecting the gate). The release fragment repeats those contexts on its distinct keys.

`bazel-build-test` runs build and Clippy, then tests, in a single step so the test phase reuses the build phase's outputs. Build or Clippy failures appear in `--- [bazel-build] building and checking Clippy`; test failures appear in `--- [bazel-test] testing`. The Clippy aspect covers the same targets as the build, including Rust test targets, and denies warnings using the shared `.bazelrc` policy. Manual-tagged Rust targets skipped by `//...` are linted in a second invocation; on Linux that step skips targets incompatible with the host. `mac-app-build` reuses the same unscoped manual-target selection as scheduled `integrity-bazel` so macOS-only live tests are compiled and linted on required PR and merge-queue runs without executing them or needing credentials. Tests that only run on macOS are skipped by `bazel-build-test` on a Linux agent, so `mac-app-build` runs every non-`manual` one, selected from Bazel's graph (`.buildkite/README.md`, "macOS-only tests"). Mono's checkleft configuration disables `lint/rust`; the `checks` status gates the remaining checks. The scheduled `integrity-bazel` step also applies Clippy to its full `//...` build. No required status names change.

The resulting context names are `buildkite/mono/<step-key>` — e.g. `buildkite/mono/checks`.

## `mac-app-build` when the step is not needed

`buildkite/mono/mac-app-build` stays required, and every build still reports it. In a build of `main`, of a merge-queue branch, of a release branch or of a tag, the step that reports it is the one in `pipeline.yml`, as before, except a main schedule/UI/API release build, which reports it from `mac-app-build-release` in `pipeline-verify.yml`. In any other build the `mac-app-build-decide` step uploads the step that reports it: the same `mac-app-build` step when a changed file is an input of the macOS app, the installer or a macOS-only test (`pipeline-mac-app-build.yml`), and otherwise a step with the same context that only prints that it was skipped (`pipeline-mac-app-build-skipped.yml`), which resolves the check to success. Both uploaded steps have the key `mac-app-build-branch`: this is the one context that does not match its step's key, because the key `mac-app-build` is held in every build by the step in `pipeline.yml`, even where its `if` excludes it, and Buildkite rejects an upload that reuses a key. `.buildkite/README.md`, "Deciding whether mac-app-build runs", has the rule and what happens when the decision cannot be made (the real step runs).

Branch protection accepts this check from the Buildkite GitHub App only, so nothing else can post it, and Buildkite writes the status description itself (`Passed in 4 seconds`). A skipped check is therefore told apart by what it links to: a job labelled `mac-app-build (skipped: no macOS app/installer targets affected)`.

`mac-app-build-decide` is not a required check and reports no commit status. If it fails outright (it could not upload either step, three times), the build is red in Buildkite and `buildkite/mono/mac-app-build` is never reported for that commit; retry the `mac-app-build-decide` job, or push again.

Exactly one step in a build may report this context. Two steps reporting one context overwrite each other, and the last to finish wins. `//.buildkite/steps/tests:mac_app_build_decision_test` checks that the two `if` conditions in `pipeline.yml` never both hold, that the uploaded step is the one in `pipeline.yml`, and that no other step reports the context.

## NativeLink patch and installation verification

For non-main builds, the repository's `post-checkout` hook extends mono's existing bootstrap upload only when the diff touches `tools/remote-execution/nativelink/` or the exact NativeLink pipeline files listed in `steps/nativelink_pipeline.py`. Shared CI scripts and `pipeline.yml` are deliberately outside that list. Unrelated builds upload the original pipeline unchanged: no NativeLink jobs, dependencies, agents, or waits are added. Main retains its existing release selection.

Relevant builds add `nativelink-verify-linux` (worker and hub) and `nativelink-verify-darwin` (worker). Both call `nativelink-release.sh verify`, which uses the release's `build-worker.sh` recipe with the same opt build, strict lints, and integration tests, plus the release probe build and tests. Verification stops before staging/signing the NativeLink binary, packaging artifacts, or deployment; it loads no signing credentials.

The existing required `checks` job depends on both verification jobs only in these builds. Its command first runs `nativelink-release.sh verify-result`, which requires both job outcomes to be `passed`, then runs the normal checks. The reporter is allowed to execute after failed dependencies so it can post a definite failure; without that, Buildkite leaves the required status pending. No new branch-protection or queue status configuration is needed. Native merge groups use `BUILDKITE_MERGE_QUEUE_BASE_COMMIT`, covering the whole group; PR and Trunk builds use the freshly fetched base branch's merge base. An unreadable diff logs the reason and conservatively selects both NativeLink jobs, so bootstrap still uploads the required checks.

For a NativeLink failure, inspect the corresponding `nativelink-verify-linux` or `nativelink-verify-darwin` job first: the required `checks` job reports the failed dependency, while the verification job contains the compiler or integration-test diagnostic. The bootstrap job records the matching paths, or confirms that NativeLink verification is absent. Verification uses a separate fixed checkout per host and platform, protected by a kernel file lock. Recipe changes replace only its worker and hub source trees, keeping Bazel output paths and caches stable; releases retain their own checkouts. Verification has no global concurrency group and cannot occupy the Boss release slot. Infrastructure interruptions retry automatically once. After manually retrying a verification job, also retry `checks` to refresh the required status.

## Test retries and flaky reports

`bazel-build-test` passes `--flaky_test_attempts=2` on its test command:
each failed test gets one retry in PR, merge-queue and `main` builds. Developer
defaults in `.bazelrc` are unchanged. A test that passes on retry is `FLAKY`
and does not fail the required check, except in a pull request's branch build
when the pull request adds or changes that test (below). A test that fails both attempts
still fails `buildkite/mono/bazel-build-test`.

After testing, `bazel-build-test` reads Bazel's JSON Build Event Protocol,
including on failed builds. A warning annotation lists every `FLAKY` target,
failed test-case names when the test's XML supplies them, and links to each
attempt's uploaded logs. The job uploads `flaky-tests.json` even when there
are no flaky targets. It records commit, branch, build number, and a `tests`
array with target, configuration, attempt count, test cases and individual
attempts (run, shard, attempt, status, cache provenance and log paths).
Locally cached results are marked as replays rather than new flaky occurrences;
summary failure and passing logs are uploaded when not already captured by attempts.
Missing optional outputs are recorded in `missing_outputs`; test logs and listed
XML files remain required evidence. Paths refer to the job's
`flaky-logs/` artifacts. Reporting failures fail the step too, so lost reports
cannot silently turn into a successful check. Other CI steps retain their existing
retry defaults and do not inherit this retry policy.

The reporting step explicitly downloads test-log and XML outputs, including
earlier retry attempts, while retaining minimal downloads for other remote outputs.

### A test the pull request adds or changes

In a branch build, `flaky_test_gate.py` fails
`buildkite/mono/bazel-build-test` when a `FLAKY` target is a test the pull
request adds or changes. A branch build is a build of a branch other than
`main`, a merge-queue branch or a tag. A pull request build is gated even when
its branch name starts with `release`; a release branch build without pull
request metadata is not. The branch decides because Buildkite builds a new
branch's first push before its pull request exists. It names the target and
failing cases, says where each failed attempt's log is, and records the result
(below). The fix is to the test or the code it tests; running the build again
does not clear it. Merge-queue and `main` builds are not affected.

Compared with the merge base with the pull request's base branch, a test target
is added or changed when:

- the merge base has no target of that name;
- a file in its `srcs` or `data` changed, listed directly or through a
  `filegroup` or `alias`. A test that runs another target's code
  (`rust_test(crate = ...)`, `twin_test(binary = ...)`) counts that target's
  `srcs` and `data` too, so editing any source of a crate changes the crate's
  unit tests. Files are matched as listed at the merge base as well as now, and
  a test whose set of files differs is changed, so deleting a fixture or
  dropping it from a `filegroup` counts; or
- its own rule differs, as `bazel query` reports it after macros run: the rule
  class, or any attribute the rule was given (`args`, `deps`, `tags`, `size`
  and so on; not `visibility`).

So a `BUILD` file or macro edit counts for the targets whose rules it rewrites,
and not for every target in the package or every user of the macro. A test
that only depends on changed code through `deps` or `compile_data` is not
changed, and neither is one whose rule _implementation_ (the Starlark behind
the rule class) was edited.

**Rebuilds.** Bazel caches the passing retry, so the same commit rebuilt
reports the test `PASSED (cached)` rather than `FLAKY`. The gate therefore
records each failure as a commit status named `flaky-changed-test: <target>` on
the built commit (it appears among the pull request's checks), and every later
branch build of that commit fails on it whatever Bazel then reports. Later commits also read failure records from earlier commits since the merge base.
A locally or remotely cached result keeps that target red; an input change that
executes the test again lets the new commit be judged afresh. Before a pull
request exists, changed-test records use a re-classifiable error status so a
later build with the actual base branch can correct the classification.

A concurrent job that is still running warns unless this build reused a cached
result for a changed test. A failed write clearing an unrelated flake fails only
the current run; the retained error record can be classified again.

**Lost records.** Before the tests, the step writes a pending
`flaky-gate-run` commit status for the job, and fails without testing if it
cannot. The gate turns it to `success` only once it has stored everything the
test run showed. An EXIT handler also runs the gate after an interruption,
including the remote-execution SIGTERM handler. It collects completed events
from a partial BEP (ignoring a truncated final event). A cancelled job has only
seconds left, so the handler runs no diff or `bazel query`: it records every
known flaky target as an unclassified `error`, which a later build of the commit
classifies, and resolves the marker when those writes succeed. An incomplete BEP
fails the original normal run but does not permanently poison a rebuild.

Where Bazel wrote no summary for a target, the target counts as flaky only if
one shard of one run both failed and passed. One shard passing while another
fails every attempt is a test failure, not a flake.

For a hard agent loss, no handler can run. A later build checks the unresolved
job in the public pipeline's Buildkite job data, including retried jobs
(`/data/jobs.json?include_retried_jobs=true` beneath its build URL). A confirmed
infrastructure interruption (agent loss, SIGTERM, cancellation, timeout, or the
exact job automatically retried by the infrastructure retry rules) produces a
warning annotation and resolves that job's marker. Its unrecorded results are
unavailable; any flaky-test failures already recorded on the commit still apply.
Both automatic retries and ordinary rebuilds can therefore recover from an
infrastructure interruption without a new commit.

An ordinary failed record write still blocks later builds, including manual
retries. The EXIT handler changes an interruption to exit 1 if it cannot record
the results, so it is not eligible for an infrastructure retry. An exit 1 is
never exempted, even if Buildkite also reports cancellation or a retry. A
running job warns when this build did not reuse a cached result for a changed
test; otherwise it blocks. Missing job data, unreadable responses, and unknown
job outcomes remain blocking; rebuild once a running job finishes or the lookup
recovers. The public job-data lookup needs no additional credential; a private
pipeline would need an authenticated job lookup before using this recovery path.

**When it cannot tell.** If the merge base, the changed files or Bazel's answer
cannot be had, the step fails with the reason rather than passing. The fetch of
the base branch is retried with bounded backoff on timeout or failure before
giving up, and never falls back to a stale local copy. The affected
targets are recorded as `error`, and a later build of the commit decides them
again, so a transient fault is cleared by rebuilding once it is gone. A failure
to read or write the records also fails the step; reads and writes are retried
first. The gate needs an
authenticated `gh` with permission to write commit statuses on the agent.

## Rollout: rename complete (`bazel-build` + `bazel-test` → `bazel-build-test`)

The rename from the legacy `bazel-build` / `bazel-test` contexts to the consolidated `bazel-build-test` context is complete:

1. `bazel-build-test` emitted all three contexts (`bazel-build`, `bazel-test`, and the new `bazel-build-test`) during the transition, so no in-flight PR was ever stranded against `required_status_checks`.
2. `buildkite/mono/bazel-build-test` was confirmed posting as a real, resolving check on recent `main` commits.
3. An operator with admin on `spinyfin/mono` flipped `required_status_checks` on 2026-07-13 to require `buildkite/mono/bazel-build-test`, `buildkite/mono/mac-app-build`, and `buildkite/mono/checks`; the two legacy contexts are no longer required.
4. The `bazel-build-test` step's two legacy `notify` entries have been removed, since branch protection no longer requires them.

## Protocol compatibility gate consolidation

Protocol compatibility now runs as `proto/breaking` within `buildkite/mono/checks`.
Protocol-spoke's build and Rust tests remain in the normal `//...` build/test step.
The repo owner must remove `buildkite/mono/spoke-protocol-linux` and
`buildkite/mono/spoke-protocol-macos` from GitHub branch protection if configured:
the dedicated steps no longer emit these contexts. Keep `buildkite/mono/checks`
required so breaking schema changes continue to block merge.

## Rename contract

If you rename a step key in `pipeline.yml`:

1. Update the `notify: github_commit_status: { context: ... }` value in that step to match. For `mac-app-build`, the context is also in `pipeline-mac-app-build.yml` and `pipeline-mac-app-build-skipped.yml`, whose own key (`mac-app-build-branch`) is also in `steps/mac-app-build-decide.sh`.
2. Update the table above.
3. Update the `required_status_checks` in GitHub branch protection (Settings → Branches → main).
4. Update the required statuses on the `main` merge queue in the Trunk web app.
5. Verify the new check name appears in a real build before deleting the old required status from branch protection and Trunk — otherwise the gate silently drops out.

Open a PR that touches both files (`pipeline.yml` and this file) atomically. Update the matching release-fragment keys in `pipeline-verify.yml` in the same change.

## ci_watch remediation budget

`ci_watch` (engine) acts only on **required** check failures. The per-PR remediation budget defaults to **3 fix attempts** (configurable per-PR via `tasks.ci_attempt_budget` or per-product via `products.ci_attempt_budget`). A `auto_pr_maintenance_disabled` product flag or a per-PR opt-out label silences all automated CI remediation for that scope. See [`tools/boss/engine/merge-poller/src/ci_watch.rs`](../tools/boss/engine/merge-poller/src/ci_watch.rs) for details.
