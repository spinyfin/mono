# Boss/mono Buildkite CI

This directory contains the Buildkite CI pipeline for the mono repo. It mirrors the shape of the [flunge pipeline](../tools/boss/docs/designs/flunge-buildkite-pipeline-reference.md) but adapts for mono's rust + bazel + node surface.

The full design is at [`tools/boss/docs/designs/boss-ci-buildkite-pipeline-mirroring-flunge.md`](../tools/boss/docs/designs/boss-ci-buildkite-pipeline-mirroring-flunge.md).

## Directory layout

```
.buildkite/
  pipeline.yml                        # Verification for ordinary builds; boss-release-decide on main schedule/ui/api
  pipeline-verify.yml                 # Release fragment uploaded by boss-release-decide: verification (distinct keys), warm, boss-release
  pipeline-mac-app-build.yml          # the mac-app-build step, uploaded by mac-app-build-decide into a build that needs it
  pipeline-mac-app-build-skipped.yml  # the step uploaded instead when no macOS app/installer target is affected
  pipeline-integrity.yml              # mono-integrity: periodic full-repo build/test health check
  pipeline-checkleft-release.yml      # checkleft prebuilt-binary release: prepare step, fans out to builds
  pipeline-checkleft-release-builds.yml # checkleft-release build fragment, uploaded dynamically by prepare
  pipeline-release.yml                # shared release tool: prepare step, fans out to native builds
  pipeline-release-builds.yml         # shared release-tool build fragment, uploaded dynamically by prepare
  REQUIRED_CHECKS.md                  # branch-protection contract for buildkite/mono/<step-key> checks
  merge-queue-provider-settings.json  # Buildkite GitHub merge_group provider payload (apply via API)
  trunk-temp-branch-filter.json       # Buildkite trunk-temp/* branch/PR filter payload (apply via API)
  steps/
    bazel-build-test.sh    # bazel build + Clippy, then test //... (one agent, reuses build outputs)
    flaky_test_gate.py     # branch builds: fails bazel-build-test when a test the PR adds or changes passed only on retry
    mac-app-build.sh       # macOS app build and tests, macOS-only tests, shared manual-target Clippy (lint only)
    mac-app-build-decide.sh    # decides, on any agent, whether a branch build runs mac-app-build, and uploads the step
    mac_app_build_decision.py  # the rule mac-app-build-decide.sh acts on: changed files against Bazel's dependency graph
    macos_only_tests.py        # the tests only a Mac can run, from Bazel's graph (mac-app-build.sh and its decision)
    clippy-manual-targets.sh   # shared Clippy selection for `manual` rust_* rules (integrity + PR/merge macOS)
    checks.sh              # CHECKS.yaml runner (checkleft, no-generated-artifacts, etc.)
    boss-release.sh        # boss release (main only, macos-arm64)
    checkleft-release.sh   # checkleft prebuilt-binary release (prepare/linux/musl/darwin phases)
    release-release.sh     # shared release tool prebuilt-binary release
    ci-env.sh              # shared env/toolchain setup sourced by other steps
    bazel-server-lock.sh   # stops a bazel server an earlier job left holding the command lock (sourced by ci-env.sh)
    bazel-step-flags.sh    # extra --config / -c flags tool-install shares with the step's main bazel command (sourced by ci-env.sh)
    bazel-startup-flags.sh # the bazel startup options every CI bazel call uses (sourced by ci-env.sh and mac-app-build-decide.sh)
    fetch-boss-tags.sh     # fetches and prunes boss-v* tags from origin, with bounded retries (sourced by ci-env.sh)
    verify-boss-tag-cache.sh # opt-in sequential cache comparison on two macOS bazel-any agents
    remote-execution.sh    # decides whether a step's bazel actions execute on remote workers (sourced by ci-env.sh)
    integrity-commit-delta.sh # mono-integrity: commit-delta check
    integrity-bazel.sh        # mono-integrity: full bazel build + Clippy + test
    integrity-checkleft.sh    # mono-integrity: checkleft check
  README.md               # this file
  linux-agents-runbook.md # Linux bazel-any host config + maintenance runbook
  gce-agent-runbook.md    # Standing up a new Linux CI agent on GCE
```

## Merge queue verification

