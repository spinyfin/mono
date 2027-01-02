- always use minimal bazel visibility, never default to public. Maintain bazel visibility health.
- Engine DB migrations use unique UTC `YYYYMMDD_HHMM_short_snake_name` ids in `tools/boss/engine/work-db/src/schema_migration_registry.rs`. Add a separate registry entry; never bump an integer counter or change a shipped id. Migrations from parallel PRs must be independent. If a migration depends on another PR's migration, wait for that PR to merge before building on it. See [database migrations](tools/boss/docs/database-migrations.md) for bootstrap, ordering, and upgrade tests.
- Documentation-only changes (markdown files, design docs, plans, READMEs) should be pushed directly to `main` instead of opening a PR.
- **HARD RULE: always use Bazel for local builds and tests. Never invoke `cargo build`, `cargo test`, `cargo fmt`, or any bare `cargo` command directly.** Direct `cargo` is slow, uncached, and does not match what CI builds. Bazel is the canonical, cached path — it is what CI runs, and it is what you must run locally. For the engine: `bazel test //tools/boss/engine/...`. `cargo fmt` is not a harmless exception to this: it shells out to `cargo metadata`, which creates a `target/` directory (with `CACHEDIR.TAG` and `.rustc_info.json`) even though it compiles nothing — it is still the forbidden bare-`cargo` shape. Use `bin/checkleft fix` to reformat Rust files, or `bazel run @rules_rust//tools/upstream_wrapper:rustfmt -- <files>` for an ad-hoc run. Never call bare `rustfmt`, `rustc`, `cargo`, or `rustup`: they resolve to host rustup proxies, which are not hermetic and may install a whole toolchain into a worker home. Use the hermetic Cargo wrapper documented below for dependency maintenance.
- **HARD RULE: `--remote_download_outputs=minimal` is the repository default** (root `.bazelrc`) so remote-cache hits stay off local disk unless needed. Pass `--remote_download_outputs=toplevel` only when you need a built output on local disk (for example a binary in `bazel-bin/`, a built app bundle, or a generated file). Tests must still run only via `bazel test`.
- **Run Clippy through Bazel.** Mono's `bazel-build-test` and `integrity-bazel` build phases apply `@rules_rust//rust:defs.bzl%rust_clippy_aspect` with `--output_groups=+clippy_checks` to their full target sets, including Rust tests. Locally run `bazel build --aspects=@rules_rust//rust:defs.bzl%rust_clippy_aspect --output_groups=+clippy_checks -- //... -//tools/boss/app-macos/... -//tools/boss/app-ios/... -//tools/boss/installer/... -//lib/swift/... -//tools/capture-service/macos/...` to match the PR target set. In a Boss worker, `--config=agent` (written to `.boss-agent.bazelrc` at spawn) already carries macOS CI's `--config=ci-strip` and pipelined compilation, so do not pass them again: a second `--config=ci-strip` is a different configuration and discards the analysis cache. Workers compile darwin_arm64 and reuse macOS CI's remote-cache results; Linux CI leaves pipelining off (`build:linux`). Outside a worker on macOS, add `--config=ci-strip --compilation_mode=fastbuild --@rules_rust//rust/settings:pipelined_compilation=true`. Shared `.bazelrc` settings deny warnings and print source locations and lint names; do not enable capture mode, which caps lints at warnings. Mono disables checkleft's `lint/rust` because diagnostics can appear in unchanged dependents; keep running `bin/checkleft run` for the other checks.
- **Remote Bazel fails fast; never use `--config=local-fallback`.** A machine whose `~/.bazelrc` names a remote executor/cache builds through `dev-remote`, which now fails the build promptly (about 30-60s, `Failed to query remote execution capabilities: ... <endpoint>`) when the endpoint is unreachable, instead of running every action on the laptop. If you see that error, the remote (usually Tailscale) is down: stop and report it. **Agents must never pass `--config=local-fallback` (or `--remote_local_fallback`) and must not work around the error with `--config=dev-local`.** Those exist only for the owner's deliberate interactive use: many concurrent agent builds falling back to local execution at once drove the laptop's load average past 120. See `tools/test-sandbox/README.md`, "Remote execution from a developer's Mac".
- **HARD RULE: run tests only via `bazel test`. Never execute a built test binary directly (`bazel-bin/...`), and never use `bazel run` on a test target as a substitute.** Both bypass `tools/test-sandbox/hermetic_test_wrapper.sh`, which `bazel test` applies via `run_under`. The wrapper redirects `HOME` into the test's private tmpdir and, on macOS, applies a seatbelt profile that denies writes under `/Users` and denies `process-exec` of `tmux`, `claude`, `codex`, and `gh`. Skip it and a test runs with your real `HOME` and no sandbox — it can write into live Boss state under `~/Library/Application Support/Boss` and reach the real tmux server. A test result obtained outside the sandbox is not evidence: a test that passes unsandboxed can fail under `bazel test` and vice versa. If a test fails only outside the sandbox, that is not flakiness — do not dismiss it as environmental. `--test_filter` does work for `rust_test` here (mono patches `TESTBRIDGE_TEST_ONLY` support into the rules_rust that rules_rs pins — see `third_party/patches/rules_rs-rules_rust-test-wrapper.patch`) and for macOS XCTest targets that use `//tools/test-sandbox:macos_direct_test_runner` (`ClassName` or `ClassName/testMethod`; see `tools/test-sandbox/README.md`). A filter that matches nothing fails loudly rather than reporting an empty green run. It is still usually unnecessary — Bazel's own change detection already scopes a run to what's affected — but narrowing with `--test_filter` is never a reason to run a binary out of `bazel-bin/`.
- `checkleft` (the linter) lives in this repo, at `tools/checkleft/` — it is not a standalone external repo. Don't go hunting elsewhere for it; it's published to crates.io and released as prebuilt binaries from here (see `tools/checkleft/docs/buildkite-release-setup.md`). A private manual playground that _consumes_ those prebuilts (Rust + Bazel, rules_multitool) lives at `brianduff/checkleft-sandbox` — see `tools/checkleft/docs/checkleft-sandbox.md`.
- **Checkleft bypass directives are uniform.** Every bypass is `BYPASS_<NAME>=<reason>` with a free-form reason; a check must never define its own directive syntax or parse limits, counts, flags or other data out of the reason. Thresholds and parameterised exceptions belong in `CHECKS.yaml` or a separate reviewed mechanism. See the design principle in `tools/checkleft/userdoc/docs/bypass.md`.
- **Run `bin/checkleft run` with no flags.** Its change detection scopes the run to what you actually touched, which is what makes it fast in a monorepo — no SHA or base-ref plumbing needed. **Do not run `checkleft --all`.** It is reserved for CI's dedicated integrity pipeline, for work that modifies checkleft itself, or for a case with a strong stated justification. `--all` is not a stricter superset of the default: checks with `changed_lines_only` become a no-op under it, so it reports every pre-existing violation in the repo and buries the findings that belong to your change.
- **Where `checkleft` comes from in a local workspace.** `bin/` at the workspace root is repobin-managed and gitignored. In CI, `.buildkite/steps/ci-env.sh` populates it with `repobin install --bin-dir bin/`; in a cube workspace, the `repobin-tool-shims` step in `.cube/setup.yaml` populates it on every lease with symlinks to `tools/repobin/shim/repobin-shim.sh`, which builds `//tools/repobin:repobin` with bazel on first use and dispatches through `repobin exec`. Either way `bin/checkleft` is `//tools/checkleft:checkleft_opt` built from this checkout — an opt-transitioned wrapper around `//tools/checkleft:checkleft`, also used by CI. Every shim invocation prints a `repobin-shim: checkleft -> //tools/checkleft:checkleft_opt built from <workspace> …` line on stderr so a transcript shows which binary ran, and `bin/checkleft --version` must match `version` in `tools/checkleft/Cargo.toml`. It never falls back to PATH: if `bin/` is missing, run `bash tools/repobin/shim/install-workspace-shims.sh` from the workspace root (that script applies this repo's skip/require policy from `tools/repobin/shim/workspace-shim-policy`, so it does not shim engine-owned `boss`/`boss-event`/`bossctl`/`cube` and it requires `bin/checkleft`); if bazel fails, the shim aborts and says why — fix that, do not substitute another binary. **Never run a `cargo install`ed or otherwise PATH-resolved `checkleft`**: `~/.cargo/bin/checkleft` is an ancient crates.io build whose verdict means nothing here. The push gate blocks when a declared workspace checkleft is missing, fails, or times out, and names the repair instead of approving an unchecked push. Inside a Boss worker session a bare `checkleft` is refused outright by the PreToolUse launch guard whenever the engine pinned one for this workspace — the worker must run `bin/checkleft` (or `"$CHECKLEFT_BIN"`) instead. The engine's own worker-bin launcher exists as a second line of defence for invocation paths the guard does not see: there, a bare `checkleft` dispatches through the engine-owned repobin (`repobin exec checkleft`, built from this checkout) and exits 127 with an explanation rather than searching PATH when the engine resolved no repobin.
- **HARD RULE: do not wrap `bazel build`, `bazel test`, `bazel run`, or `checkleft run` in a shell `timeout`.** Bazel's own per-test timeouts (test size and timeout attributes) are what bound tests. A build that is still compiling with no errors is making progress, even when it is slow because other builds share the machine. If a wait bound is needed (for example a polling yield), keep polling the running command instead of killing it. If a hard cap is ever unavoidable, it must be at least two hours, and a timeout must never be treated as a reason to rerun the same command under the same cap.

## No mirror tests

Do not write "mirror tests". A mirror test restates production data or structure in a second, hand-maintained copy, then asserts the two copies agree. Examples: a hand-written list of constants compared against a registry; a count assertion, especially one with an offset like `len() + 1`; a test that re-lists enum variants, flag names, routes or config keys.

Mirror tests are harmful in both directions: a correct change fails until someone also updates the copy, and a real bug (something added but never registered) passes silently because the copy was never updated either. Real example: `attention_kinds::tests::every_attention_kind_constant_in_the_crate_is_registered` in `tools/boss/engine/storage-values` compared a hand-written list plus 1 against the registry length. It broke `main` after two PRs correctly added and registered kinds, and it had also missed a kind that was never registered.

Instead, do one of the following:

- Keep one source of truth, for example a macro or table that generates both the items and the list of all items, and check that the two sets match.
- Make the invariant compile-time, for example with exhaustive matches.
- Test behaviour, not inventory.

If a mirror seems unavoidable, derive the expected set from the same source rather than writing it out by hand. This is a rule, not a suggestion: automated PR reviewers flag newly added mirror tests as findings.

## No Boss work-item ids in PRs, commits, or source

`spinyfin/mono` runs `boss-ism/pr-text-leakage` (changeset scope) and
`boss-ism/file-text-leakage` (changed-lines file scope) in root
`CHECKS.yaml`. Both forbid internal Boss work-item id shapes
(`T<n>` / `P<n>`) in worker-authored text:

- **PR titles and bodies**, and **commit messages** — hard error via
  `boss-ism/pr-text-leakage` (`\b[TP]\d{2,}\b`). A PR cannot cite the
  work-item id that spawned it, and the check also trips on incidental
  text such as a quoted commit title that embeds a short id like
  `(T` + digits + `)`.
- **Source and docs** — `boss-ism/file-text-leakage` flags the same
  shape on changed lines (floored at three digits to avoid ISO-8601 /
  percentile false positives). Confirmed when a recovered patch whose
  comments cited a work-item id failed local `checkleft run`.

**Cite the public PR instead** (e.g. `mono#2303`), never the work-item
id. Do not reference a work-item id _anywhere_ a worker writes —
commit messages, code comments, design docs, or PR body.

If you hit this check, **fix the text at the root**. Do not add a
bypass, exclusion, or allowlist entry for the check. That is the same
root-cause rule as the section below.

## Operational docs workers should know

Boss operational, forensic, recovery, and runbook docs are indexed in [`tools/boss/docs/operational-docs.md`](tools/boss/docs/operational-docs.md). It is a lookup, not up-front reading: when a specific question comes up about how an engine, app, or worker subsystem behaves, find the matching entry and read that doc instead of guessing.

## Prefer crates over modules for distinct units of functionality (Rust)

We generally keep distinct units in their own crates rather than as modules inside a larger crate: bazel incrementality is per-crate, so smaller crates mean smaller rebuild and retest scopes. When adding or extracting such a unit, it is OK to do light dependency/interface refactoring to support the split — e.g. introduce a small trait or plain context type at the boundary, or move shared types down into a lower-level crate. Keep each crate's dependency list minimal and the edges one-directional: a transport/utility/pipeline crate must never import from the higher-level crate that consumes it; if a cycle threatens, the shared types belong in a lower crate, not in the consumer. "Generally" means use judgment: a tiny glue module doesn't need a crate; a unit with its own vocabulary, tests, and multiple consumers does.

Precedent: the `claude_client` extraction (PR #1702) pulled the Claude API transport out of `engine/core` into `tools/boss/claude_client`, with a one-way `engine` → `claude_client` edge.

### Design new functionality as focused crates, not additions to large ones

Anywhere in mono, design new functionality as a focused, modular crate/package (or put it in an existing focused one) instead of growing an existing large crate. Large crates are for thin wiring only.

**Why.** In the Boss engine, `engine/app/src` grew from 108k to 185k lines and `engine/core/src` from 210k to 280k between Nov 22 and Dec 15. Single rustc actions now dominate CI (`app_test` ~190 s, `engine_lib_test` ~170 s, `app` ~95 s, Linux median) and PR CI p50 went from ~4 to ~11 min. An earlier crate-split project extracted many crates, and the big ones regrew within weeks because new work kept landing in them.

- **Default for a new capability** (subsystem, service, protocol surface, reconciler/sweep, or any large feature): its own crate, or an existing focused crate. A large crate's change should be thin wiring: construction, registration, routing.
- **Before adding code to a large crate, answer:** does it really need that crate's private internals, or could it depend on a narrow trait or contract crate? Would editing it force every downstream test binary to recompile?
- **Tests:** do not add another `rust_test(crate = <big lib>)` target; it recompiles the whole crate. Prefer tests in the new crate, put integration tests in separate test crates against a test-support API, and keep in-crate unit tests small.
- **Dependencies:** a new crate depends on contract or value crates, never on the large consumer crate. Keep the graph acyclic and shallow so crates compile in parallel and invalidate narrowly.
- **Cost:** a new crate costs about 4 fixed files (`BUILD.bazel`, `Cargo.toml`, the root `Cargo.toml` members, `Cargo.lock`) plus 2–3 per consumer. That is acceptable and expected; do not avoid a crate to save files.
- **Boss engine:** `tools/boss/engine/app` and `tools/boss/engine/core` (runtime) are the crates to keep thin. See `tools/boss/docs/designs/shorten-the-boss-engine-s-rust-build-critical-path.md`.

### Crate sources live in the crate's own folder

A crate's sources live in that crate's own folder. Extracting a crate means moving its files there in the same PR.

Do not use `#[path]`, `include!`, filegroups, cross-package source labels, or symlinks to compile another package's source files, and do not carve files out of a package with `exclude` lists so another target can claim them.

Shared test helpers go in a `testonly` library, not in several targets' `srcs`.

This applies to first-party code. Third-party patches and generated sources are not covered.

### Rust dependencies and lockfiles

Third-party crates are resolved by [rules_rs](https://github.com/hermeticbuild/rules_rs) from the workspace `Cargo.toml` / `Cargo.lock`. `MODULE.bazel.lock` records only per-crate registry metadata, so editing a member manifest (adding `{ workspace = true }`, changing a description) does not rewrite it. A third-party version or crate change does, typically by one facts line.

- Add or bump a third-party crate in the root `[workspace.dependencies]` (and in the member that uses it). Keep `Cargo.lock` in step: rules_rs never writes it, and a member dependency missing from that member's lockfile entry is silently omitted from the generated graph until compile time. Use the hermetic Cargo, not a PATH `cargo`, with minimal-update commands:
  - After editing member or workspace manifests: `bazel run @rules_rust//tools/upstream_wrapper:cargo -- update --workspace` (re-resolves only what changed).
  - For a targeted third-party version bump: `bazel run @rules_rust//tools/upstream_wrapper:cargo -- update -p <crate> --precise <version>`.
  - Reserve `generate-lockfile` for deliberate full dependency refreshes: when `Cargo.lock` already exists, `generate-lockfile` re-resolves every crate in the graph to its latest compatible version and rewrites the matching `MODULE.bazel.lock` facts lines.
- Then run `bazel mod deps --lockfile_mode=update`. For a first-party-only manifest edit this should leave `MODULE.bazel.lock` byte-identical; include the lockfile only when the facts actually change.
- BUILD files name third-party crates as `@mono_crates_rs//<crate>` and load `all_crate_deps` from `@mono_crates_rs//<cargo package name>:data.bzl`. Pass `cargo_only = True`: BUILD files name workspace members explicitly, and without it rules*rs returns them too. Procedural macros come back in the same list as libraries and the `rust*\*`rules sort them into`proc_macro_deps`, so there is no separate request for them. `MODULE.bazel`sets`incompatible_no_root_alias_targets`and`incompatible_no_root_crate_data`on`crate.from_cargo`, so `@mono_crates_rs//:<crate>`and`@mono_crates_rs//:defs.bzl` do not exist. Do not hard-code canonical crate repository names.

## Hard constraint: fix failing checks at the root cause; never bypass them

When a CI check or repository check (checkleft, file-size, lint, test) is failing, fix the underlying problem. The following are forbidden bypasses — do NOT do any of them:

- Adding a file to a check exclusion or allowlist (`CHECKS.yaml` `exclude_files`, checkleft excludes, lint-disable comments, etc.) to suppress the failure.
- Setting `allow_bypass`, using an override flag, or invoking any bypass/override mechanism on a check.
- Passing `--no-verify` / skipping git hooks; adding broad `#[allow(...)]` / `// swiftlint:disable` / `# noqa` annotations solely to suppress a warning or error.
- Deleting, `#[ignore]`-ing, `xfail`-ing, skipping, or weakening assertions in a failing test to make it pass.
- Raising a threshold or limit (e.g. `max_lines` in a file-size check) solely to accommodate the offending file without reducing its size.

Required behavior: fix the real problem — split the oversized file, fix the lint/compile error, fix the test failure, resolve the root cause. If a check genuinely SHOULD be relaxed (a legitimately needed exclusion or threshold change), that is a human decision — STOP and surface it for operator approval with full justification. Do not decide this autonomously.

**Named exception:** a mechanical `change/file-count` refactor, as documented in the section below and in [`tools/boss/docs/change-file-count-protocol.md`](tools/boss/docs/change-file-count-protocol.md).

### `change/file-count` failures: split automatically

The 45-file `change/file-count` limit in `CHECKS.yaml` stays. Feature work over it still splits: estimate the footprint early; if the change will exceed 45 files, stop adding scope and follow the split protocol in [`tools/boss/docs/change-file-count-protocol.md`](tools/boss/docs/change-file-count-protocol.md). The engine auto-applies a named first PR as a prerequisite. It asks Split / Bypass limit only when the change is still within 20% of the limit and the split is clunky; it asks Yes / No when no coherent split exists.

**Mechanical refactor exception.** A mechanical refactor (moving files, a crate extraction, a coordinated rename, with no behaviour change) may exceed the limit. Apply `BYPASS_CHANGE_FILE_COUNT=Mechanical refactor: <what moved>` in the commit description without asking, and say so in the PR body. Content changes beyond what the move needs go in their own PR. Never choose a worse permanent source layout, API, or abstraction to fit the limit. If the good layout does not fit and the change is not mechanical, split along capability lines.

**Small-overage allowance.** A PR whose cumulative non-deleted file count against its base is over 45 but at most `ceil(45 * 1.1)` (50) is allowed without a split or owner question, for first implementations and revisions alike. Report the count through the split proposal; when the `file_count_small_overage_allowance` kill switch is on, the engine records the allowance on the work item and returns the exact `BYPASS_CHANGE_FILE_COUNT=Small-overage allowance: N / 45 files (within 50-file allowance)` line to put in the commit description. The review guide and PR merge-gate details show the overage plainly. The allowance is not planning budget: estimate early and split before building when the change is heading past 45; it absorbs small overruns, typically review or CI fixes. A revision that pushes an allowed PR past 50 takes the existing split path, and with the kill switch off behaviour is exactly as before. The `CHECKS.yaml` limit stays 45; the allowance exists only through the recorded engine path.

## Builder pattern convention

Structs with **more than 5 fields** in `boss-protocol` (and in `boss-engine`'s internal types) use `#[derive(bon::Builder)]` with `#[builder(on(String, into))]`. This prevents additive-change PRs from touching every construction site across the repo.

Rules:

- `Option<T>` fields are automatically optional in the builder (bon defaults them to `None`).
- Non-optional fields that have a sensible runtime default (e.g. `autostart = true`, `priority = "medium"`, `last_status_actor = "human"`) carry `#[builder(default = ...)]`; use the existing `default_*()` helpers from `types.rs`.
- Fields with no sensible default remain required in the builder — omitting them is a compile error.
- When adding a new **optional** field to a builder-equipped struct: add `#[builder(default)]` (or `#[builder(default = expr)]`) alongside any `#[serde(default)]`. Existing construction sites need no changes.
- When adding a new **required** field: that is an explicit breaking change — call it out in the PR description. All construction sites must be updated.
- The production **DB mapper functions** (`map_task`, `map_product`, etc. in `work.rs`) continue to use struct literals — they must explicitly set every field from named columns, and a compile error when a new column isn't mapped is desirable. Do not convert DB mappers to builder calls.
- When calling `Option<String>` setter methods on a builder with `on(String, into)`: pass the inner string value directly (e.g. `.started_at("2026-01-01")`), **not** wrapped in `Some(...)`. To pass a dynamic `Option<&str>` or `Option<String>`, use the `maybe_field_name()` variant (e.g. `.maybe_repo_remote_url(repo)`).

Structs currently on the builder pattern: `Task`, `WorkExecution`, `Product`, `Project` (all in `boss-protocol/src/types.rs`).

## Kill switches for engine changes

**Every potentially breaking new behaviour in the Boss engine ships behind a runtime kill switch.** Even when the task does not explicitly ask for one, declare a typed `KillSwitch` (`declare_flags!` in `<owning-crate>/src/flags.rs`, listed by `bossctl flags`, read via `flags.is_enabled(&SOME_FLAG)`) for any change that could break or degrade Boss in production, so it can be turned off at runtime with no code change, restart, or database edit, restoring the previous behaviour. This includes: blocking, gating, rerouting, or refusing work; quota and limit enforcement; admission control; routing changes; new or changed calls to GitHub or other external services (including polling, sweeps, watchers, and their rates); new background or periodic activity; and changes to merge, review, CI, or dispatch flow. Do not add files under `tools/boss/engine/feature-flags/src/flags/`.

- **Default the flag ON** when the change is an ordinary improvement. It is an emergency off switch, not a launch gate. Default it OFF only for changes the task explicitly says to launch dark. Use `ExperimentFlag` / `RouteTrialFlag` for experiments, and `LastingOption` (with an owner-facing `keep_reason`) only for options meant to stay indefinitely.
- **Exit condition (7 days on):** a `KillSwitch` continuously `on` for 7 days is removed by the engine's cleanup sweep, together with its `off` branch and tests. A switch turned `off` restarts the clock.
- **Name the flag in the PR body** (and whether it defaults on or off) so reviewers and operators can find and toggle it immediately.

## Running Boss itself

Never launch the installed `/Applications/Boss.app`, never `open -a
Boss`, and never start an engine that can reach production state.
This machine is someone's laptop: an unisolated app launch puts a
window on their screen and terminates the engine they are using.
Bare `bazel run //tools/boss/app-macos:Boss` (no isolation env) is
also blocked.

To exercise a real engine, start an isolated one:

```sh
env -u BOSS_EVENTS_SOCKET bazel run //tools/boss/engine/core:engine -- \
  --socket-path /tmp/boss-test-$(uuidgen).sock
```

Any `--socket-path` other than the production socket puts the engine
in test-fixture mode, where the db, events socket, pid file and
control token are all derived from that socket's path — this
includes the legacy `/tmp/boss-engine.sock`, which is a test
fixture, not a safe alternative. Unset
`BOSS_EVENTS_SOCKET` because your pane inherits one pointing at
production. Point a client at the same `--socket-path` to drive it.

`bazel build` and `bazel test` are unaffected.

## Requested builds: `--config=requested`

`--config=requested` (and `install-on-iphone.sh --requested`) puts a build's remote actions ahead of all other queued work. **Use it only for a build the repo owner explicitly asked for, and only for that build.** Agents doing ordinary work, including building, testing or validating their own changes, must never use it, and must never set `--remote_execution_priority` by hand. See [Remote execution priority](.buildkite/README.md#remote-execution-priority).

## Diagrams in documentation

Diagrams are optional. When a diagram helps explain architecture, data flow, a sequence, or a state machine, use a fenced `mermaid` code block rather than ASCII art or images. Keep diagrams small and labelled; they render in the Boss app and on GitHub.