Native GitHub queue builds are identified by `BUILDKITE_GITHUB_EVENT=merge_group`, not by a branch-name guess. Confirmed from the job environment of [mono build #32988](https://buildkite.com/flunge/mono/builds/32988) on `gh-readonly-queue/main/pr-4408-e7684b72e6db10c34312150b016ced2948f44d74`.

These runs build, check, and test the combined commit using the same test commands as PR builds. One thing differs: the build and Clippy invocations stop at the first error.

- In a merge queue build, the `bazel-build-test` build and Clippy invocation and the manual-target Clippy invocation (in both `bazel-build-test` and `mac-app-build`) run without `--keep_going`. The job then fails promptly, so GitHub can rebuild the groups queued behind it sooner. A failed queue build may show only its first error. `mac-app-build`'s main build command does not pass `--keep_going` in any build.
- PR and `main` builds keep `--keep_going` on those invocations and list every error.
- Test commands are the same in every build: a failing test does not stop the others.
- A merge queue build is one `ci_remote_build_type` (`steps/remote-execution.sh`) calls `merge-queue`: the `merge_group` event, or a `gh-readonly-queue/*` or `trunk-merge/*` branch. A passing queue build covers the same targets and checks as before.

- `bazel-build-test` runs its full build, Clippy and manual-target Clippy, followed by tests, failed-test log uploads and flaky-test reporting. Test failures fail the step.
- `mac-app-build` builds and tests the artifact-independent app, Swift library, capture-service and installer targets, and tests the macOS-only tests elsewhere in the repository (see "macOS-only tests" below). It excludes `Boss`, the staged payload, the unsigned installer, the release driver, and the two tests that require the assembled payload, just as PR builds do. Native `merge_group` events use this selection regardless of branch metadata. Test failures fail the step. It also runs the same unscoped manual-target Clippy as `integrity-bazel` (`clippy-manual-targets.sh` with no exclusions): macOS-only `manual` Rust targets are compiled and linted, never executed, and a Linux no-op from `--skip_incompatible_explicit_targets` does not satisfy the check.
- `checks` runs unchanged, including the file-size and text-leakage checks. The same three required GitHub status contexts are reported by the real steps.

Testing each PR separately cannot detect every combination failure. [PR #5029](https://github.com/spinyfin/mono/pull/5029) last ran its tests on December 16, before [PR #5146](https://github.com/spinyfin/mono/pull/5146) rewrote a provenance test on December 17. They combined without a textual conflict: [queue build #38884](https://buildkite.com/flunge/mono/builds/38884) compiled commit `015c42745` successfully without running tests, but [main build #38895](https://buildkite.com/flunge/mono/builds/38895) failed tests on that same commit, blocking releases for about 21 hours. Queue tests protect the combined commit; normal Bazel caching reuses unchanged test results. The separate integrity pipeline is unchanged.

## Merge queue cancellation

When `spinyfin/mono` uses GitHub's native merge queue, the `flunge/mono` pipeline uses Buildkite's [native GitHub merge queue integration](https://buildkite.com/docs/pipelines/tutorials/github-merge-queue). In **Pipeline Settings > GitHub > Merge queue checks**, enable **Build merge queues** and **Cancel builds for destroyed merge groups**. The repository's Buildkite webhook must subscribe to **Merge groups** (`merge_group`) events. (Once `spinyfin/mono` cuts over to the Trunk merge queue per [`tools/boss/docs/runbooks/mono-trunk-cutover.md`](../tools/boss/docs/runbooks/mono-trunk-cutover.md), GitHub stops emitting `merge_group` events and these Buildkite provider settings can be turned off, though they are harmless left on.)

These settings live in Buildkite, outside `pipeline.yml`. The checked-in [`merge-queue-provider-settings.json`](merge-queue-provider-settings.json) is the minimal [pipeline API update](https://buildkite.com/docs/apis/rest-api/pipelines#update-a-pipeline) payload. An administrator with pipeline write access can apply it using `bk` configured for the `flunge` organization:

```sh
bk api /pipelines/mono --method PATCH --data "$(cat .buildkite/merge-queue-provider-settings.json)"
bk api /pipelines/mono | jq '.provider.settings | {build_merge_group_checks_requested, cancel_when_merge_group_destroyed}'
```

Both returned values must be `true`. Committing this file or uploading pipeline YAML alone does not apply the settings. Leave other provider settings and GitHub's merge queue concurrency and group size unchanged.

Both settings were enabled and read back on `flunge/mono` on 2026-12-01; its existing GitHub webhook already subscribed to `merge_group`. The configuration is live independently of this file's deployment.

Buildkite creates native merge queue builds from `merge_group.checks_requested`, ignoring the accompanying push to `gh-readonly-queue/*`. A destroyed-group event cancels the corresponding build on the Buildkite service, so cancellation does not need an available agent or a polling job. Cancellation stops pending jobs as well as running jobs; the latter use the agent's normal cancellation path to stop their Bazel invocation. New groups have their own commits and builds, so the old group's cancellation must not be posted against the replacement commit.

If a failed check caused GitHub to discard the group, keep that failure as the diagnostic: Buildkite distinguishes a build canceled after reporting a failure in its summary. Do not rewrite commit statuses or cancel builds merely because another build failed. Native cancellation is scoped to the destroyed group. Existing ordinary branch builds from before the settings change are not evidence of native merge queue behavior.

To verify an installation, record a real `merge_group.destroyed` delivery's head SHA and timestamp, then the matching Buildkite build's cancellation and job finish timestamps (target: about a minute). Include a scheduled job that never acquired an agent, and separately record a still-live group's matching GitHub ref and uncanceled build. Inspect commit statuses on both SHAs to confirm cancellation did not affect the live group or hide a previously reported failure. Do not remove unrelated pull requests from the queue to manufacture evidence.

## Trunk `trunk-temp/*` branch filter (required)

Trunk's merge queue pushes two branches that share a construction commit: `trunk-merge/pr-<N>/...` (the gating test branch) and `trunk-temp/pr-<N>/...` (an intermediate assembly branch). Trunk's FAQ ([Common problems](https://docs.trunk.io/merge-queue/reference/common-problems)) says CI must ignore `trunk-temp/*`; Trunk waits only on required statuses from its draft test PRs or `trunk-merge/**` pushes.

If `flunge/mono` builds `trunk-temp/*`, every required context (`buildkite/mono/bazel-build-test`, `buildkite/mono/mac-app-build`, `buildkite/mono/checks`) is posted onto the **same commit** as the `trunk-merge/*` build. GitHub commit statuses are last-writer-wins per context: a later `trunk-temp/*` build overwrites the gating result. On 2026-12-02 that happened on flunge's `flunge-ci` pipeline — a flaky `trunk-temp/*` failure overwrote a passing `trunk-merge/*` status and Trunk ejected a PR whose real merge build had passed.

**The filter is required for correctness**, not an optional capacity knob for the `macos-arm64` queue. Skipping the build from `pipeline.yml` (`if:`), uploading an empty/skipped step, or exiting a step early is not a substitute: those paths still create a build and still post the shared contexts.

Apply the same values that were set on `flunge-ci` on 2026-12-02 to `flunge/mono` **before Trunk starts testing any mono PR**. These settings live in Buildkite, outside `pipeline.yml`. The checked-in [`trunk-temp-branch-filter.json`](trunk-temp-branch-filter.json) is the minimal [pipeline API update](https://buildkite.com/docs/apis/rest-api/pipelines#update-a-pipeline) payload. An administrator with pipeline write access applies it using `bk` configured for the `flunge` organization; committing this file does not apply the settings:

```sh
bk api /pipelines/mono --method PATCH --data "$(cat .buildkite/trunk-temp-branch-filter.json)"
bk api /pipelines/mono | jq '{
  branch_configuration,
  pull_request_branch_filter_enabled: .provider.settings.pull_request_branch_filter_enabled,
  pull_request_branch_filter_configuration: .provider.settings.pull_request_branch_filter_configuration
}'
```

Read-back must be:

- `branch_configuration` = `* !trunk-temp/*`
- `pull_request_branch_filter_enabled` = `true`
- `pull_request_branch_filter_configuration` = `* !trunk-temp/*`

Leave every other pipeline setting unchanged: branch builds, pull-request builds, and GitHub commit-status publishing stay on. Do **not** exclude `trunk-conflict-investigation/*`; Trunk's docs do not define whether it reads statuses on those branches.

Buildkite's branch filter does not apply to builds created from the UI or the REST API. Never create a manual or API build of a `trunk-temp/*` branch.

Cutover ordering, first-queue-entry verification, and rollback are in [`tools/boss/docs/runbooks/mono-trunk-cutover.md`](../tools/boss/docs/runbooks/mono-trunk-cutover.md).

## Pipeline shape

`pipeline.yml` declares verification in place, so PR, merge-queue, branch, main webhook and signing-preflight builds start `bazel-build-test`, `mac-app-build`/`mac-app-build-decide`, and `checks` without a serial upload hop. Main schedule/UI/API builds exclude those steps and run `boss-release-decide` instead. Decide uploads nothing when HEAD is already the latest published family tag or when a scheduled run has no release-affecting changes since that tag. Otherwise it uploads `pipeline-verify.yml`, a release fragment whose verification steps use distinct keys (`bazel-build-test-release`, `mac-app-build-release`, `checks-release`) and the same GitHub status contexts, plus the warm and publish jobs. The decide job retries failures automatically up to twice. The 15-minute schedule is configured in Buildkite pipeline schedule settings.

```
┬──► bazel-build-test (build then test, one agent) ──┐
├──► mac-app-build                                   ├──► boss-release (main only)
├──► checks                                          ┘
└──► boss-release-warm (release builds only, best-effort, gates nothing)
```

On release builds, the warm job uses the same shared flags, shake defines and Mac queue as the publishing job, but builds only the inputs that do not depend on the release stamp (the `release_warm` aspect in `release_warm.bzl`). It is best-effort: it is `soft_fail`, publication does not wait for it, and `boss-release` builds anything it did not cache. It never signs, tags or publishes. `mac-app-build` assembles the app bundle and runs the two installer tests that consume the payload, as it does on ordinary main webhook builds and integrity builds, so that coverage gates publication.

That is the shape of a build of `main`, of a merge-queue branch, of a release branch and of a tag. In every other build `mac-app-build` is not there from the start; `mac-app-build-decide` runs in its place and uploads it, or a step that reports it as skipped (see "Deciding whether mac-app-build runs" below):

```
┬──► bazel-build-test
├──► mac-app-build-decide ──► mac-app-build, or mac-app-build (skipped: ...)
└──► checks
```

- `bazel-build-test`, `mac-app-build`, and `checks` all run in parallel with no barrier between them.
- `bazel-build-test` runs `bazel build` then `bazel test` back to back on the same agent, so the test phase reuses the build phase's local bazel outputs instead of re-analyzing/rebuilding on a different `bazel-any` host.
- `boss-release` (main branch only) explicitly `depends_on` all three verification jobs, but not the warm job. It rechecks release state under its existing concurrency lock before signing preflight or tagging. After preparing the tag, it rebuilds stamp-dependent outputs and selects the zip from that successful build's BEP default output group, with an opt-path guard and the existing version checks. The private BEP is deleted and never uploaded because it contains credential defines.

## Step details

### `verify-boss-tag-cache.sh`

CI operators can set `BOSS_VERIFY_TAG_CACHE=1` when creating a build of a specific commit to enable two diagnostic jobs on compatible `bazel-any` agents. The default platform is macOS arm64; set `BOSS_TAG_CACHE_OS=linux` and `BOSS_TAG_CACHE_ARCH=amd64` to compare Linux agents instead. The jobs rendezvous while running and both fail if they landed on one host (re-run the build in that case), then the second waits for the first to populate the cache. Both use the normal CI cache configuration, print the derived workspace status, and build and test the version-dependent CLI. Each uploads workspace status, Bazel execution logs, profiles, and `host.txt` (the host it ran on) as artifacts; compare these alongside the action-cache counts and cached-test results in the job logs. Each also uploads the test runtime's `fingerprint` and `manifest` (`tools/test-sandbox/README.md`, "The fingerprint"). Those two files are inputs of every test action and describe the agent's own host, so a test the second agent runs again, although the first has just run it, is explained by comparing them. Distinct agents are not always distinct hosts (two agents of one host share its files and its disk cache), which is why the probe requires distinct hosts. These diagnostic jobs are skipped in ordinary builds.

### `ci-env.sh`

Sourced by other steps to set up the shared bazel wrapper and CI config rather than run standalone. Sets `CI_BAZEL_STARTUP_FLAGS` (which carries `--max_idle_secs=300` for every pipeline and OS, CI only, so idle Bazel servers release memory after 5 minutes; local builds get 2 hours from `startup --max_idle_secs=7200` in the root `.bazelrc`, which the command-line flag overrides; the value is computed by `bazel-startup-flags.sh`, the single source of truth for bazel startup options in CI — every code path that shells out to bazel must read from here or the workspace ends up running two daemons at once) and `CI_BAZEL_FLAGS` (the per-command flags: `--config=ci-<os>` plus a `--experimental_disk_cache_gc_max_size` sized to the host — Linux: 80% of the filesystem holding the disk cache; Darwin: 5% of the APFS container from `diskutil info /` on the ~245 GB (256 GB Mac) hosts and 10% on larger containers, not `df` of `/Volumes/ssd`, because that volume shares the container with macOS and the output bases — computed by `disk-cache-gc-cap.sh` and overriding `.ci.bazelrc`'s fleet-wide `3T`; the step fails if that budget cannot be determined, including when a Darwin agent's `/Volumes/<name>` cache volume is not mounted — it never tries to create the mount point; plus the step's analysis flags from `bazel-step-flags.sh` so tool-install uses the same `--config` / `-c` as the main build), detects and recovers from stale-Xcode-cache failures on macOS, stops a bazel server still held by an earlier job's command (`bazel-server-lock.sh`; without it every bazel call waits on the lock until the step timeout), and installs `repobin` tools into `bin/`. `REPOBIN_BAZEL_FLAGS` is set to `CI_BAZEL_FLAGS` before the step flags are appended (OS config, cap, remote; query-safe, passed to every repobin bazel command), and `REPOBIN_BAZEL_BUILD_FLAGS` carries the step's `--compilation_mode` / `--config=ci-strip` / `--define` flags, which repobin appends to `build` and `cquery` only because `bazel query` does not register build-configuration options. Verify-only steps set `CI_BAZEL_VERIFY_ONLY=1` before sourcing so both tool-install and `bazel_verify_only` select `--config=ci-strip` and fastbuild. Checkleft steps set `CI_BAZEL_CHECKLEFT=1` for shared fastbuild and pipelined compilation; `//tools/checkleft:checkleft_opt` keeps the runtime optimized through a target transition. Release steps set `CI_BAZEL_STEP_FLAGS=--compilation_mode=opt`. The Boss.app compile still passes `--config=release` and credential `--define`s on that command only (stamp + secrets) and is the one documented exception that discards the analysis cache.

Verify-only steps also pass `--//tools/boss/installer:placeholder_build_identity=true` (from `bazel-step-flags.sh`, so tool-install shares it). It makes `//tools/boss/installer:build_provenance_rs` compile a constant, obviously fake identity (`GIT_SHA = "ci-placeholder-build-identity"`, version `0.0.0-dev`, not dirty, build time `unknown`) in place of the commit sha, so a new commit does not recompile `//tools/boss/build-provenance`, relink `//tools/boss/engine/core:engine` and `:engine_fixture_test`, or re-run their Clippy actions. Release (`--config=release` / `--stamp`) and ordinary local builds never set it and keep the real identity: the flag combined with `--stamp` fails analysis, and `tools/boss/installer/sign-boss-app.sh` (used by both the release step and `release.sh`) refuses to sign a bundle whose binaries carry the placeholder. Release and warm steps set explicit `CI_BAZEL_STEP_FLAGS` (`-c opt`), so they do not receive the flag and share no Rust outputs with verification builds. **Off switch:** set `CI_BAZEL_REAL_BUILD_IDENTITY=1` in a verify-only step's environment (before `ci-env.sh` is sourced) to drop the flag and restore the real commit identity in that step's builds; nothing else changes.

It also decides whether the step's bazel actions execute on remote workers, and appends the remote flags to `CI_BAZEL_FLAGS` when they do; see "Remote execution on macOS agents" and "Remote execution on Linux agents" below.

#### Revalidating a build that predates lock recovery

Rebuilding an old commit runs that commit's checked-in pipeline and step scripts. Merging a recovery change into main does not install it into an unchanged old head. The CI operator must either recover the affected host before rebuilding the unchanged commit, or have the PR maintainer rebase onto the merged CI setup and push to trigger normal required checks on the new head.

For a host that still holds an earlier job's Bazel command lock, the host owner or CI operator must inspect the affected agent and verify the server's live argv against its recorded PID, Bazel server marker, server jar, exact workspace and output-base arguments before stopping it. Recheck that identity before escalating from SIGTERM to SIGKILL. If identity cannot be established, pause the affected agent and reschedule the build on a healthy agent instead; do not signal an unverified process. Coordinate pausing with any currently running job. Record the replacement build URL and commit SHA, and verify the required `buildkite/mono/bazel-build-test` result rather than treating a queued rebuild as a passing run.

### `bazel-build-test.sh`

Runs `bazel build` with the rules_rust Clippy aspect, then `bazel test`, in one step on one agent. Both phases select `//...` except `//tools/boss/app-macos/...`, `//tools/boss/app-ios/...` and `//tools/boss/installer/...`, which run in `mac-app-build`, and `//lib/swift/...` and `//tools/capture-service/macos/...`, which the same step covers because the Linux agents have no Swift toolchain. The build requests `--aspects=@rules_rust//rust:defs.bzl%rust_clippy_aspect --output_groups=+clippy_checks`: the leading `+` preserves normal build outputs while adding Clippy. Wildcard selection includes Rust test targets, so Clippy checks `#[cfg(test)]` code too. A change to a shared type therefore checks affected consumers even when their source files are unchanged; unaffected Clippy actions remain cache hits.

The shared `.bazelrc` policy sets `clippy_flags=-Dwarnings`, disables both diagnostic capture modes, and selects human-readable output. Capture mode caps lints at warnings and would make Bazel succeed on violations. With capture disabled, a lint fails the build action and prints the file, line, lint name and suggested fix directly in the Buildkite log, including under remote execution with minimal downloads. Build and Clippy failures expand the `[bazel-build]` log group; tests use `[bazel-test]`. The GitHub status remains `buildkite/mono/bazel-build-test` — see `REQUIRED_CHECKS.md`.

Clippy shares the build's analysis settings and dependency compilation, and runs as cacheable remote actions alongside ordinary build actions. Verification steps also enable `--@rules_rust//rust/settings:pipelined_compilation=true` for both tool bootstrap and the main build. With the metadata patch guarded by `//third_party/patches/tests/clippy_metadata/...`, Clippy can consume dependency metadata instead of waiting for complete dependency rlibs. The ordinary build still produces its normal outputs; this shortens the dependency chain into Clippy rather than removing checks or changing cache policy. Wasmtime 42.0.2 needs the component-macro relative-include patch in `MODULE.bazel`: absolute worker paths in generated dependency-tracking tokens made metadata and full-library crate hashes disagree, causing `E0463` in checkleft consumers. `//third_party/patches/tests/wasmtime_metadata:metadata_hash_test` compares the two naturally produced artifacts without rebuilding uncached. The following local command matches the PR target set (omit the exclusions on macOS to cover the integrity target set):

```sh
bazel build --remote_download_outputs=minimal \
  --config=ci-strip --compilation_mode=fastbuild \
  --@rules_rust//rust/settings:pipelined_compilation=true \
  --aspects=@rules_rust//rust:defs.bzl%rust_clippy_aspect \
  --output_groups=+clippy_checks -- \
  //... -//tools/boss/app-macos/... -//tools/boss/app-ios/... -//tools/boss/installer/... -//lib/swift/... \
  -//tools/capture-service/macos/...
```

#### Measuring incremental Clippy overhead

Compare changed-code builds, rather than repeated builds of an unchanged target. Warm the full target set above with the aspect first, so both ordinary dependency outputs and unchanged lint actions are available. Keep the normal workspace disk/remote caches enabled throughout; do not clean caches, override their configuration, or change compiler settings between samples.

Use two equivalent temporary source edits in the same shared crate to give each variant fresh compilation work from that warmed baseline. For example, change `REMOTE_SLOT_BASE` in `tools/boss/protocol/src/worker_names.rs` from `200` to `201`, then run the command above **without** `--aspects` and `--output_groups`. Restore `200` and run the full command above to restore the baseline before changing the same constant to `202` and running **with** the aspect. Restore the original source afterward; the alternate slot values are measurement inputs and must not ship. Both samples change the same one-byte literal and invalidate the same dependency graph. The second sample cannot reuse the first sample's changed protocol artifacts because their contents differ, while unchanged dependencies remain warm for both.

Add `--profile=/absolute/path/sample.profile.gz --execution_log_json_file=/absolute/path/sample.execution.json --build_event_json_file=/absolute/path/sample.events.json` to each measured build, using distinct paths. Record Bazel's elapsed time, critical path and process summary, then inspect the gzip JSON profiles in a trace viewer or parse their `traceEvents` entries with `cat == "critical path component"` (Bazel 9 no longer provides `analyze-profile`). The execution log distinguishes executed spawns from cache hits, including Rustc, RustcMetadata and Clippy actions. Compare those counts before attributing elapsed-time differences to the aspect; profiles also show whether Clippy actually extended the critical path or overlapped compilation and linking. Record machine/platform, commands, edit values, cache conditions and results in the PR evidence so the measurement can be reviewed alongside the change.

A changed-protocol sample on macOS arm64 with Bazel 9.3.3 produced the following results using this procedure and the full PR target pattern above:

| Variant                      | Executed remote spawns | Spawn cache hits | Elapsed seconds | Critical-path seconds |
| ---------------------------- | ---------------------- | ---------------- | --------------- | --------------------- |
| Build only (`200 → 201`)     | 248                    | 0                | 943.752         | 942.30                |
| Build + Clippy (`200 → 202`) | 447                    | 0                | 1234.698        | 1233.71               |

Both samples executed 187 Rustc actions and one provenance-generation action. Metadata actions increased from 60 to 72, and the aspect added 187 Clippy actions. Each also ran 47 internal actions. Unchanged graph nodes stayed up-to-date and have no spawn-log entry; zero spawn cache hits describes the newly invalidated work, not a cold dependency cache. The baseline restoration before the second sample recorded 243 disk-cache hits and 194 action-cache hits.

Neither recorded critical path contained a Clippy action: both followed dependency metadata through engine-core into CLI compilation/linking. Critical-chain remote queue time increased from 685.904s to 946.066s, while compiler execution increased from 234.433s to 270.277s. The observed 290.946s elapsed increase therefore includes substantial additional queuing; a single pair cannot separate contention caused by extra actions from other fleet load. This measures the pipelined aspect's incremental workload, not the speedup versus an unpipelined build. See [the protocol-change measurement evidence](https://github.com/spinyfin/mono/pull/4156) for full commands and conditions.

This pairs equal source-change footprints with warmed baseline dependencies while preserving normal cache settings. Remote scheduling, concurrent workload and content-addressed output reuse can still differ. A paired incremental sample describes that workload; it does not establish a cold-build or merge-queue latency bound. Pipelining makes dependency metadata available to Clippy earlier, while normal compilation and linking still gate completion.

`integrity-bazel.sh` uses the same aspect and output group over its full macOS `//...` build, including app and installer targets. Both PR/queue `checks` and scheduled `integrity-checkleft` read mono's root `CHECKS.yaml`, where `lint/rust` is disabled. The bundled check remains available unchanged to other repositories. Other checkleft checks retain their existing scopes, including the scheduled `--all` run.

A test that fails and then passes is retried once (`--flaky_test_attempts=2`), and Bazel counts it as passed: the summary reads "N tests pass" and the step is green. `report-flaky-tests.py` is what keeps such a run from looking clean. It reads the test phase's build events and, for every target Bazel marked `FLAKY`, uploads each attempt's `test.log` and `test.xml` under `flaky-logs/`, uploads `flaky-tests.json`, adds a warning annotation to the build page, and prints an open `+++ [bazel-test] N flaky test target(s)` group in the step's log. Both name the failing test case. For a Rust target that name comes from the failed attempt's log, because the `test.xml` Bazel writes for a test binary names only the wrapper script.

In a pull request's branch build, `flaky_test_gate.py` then fails the step if one of those `FLAKY` targets is a test the pull request adds or changes. Other flaky tests keep the warning and stay green. The rule, and how the failure survives a rebuild that replays the passing retry from cache, are in `REQUIRED_CHECKS.md` under "Test retries and flaky reports".

### macOS-only tests

`bazel-build-test` runs on `bazel-any`, which mixes Mac and Linux agents. On a Linux agent Bazel skips every test that `target_compatible_with` restricts to macOS, its own or that of something it depends on, and the step still passes. So whether such a test ran there depends on which agent took the job, and `mac-app-build`, which always runs on a Mac, runs all of them.

Nothing lists them. `macos_only_tests.py` takes them from Bazel's graph: every test without the `manual` tag that is incompatible with Linux x86_64 and compatible with macOS, except those the Apple patterns already run (a test in one of those directories, or one a `test_suite` there lists). A new macOS-only test is therefore covered without editing CI. The step prints the selection in its log under `selecting macOS-only tests`, and fails if the query fails or selects nothing. `bazel query` follows every branch of a `select()`, so the script evaluates the platform conditions itself, and it fails on a compatibility condition it cannot evaluate (one that is not a `@platforms` OS or CPU constraint).

A selected test can still be impossible to run on the Mac that took the job, when an external repository rule finds that the host lacks something the graph cannot show. The step passes `--skip_incompatible_explicit_targets`, so Bazel lists such a test as `SKIPPED` instead of aborting. Today that is `//tools/test-sandbox:host_tmux_bundle_guard_test`, which has nothing to inspect on a Mac with no tmux installed.

To see the current selection:

```sh
python3 .buildkite/steps/macos_only_tests.py
```

### Deciding whether mac-app-build runs

`mac-app-build` holds an agent on the `macos-arm64` queue for as long as its bazel actions take on the macOS workers, and a build whose changes are not inputs of the macOS app, the installer or a macOS-only test learns nothing from it. So in a build that cannot land or release code by itself, `mac-app-build-decide.sh` first decides, on any `bazel-any` agent and without building anything, whether the step is needed.

**Which builds always run it.** `pipeline.yml` gives the `mac-app-build` step an `if` that keeps it, unchanged, in every build of `main`, of a GitHub native merge-queue branch (`gh-readonly-queue/...`), of a `release...` branch and of a tag, except main schedule/UI/API release builds, which get the `mac-app-build-release` copy from `pipeline-verify.yml`. Those builds have no `mac-app-build-decide` step: its `if` is the opposite of the branch/tag half. Under GitHub's native merge queue, a change therefore always passes the compilation phase in the merge queue before it reaches `main`, whatever was decided for its branch builds. Trunk merge-queue construction branches (`trunk-merge/...`) do not currently match the static `if` and therefore route through `mac-app-build-decide` (which may report `buildkite/mono/mac-app-build` as a skipped pass when no macOS app/installer inputs changed) unless `pipeline.yml` is updated to include `trunk-merge/...` in the static step's `if` (and negate it on `mac-app-build-decide`).

**The rule.** `mac_app_build_decision.py` compares the files the build changes, relative to its merge base with `main` (fetched first with bounded retries; an agent's own copy of `main` can be days old), with what `mac-app-build.sh` builds, `//tools/boss/app-macos/...`, `//tools/boss/app-ios/...`, `//tools/boss/installer/...`, `//lib/swift/...` and `//tools/capture-service/macos/...`, plus the macOS-only tests `macos_only_tests.py` selects (the script the step itself runs) and the same manual-tagged Rust rules that `integrity-bazel.sh` Clippy-lints (`MANUAL_RUST_QUERY` in `mac_app_build_decision.py`, kept equal to the cquery in `clippy-manual-targets.sh`). The step is skipped only if no changed file is any of:

- Bazel or CI configuration: `MODULE.bazel`, `MODULE.bazel.lock`, an included `*.MODULE.bazel`, any `.bazelrc` file, `.bazelversion`, `.bazelignore`, anything under `.buildkite/` or `platforms/`;
- a file under `tools/boss/app-macos/`, `tools/boss/app-ios/`, `tools/boss/installer/`, `lib/swift/` or `tools/capture-service/macos/`, whether or not a target uses it (the step runs a script from there directly);
- a file `MODULE.bazel` names, or that a `.bzl` file it names reads: a patch for a dependency, `Cargo.lock`, `Package.resolved`, a repository rule. Module extensions read these before there is a target graph;
- a source file, `BUILD` file or `.bzl` file of those targets or of anything they depend on, taken from Bazel's own graph. The graph also starts from the toolchains `MODULE.bazel` registers, from targets an rc file passes to a flag (`--run_under`), which no `BUILD` file mentions, from the macOS-only tests (so a change to anything one of them depends on selects the step), and from the manual-tagged Rust rules (so a protocol-only edit still selects the step when it is an input of a macOS-only live test);
- a deleted file, or a new `BUILD` file, in a package those targets depend on. Neither is in today's graph, and either can change what a glob there matches.

That is `bazel query 'rdeps(<step targets>, set(<changed files>))'` being empty, computed the other way round so that it does not depend on the agent being a Mac. `deps()` of the app reaches the Swift package repositories, and resolving those runs the Swift toolchain, which a Linux agent does not have. One `bazel query //...` lists every rule of this repository with its direct inputs, which loads only this repository's packages and fetches only rule sets, and a second query of the shared manual-Rust expression adds those rules as starting points; the script selects the macOS-only tests from the first query's result and walks from the step's targets itself. `//.buildkite/steps/tests:mac_app_build_decision_test` holds the rule to changed-file sets, and checks that the target patterns are the ones `mac-app-build.sh` builds and that the manual-Rust query matches the integrity helper.

**An engine change runs the step.** `//tools/boss/app-macos:Boss` bundles the engine and six other Rust binaries into the app, and `EngineReconnectIntegrationTests` runs the Swift client against an engine binary built from the same sources, so the Rust sources are inputs of the macOS targets and the rule treats them as such. Most pull requests change the engine, which is why the step still runs for most of them. Skipping it for engine-only changes would be a different rule, one that gives up running that test and the macOS build of those binaries before the merge queue; it is not what this step does.

**A protocol-only change still lints macOS-only live tests.** Linux `bazel-build-test` Clippy of `manual` targets uses `--skip_incompatible_explicit_targets`, so a macOS-only target such as `//tools/boss/engine/core:coordinator_codex_live_test` is a no-op there and does not satisfy the required check. When `mac-app-build` runs it reuses integrity's unscoped `clippy_manual_targets` and compiles those tests with Clippy without executing them or requiring credentials.

**What a skipped build looks like.** The build gets one step that reports `buildkite/mono/mac-app-build` either way. When the step is needed it is `pipeline-mac-app-build.yml`, the same step as in `pipeline.yml`. Otherwise it is `pipeline-mac-app-build-skipped.yml`: a step labelled `mac-app-build (skipped: no macOS app/installer targets affected)` that runs `echo` on a `bazel-any` agent and reports the same commit status, so the required check resolves to success within seconds. The `mac-app-build-decide` step's log lists the changed files and, when it runs the step, the files that are inputs.

Both uploaded steps have the key `mac-app-build-branch`, not `mac-app-build`. A step that its `if` excludes from a build still holds its key there, and Buildkite rejects an upload that uses the key again (`The key "mac-app-build" has already been used by another step in this build`). The key `mac-app-build` therefore always belongs to the step in `pipeline.yml`, which is the one merge-queue builds run; only the commit-status context is shared. A main schedule/UI/API release build uses `mac-app-build-release` in `pipeline-verify.yml` for the same reason.

**Boss.app assembly is skipped in PR and merge-queue builds.** Native `merge_group` events build and test the artifact-independent app and installer targets (see "Merge queue verification" above). When `mac-app-build` runs, its last stage assembles the app bundle: `//tools/boss/app-macos:Boss`, `//tools/boss/installer:boss_pkg_payload`, `//tools/boss/installer:boss_pkg_unsigned`, `//tools/boss/installer:release`, and the two tests that consume the payload (`boss_pkg_payload_contains_engine_binary_test` and `sign_boss_app_plan_test`). If every earlier stage passes, assembly almost always passes too, so `mac-app-build.sh` leaves those six targets out when `BUILDKITE_GITHUB_EVENT` is `merge_group`, `BUILDKITE_BRANCH` is a `gh-readonly-queue/*` branch, or the build is for a pull request (`BUILDKITE_PULL_REQUEST` is a number). Test invocations use `--build_tests_only` so wildcard selection cannot rebuild the omitted non-test targets. Everything else in the step (compiling every other app-macos and installer target, and running all Swift and artifact-independent installer tests) still runs, and the `buildkite/mono/mac-app-build` status is reported as usual. Builds of `main` (including schedule, UI and API release builds), of `release*` branches and of tags assemble, as does `mono-integrity` (`integrity-bazel.sh` builds `//...`). On release builds this is where the two payload tests gate publication; `boss-release-warm` does not build or test the bundle. There is no flag: the choice comes from the build's branch metadata, and a build that is not clearly a PR or queue build assembles. Nothing downstream consumes the bundle from `mac-app-build`: it uploads only `bazel-execlogs`, and `boss-release` depends on the step's success, not its outputs.

**It fails open.** The step is skipped only on an explicit decision to skip. If git or `bazel query` fails or does not answer within its limit, if the graph does not contain the step's targets or yields no macOS-only test, if the decision script crashes, if this agent's bazel server is held by an earlier job and cannot be released, or if the job is cancelled or times out before it has chosen, `mac-app-build-decide.sh` uploads the real step, and adds a warning annotation that says why. The job itself fails only when it could not upload a step at all; it is then retried, and a retry that finds the step already uploaded does nothing.

The query runs on the checkout's own bazel server, the one the next step on that agent will use, so the script takes its startup options from `bazel-startup-flags.sh`, as `ci-env.sh` does, and releases a stale server lock the same way. It does not source `ci-env.sh`: it builds nothing, so it needs no cache configuration, no remote execution and no repobin tools.

### `checks.sh`

Runs the `CHECKS.yaml` checks via `checkleft` (or the equivalent runner). Scoped to changed paths on PR builds. Clippy is gated by `bazel-build-test`, so `lint/rust` is disabled for mono. Does not invoke `jj`; base-ref detection uses git. checkleft provisions its own SHA-verified, pinned Node runtime.

## Agents and queue

Most steps run on the `bazel-any` queue (`${BUILDKITE_ANY_QUEUE:-bazel-any}` in `pipeline.yml`), a heterogeneous fleet mixing personal Macs and Linux cloud agents — see "Pushing from CI" below for why that matters. `mac-app-build` and `boss-release` pin to `macos-arm64` (`${BUILDKITE_MACOS_QUEUE:-macos-arm64}`) since they need a real Mac toolchain; `mac-app-build-decide`, and the step it uploads when `mac-app-build` is skipped, run on `bazel-any`. Each step's `ci-env.sh` / inline setup handles hermetic Rust and Bazel provisioning; see [`gce-agent-runbook.md`](gce-agent-runbook.md) for the real Linux host requirements.

For the Linux `bazel-any` hosts specifically — host inventory, the unprivileged-user-namespace requirement `linux-sandbox` depends on, the Bazel-server-restart procedure, and safe maintenance steps — see [`linux-agents-runbook.md`](linux-agents-runbook.md).

## Remote execution on macOS agents

On a Mac agent the verification steps do not build and test on the agent's own cores. Their bazel actions, tests included, execute on a pool of remote macOS workers, and the agent is a thin Bazel client. The Macs that run agents also serve as workers, and a step that builds locally competes with the worker on the same host: remote builds stall behind it and its own timing-sensitive tests flake. Linux agents have workers of their own and a narrower arrangement; see "Remote execution on Linux agents" below.

`ci-env.sh` makes the decision once per step, using `remote-execution.sh` (tested by `//.buildkite/steps/tests:remote_execution_test`). A step executes remotely only when all of these hold. A step that has not opted in, a platform with no workers, or an agent that does not name an endpoint, runs on the agent with the disk cache from `.ci.bazelrc`. An opted-in step whose executor stays unreachable fails; it never builds on the agent:

1. **The step opted in** by setting `CI_REMOTE_EXECUTION_ALLOWED=1` before sourcing `ci-env.sh`. `bazel-build-test.sh`, `mac-app-build.sh`, `checks.sh`, `integrity-bazel.sh`, `integrity-checkleft.sh`, `verify-boss-tag-cache.sh`, `boss-release.sh` and `boss-release-warm.sh` do. Opting in is explicit because a step's bazel command line and action environment are sent to the workers and stored in the remote cache, so for a step that passes credentials to bazel it is a decision about where those values may be stored, not a performance tweak. `boss-release.sh` passes the shake credentials through `--define` and opts in all the same: those values are compiled into the app it publishes, so the cache holds nothing the release does not. The other release steps (`changelog-release.sh`, `checkleft-release.sh`, `release-release.sh`, `repobin-release.sh`, `spoke-release.sh`, `nativelink-release.sh`) have not been through that review and stay local by design.
2. **There are workers for the agent's platform**: macOS, or Linux on x86-64. An agent only ever uses workers of its own platform, because the workers run its actions with its own toolchain paths.
3. **The agent's environment names an endpoint** in `CI_BAZEL_REMOTE_EXECUTOR` (`grpc://<host>:<port>`), exported by the Buildkite agent's `environment` hook on that host. The endpoint is host configuration and is deliberately not in the repo: every open branch carries its own copy of the CI files, so an endpoint written here would have to be rebased into each of them whenever it moved. Removing the variable from a host's hook returns that host to local builds from its next job, with no merge. A malformed value fails the step rather than falling back.
4. **The endpoint accepts a TCP connection and answers a request for its status page.** The probe is retried with backoff for 180 s so a routine hub restart is ridden through. If the endpoint still does not accept a connection, does not answer within 10 s (curl exit 28), or answers that a store has failed (HTTP 503), the step fails with an error annotation that names the executor's host, port and probe result. It does not build on the agent. The connection alone proves little: the kernel accepts one for a process that has stopped answering, and a bazel command sent to such a process has no per-RPC deadline. The same status request is repeated while the step's bazel commands run, so a hub that goes silent after the step has started is stopped with an annotation that names the executor. An endpoint that answers but serves no status page on that port is used as before, as is a probe that fails for any other reason (reset, TLS, HTTP/2-only): today's 1.6.6 hubs have no status page on the client port.

Each step logs the outcome as its `[ci-env] remote execution on|off: <reason>` group.

A step can also lose the executor after it has started. Three things bound that:

- **The scheduler fails an action it cannot run or keep running** (no worker connected, a worker lost too often, too many retries) within minutes, and the step fails with that error. `ci-env.sh` recognises these errors in the log of a failed bazel command (`ci_remote_failure_reason` in `remote-execution.sh`) and adds an error annotation saying that the executor failed, not an action of the change. Retry such a step once the executor is healthy.
- **The status watchdog in `ci-env.sh`** repeats the start-of-step status request every 15 s while the step runs, for every bazel client the step started — the `bazel()` wrapper and the clients repobin and checkleft launch with `Command::new("bazel")`. If the hub accepted a connection and then does not answer (curl exit 28) or answers 503, those clients are stopped and an error annotation names the executor's host, port and probe result. An unreachable hub is not treated as stuck. gRPC keepalive (`--grpc_keepalive_time=30s` on `ci-remote` / `ci-remote-linux`) is still set so the values live in the rc files; it was measured not to end a wait against a stopped hub (17 minutes with the 60s default).
- **`timeout_in_minutes` on every remote-enabled step** (`bazel-build-test`, `mac-app-build`, `checks` in `pipeline.yml`; the same steps plus `boss-release` and `boss-release-warm` in the release fragment; `integrity-bazel` and `integrity-checkleft` in the integrity pipeline) is the last resort if the watchdog cannot run. A Buildkite SIGTERM then names the executor immediately and runs a short (3 s) status probe to amend the annotation, so a silent hub cannot use up the cancel grace period before the log line is written. The verification-step values are about four times the slowest passing run of each step, not a budget to tune builds against.

The hub, its scheduler timeouts, its health check and what to do when it is unhealthy are in [`tools/remote-execution/README.md`](../tools/remote-execution/README.md).

When a step executes remotely, `CI_BAZEL_FLAGS` gains `--config=ci-remote --remote_executor=<endpoint> --remote_cache=<endpoint>`. `build:ci-remote` in `.ci.bazelrc` raises `--jobs`, forbids local fallback inside the step, selects `.bazelrc`'s `remote-tests` config so tests execute on the workers as well, sets `--grpc_keepalive_time=30s`, and turns on `--remote_cache_compression`, so blobs travel between the agent and the remote cache zstd-compressed. The disk cache stays on, in front of the remote cache.

Compression makes zstd support a requirement of the endpoint. Against an endpoint that does not advertise it, Bazel 9.1 fails the first action that touches the remote cache with `--remote_cache_compression requested but remote does not support compression`, so compression has to stay on at the endpoint for as long as `ci-remote` asks for it.

Things to know when changing a step or a test:

- **Outputs are not on the agent unless the step asks for them.** The workspace default is `--remote_download_outputs=minimal`. `bazel_verify_only build|test ...` (defined in `ci-env.sh`) is for commands run only for their result; on a remote step it also adds `--remote_download_minimal`. Pass `--remote_download_outputs=toplevel` when the next line runs, uploads or inspects the output. `test.log` and `test.xml` are downloaded either way.
- **A test must be able to run on a worker.** The test strategy is `remote` alone, so a test tagged `local`, `no-remote` or `exclusive` cannot be scheduled and fails the step. Use `exclusive-if-local` for a test that must not share a machine with its siblings when run locally. A test that needs a host tool must reach it the way `tools/test-sandbox/README.md` describes ("Remote execution on macOS workers").
- **Remote and local test results are cached apart** (`MONO_TEST_REMOTE_EXECUTION` in the `remote-tests` config), so a result produced on an agent never satisfies a remote step or the reverse.
- **The app release fails if the workers stop answering.** `boss-release.sh` uses the same `--noremote_local_fallback` as every other remote step. If the executor fails after `prepare` has pushed the tag, retry the step once it is healthy.
- **One output base sees both modes** while old branches and the other release steps still build locally. A remote step can read what a local step left in the disk cache, which is why `ci-remote` keeps the disk cache on. The other direction has no such bridge: when a local build needs an output that a remote build left only on the workers, the log shows `Lost inputs no longer available remotely`, and Bazel starts the build again by itself and rebuilds that output locally.

## Remote execution on Linux agents

A Linux x86-64 agent sends its bazel actions, tests included, to a pool of remote Linux workers and is left as a thin Bazel client. The decision is the same one, made by the same code under the same four conditions as on a Mac: the step opted in, the platform has workers, the agent's `environment` hook exports `CI_BAZEL_REMOTE_EXECUTOR`, and the endpoint accepts a connection. The Linux agents and the Macs name the same hub: one scheduler and one cache serve both. What keeps a Linux action off a Mac and the reverse is the `OSFamily` property, which every worker declares and the scheduler matches exactly. Linux builds send it; the macOS builds send nothing, and the hub fills in `macos` for an action that arrives without it ([`tools/remote-execution/README.md`](../tools/remote-execution/README.md), "Routing").

When a Linux step executes remotely, `CI_BAZEL_FLAGS` gains `--config=ci-remote-linux --remote_executor=<endpoint> --remote_cache=<endpoint>`. `build:ci-remote-linux` in `.ci.bazelrc` is `ci-remote` with one addition, and its tests rest on a different boundary:

- **Every action is tagged `OSFamily=linux`** (`--remote_default_exec_properties`). The scheduler matches that property exactly against what each worker declares, and an action without it is scheduled as a macOS action, so a Linux build that lost the tag would wait for a Mac. The tag is also part of every action's cache key, so a remote step and a step that built on the agent never share a result, in the remote cache or in the disk cache. The first remote step on a host therefore starts cold even if that host's disk cache is warm.
- **Tests run on the workers, inside the workers' own sandbox.** `test:ci-remote-linux --config=remote-tests` replaces `test:linux --strategy=TestRunner=linux-sandbox` for the step, so Bazel's `linux-sandbox`, which is the isolation boundary for a test on an agent, is no longer around the test. Every Linux worker instead runs each action, build or test, inside [`tools/test-sandbox/linux_remote_action_sandbox.sh`](../tools/test-sandbox/linux_remote_action_sandbox.sh): a read-only host, a private `/tmp`, new PID, IPC and network namespaces, and no view of `/home` or of the sockets under `/run`. The config is only sound while every worker on the endpoint runs that script; `tools/test-sandbox/README.md`, "Remote execution on Linux workers", has what it enforces and the gate to run before trusting a worker.

The things to know when changing a step or a test are the ones listed for the Macs above, with these differences:

- **A test must be able to run on a worker**, as on a Mac: the strategy is `remote` alone, so a test tagged `local`, `no-remote` or `exclusive` cannot be scheduled.
- **The network opt-in is the environment variable, not the tag.** A worker never sees a target's tags, so `requires-network` does nothing there. The worker's sandbox keeps the network for an action whose environment carries `MONO_TEST_ALLOW_NETWORK=1`, which `network_enabled_rust_test` and `network_enabled_twin_test` set along with the tag.
- **A leaked process does not outlive its action.** The action's PID namespace is torn down when its command exits.

The workers compile with the same host C toolchain the agents use (the C/C++ toolchain is the one Bazel detects on the agent, recorded by absolute path), so every Linux agent and worker must have the same compiler at the same paths. That is the same "identical host configuration" rule the Linux hosts already follow; see [`linux-agents-runbook.md`](linux-agents-runbook.md), which also covers where the workers run, how to install the sandbox and restart a worker, and how to switch an agent between remote and local builds.

## Remote execution priority

The remote workers serve every build, and when they are busy an action waits in the hub's queue. A build someone is waiting for, or one that delays others, should get a worker first. These are all the levels:

| Priority | Build                                   | Sent by                                                                                            |
| -------- | --------------------------------------- | -------------------------------------------------------------------------------------------------- |
| 40       | One the repo owner explicitly asked for | `--config=requested`, passed by hand (see below)                                                   |
| 30       | `pull-request-critical`                 | CI: a PR carrying `critical-priority`; urgent work uses the broken-main-fix level                  |
| 20       | `merge-queue`                           | CI: `BUILDKITE_GITHUB_EVENT=merge_group`, or a branch under `gh-readonly-queue/` or `trunk-merge/` |
| 20       | `pull-request-merge-requested`          | CI: a pull request carrying the `merge-requested` GitHub label when the step starts (see below)    |
| 15       | `pull-request-high`                     | CI: a PR carrying `high-priority`                                                                  |
| 10       | `main-or-release`                       | CI: a tag, the default branch or a `release*` branch, with no pull request                         |
| 5        | `pull-request`                          | CI: everything else, including a branch whose pull request does not exist yet                      |
| 3        | High or critical worker work            | Engine-written `.boss-agent.bazelrc` at worker launch                                              |
| 0        | Anything that sends nothing             | A worker's or developer's own build                                                                |

For the CI levels, `remote-execution.sh` sends `--remote_execution_priority=<n>` in `CI_BAZEL_FLAGS`, on Linux and macOS alike.

**Pull requests with an active merge request (`merge-requested`).** When the repo owner presses Merge, the Boss engine adds the `merge-requested` label on GitHub (and removes it when the merge request ends for any reason, reconciling on merge-poller passes so failed calls, crashes, and task changes self-heal). When a CI step starts for a pull-request build (numeric `BUILDKITE_PULL_REQUEST`, not `ui`/`api`/`schedule`), `remote-execution.sh` reads the live labels with `gh api repos/<owner>/<repo>/issues/<pr>/labels?per_page=100` (using the agents' existing `gh` credential; bounded by `CI_REMOTE_MERGE_REQUEST_LABEL_TIMEOUT_SECS`, default 10 s). It deliberately does **not** read `BUILDKITE_PULL_REQUEST_LABELS`, because Buildkite freezes that variable when the build is created; reading live also catches a Merge press shortly after a push. A build already running keeps its priority. If the labels cannot be read, the step logs the reason to stderr, uses ordinary `pull-request` priority (5), and does not fail. `clippy-manual-targets.sh` calls `ci_remote_build_type` directly without hitting GitHub, so marked PRs keep `--keep_going` like ordinary PR builds.

**Work priority.** The engine maintains `high-priority` and `critical-priority` from the bound work item's priority. The default-on `work_priority_labels` kill switch controls these labels; turning it off removes tracked labels. Reconciliation reuses merge-label persistence, retries, and the merge poller's existing label observations. It adds no GitHub reads and one write per label added or removed (two when changing between high and critical); failed writes retry with the existing backoff. CI uses the same single live label read for all three labels: critical wins over merge-requested, which wins over high. Unreadable labels still use 5. Worker launches write 3 for high/critical work through the existing `agent_bazel_config` switch, and clear the boost for subsequent ordinary work in the same workspace. Running builds keep their priority. Neither path selects `--config=requested`.

On `flunge/mono`, Buildkite's GitHub provider setting `provider.settings.build_pull_request_labels_changed` is `false` (and `cancel_running_branch_builds` is `false`), so adding or removing `merge-requested` neither starts a new build nor cancels a running one. Keep `build_pull_request_labels_changed` set to `false`.

**A higher number runs sooner.** The Remote Execution API text says the opposite; the hub's scheduler sorts the highest first. A pull request branch that predates the value 5 sends 0, so it ranks with workers' own builds until it is rebased. The priority is not part of an action's cache key, and nothing running is stopped for it.

**An action is passed over for at most 240 s.** After that (`max_priority_bypass_s` in [`hub.json5`](../tools/remote-execution/nativelink/hub.json5), which has the measurements behind the value) it goes ahead of everything that has waited less, whatever its priority. This applies to level 40 too: an action that has waited longer than 240 s still goes ahead of newer requested work, so a requested build can wait behind it. It can also still wait for a worker with room.

### A build the repo owner asked for: `--config=requested`

Use it only for a build the repo owner explicitly asked for, for example "install the app on my phone". The repo owner may use it, and so may an agent carrying out that request, for that build only. Agents doing ordinary work, including building, testing or validating their own changes, must never use it. No rc file, script default or CI step may select it.

```sh
bazel build --config=requested //some:target
tools/boss/app-ios/scripts/install-on-iphone.sh --requested --team ... --identity ... --profile ...
```

It has an effect only where actions execute remotely. The CI switch below does not affect it.

### The switch: `CI_REMOTE_EXECUTION_PRIORITY`

It is **on** (`1`) by default: a merge queue build sends 20, a main or release build 10 and a pull request build 5. The live hub must run a NativeLink that has the `queued-priority` fork change ([spinyfin/nativelink#14](https://github.com/spinyfin/nativelink/pull/14), `6b724d41e9af` or later) with the wait limit set. An older hub would order the queue by priority too, but with no limit on how long pull request work waits, and a merge queue build that needs an action a pull request already queued would wait at the pull request's priority. Merging a change to the hub does not roll it out: that is the approval "Roll out NativeLink hub `<version>`?" on a release build ([hub rollout](../tools/remote-execution/nativelink/release/README.md#hub-zstd-cas-rollout)).

Check it on the hub's host. This asks the running process, not a release bundle:

```sh
pid="$(systemctl show -p MainPID --value nativelink-macos-hub.service)"
"/proc/$pid/exe" --version        # nativelink 1.8.6+spinyfin.c19612069f4c, or a later fork commit
config="$(tr '\0' '\n' < "/proc/$pid/cmdline" | grep 'hub\.json5$')"
grep -n 'max_priority_bypass_s:' "$config"        # 240, not 0 and not missing
ps -o lstart= -p "$pid"; stat -c %y "$config"     # the process started after the file was written
```

- **On:** the default in `.buildkite/steps/remote-execution.sh` is `1`. Each CI build sends the priority for its type.
- **Off:** change that default back to `0` in a pull request. To turn it off without a merge, export `CI_REMOTE_EXECUTION_PRIORITY=0` in the agents' `environment` hooks: a value in the environment wins over the default, from each agent's next job. Actions already queued keep the priority they have.

Only `1` is on. When it is, the step's `[ci-env] remote execution on` line ends with the priority and the build type.

### Comparing wait times by build type

Compare the same busy hours of the week before and after the switch, for each build type and each operating system apart. Outside busy hours nothing waits and there is nothing to see.

1. Download the `bazel-execlogs/*/*.bin.zst` artifacts of the builds in those hours and convert them ("Diffing Bazel execution logs" below has the parser).
2. Keep the spawns with `runner: "remote"` and `cache_hit: false`. `metrics.queue_time` is the time the action waited in the hub's queue. Count a negative value as 0: the start time is from the worker's clock and the queue time from the hub's.
3. Group by build type, using the table above on the build's GitHub event (`BUILDKITE_GITHUB_EVENT`), branch (`BUILDKITE_BRANCH`), tag (`BUILDKITE_TAG`), pull request (`BUILDKITE_PULL_REQUEST`), and — to split repaired PR builds that ran after Merge was pressed from ordinary PR builds — the `[ci-env] remote execution on: ..., with priority <n> (<build-type> build)` line in the step log (`pull-request-merge-requested` with priority 20 vs `pull-request` with priority 5), and by `OSFamily` (none means macOS). Compare the median, p90 and p99.

Merge queue waits should fall and pull request waits should rise by less. If many pull request actions wait close to 240 s, the queue is mostly overdue work and priority no longer decides its order: the pool is too small for the load, and a different limit will not fix that. Before any priorities, in the four busiest hours of 2026-12-21 and 2026-12-22 (execution logs of 51 builds), Linux actions of merge queue builds waited 48 s at the median and 134 s at p99, and those of pull request builds 44 s and 123 s: the merge queue had no advantage.

## Pushing from CI (queue heterogeneity and push identity)

The `bazel-any` queue is a **heterogeneous fleet** mixing personal Macs and Linux cloud agents. Both currently push successfully to `spinyfin/mono`:

- **Personal Macs** run the agent under a real developer's user account using their `~/.ssh/` keys, so a push lands attributed to that person's personal identity.
- **Linux cloud agents push successfully too**, on the same ambient-credential path (`git push origin`, no scoped token). This is not a one-off: Buildkite build [1360](https://buildkite.com/flunge/mono-checkleft-release/builds/1360) had its `checkleft-release.sh prepare` phase land on `zoologist-1` (a Linux `bazel-any` agent) and push the `checkleft-v0.1.0-alpha.122` tag without error; sampling the `prepare` phase across builds 1250–1368 in `mono-checkleft-release`'s history shows it landing on a Linux agent (`zoologist-1`, `diziet-1`, `empiricist-1`/`empiricist-2`) in every sampled build, always succeeding. No push failure attributable to a read-only deploy key has been observed in that history.

`spinyfin/mono` itself has **zero deploy keys** registered (`gh api repos/spinyfin/mono/keys` returns none) — pushes from Linux agents are authenticated some other way (the agent's own ambient git/SSH credential, per `checkleft-release.sh`'s comment that "every worker can push to the repo"), not via a repo-level deploy key. The exact credential mechanism on the Linux hosts has not been independently confirmed from the host side (root access would be needed to inspect `buildkite-agent`'s `~/.ssh`), but the observed behavior across the sampled build history is unambiguous: Linux `bazel-any` agents pushing tags to `spinyfin/mono` succeed reliably, not intermittently. `.buildkite/steps/checkleft-release.sh`'s `prepare` phase pushes the release tag with plain `git push origin` on the ambient agent credential — see the comment and `die` message around the `git push origin "refs/tags/${NEW_TAG}"` call in `checkleft-release.sh` — and this has not flapped in the sampled history regardless of which agent (Mac or Linux) it landed on.

Pushes don't fail here, but they still land under different identities depending on which agent class ran the job — if you ever need to attribute a push (or diagnose a future auth failure), read the per-job agent (`bk api "pipelines/<p>/builds/<n>"` → `.jobs[].agent.name`) and the job log's `known_hosts` path (a path under a personal `/Users/<name>/.ssh` indicates a Mac/personal key).

## Debugging a red build locally

Each `steps/*.sh` script can be run directly from the repo root. To reproduce bazel steps with CI config:

```sh
# Reproduce bazel step with CI config
bazel test //... --config=ci
```

The CI config is in `.ci.bazelrc`.

### Diffing Bazel execution logs to diagnose cache misses

Every Bazel step sourcing `ci-env.sh` records a natively zstd-compressed compact execution log (`--execution_log_compact_file`) for each `build`, `test`, `run`, or `coverage` invocation under `bazel-execlogs/<job-id>/<seq>-<subcommand>.bin.zst` and uploads it as a Buildkite artifact (`01-build.bin.zst` is `ci-env.sh`'s `//tools/repobin:repobin` build; subsequent numbers are the step's own invocations, including `bazel` processes spawned by repobin and checkleft via a PATH shim). The flag does not alter action keys or cacheability, and `ci-env.sh` skips adding it when a caller already passes `--execution_log_*` (such as `verify-boss-tag-cache.sh`). Prepare, publish, and diagnostic steps that source `ci-env.sh` upload the same `bazel-execlogs/**/*` path.

To find why actions missed the cache between two builds of the same commit:

1. Download the matching `.bin.zst` artifact from both Buildkite jobs (for example `02-build.bin.zst` or `03-test.bin.zst`).
2. Check out `bazelbuild/bazel` at tag `9.1.0` (the pin in `.bazelversion`) and convert both compact logs with that tree's `//src/tools/execlog:parser`. The parser auto-detects the compact/zstd format from the file bytes, so the `.bin.zst` artifacts are passed in directly:

```sh
git clone --depth 1 --branch 9.1.0 https://github.com/bazelbuild/bazel.git
cd bazel
bazel run //src/tools/execlog:parser -- \
  --log_path=/path/to/build-a/03-test.bin.zst \
  --log_path=/path/to/build-b/03-test.bin.zst \
  --output_path=/tmp/build-a.txt \
  --output_path=/tmp/build-b.txt

diff -u /tmp/build-a.txt /tmp/build-b.txt
```

Look for spawns whose `cache_hit` flipped from `true` to `false`, and compare their `inputs` digests, `command_args`, and `environment_variables` in the diff.

## Required checks (branch protection and Trunk merge queue)

Required checks are managed via GitHub branch protection rules on `main` (PR head) and the Trunk merge queue's required-status list (construction branches). The check names Buildkite reports are `buildkite/mono/<step-key>` — `buildkite/mono/bazel-build-test`, `buildkite/mono/mac-app-build`, and `buildkite/mono/checks`. Treat these as a public contract — renaming a step key in `pipeline.yml` requires updating [`REQUIRED_CHECKS.md`](REQUIRED_CHECKS.md), GitHub branch protection, and Trunk in lockstep. The release fragment keeps the same contexts under distinct keys. The same three contexts are last-writer-wins on a shared construction commit, so `flunge/mono` must exclude `trunk-temp/*` at the pipeline level before Trunk tests any mono PR (see "Trunk `trunk-temp/*` branch filter" above). See [`tools/boss/docs/runbooks/mono-trunk-cutover.md`](../tools/boss/docs/runbooks/mono-trunk-cutover.md) for the Trunk queue configuration and cutover steps.

## Status

The pipeline is canonical — `bazel-build-test` is the source of truth for bazel build+test. `bazel-build-test.sh` uses `--config=ci`, which resolves to `--config=ci-linux` or `--config=ci-darwin` and sets `--disk_cache` to `/mnt/ssd/bazel/disk_cache` (Linux) or `/Volumes/ssd/bazel/disk_cache` (Darwin), defined in `.ci.bazelrc`.

Standalone Swift libraries under `//lib/swift/...` and the capture helper under `//tools/capture-service/macos/...` build and test in the macOS step. The Linux build, Clippy (including manual targets), and test selections exclude those trees because the Linux agents have no Swift toolchain.
