# checkleft

Status: experimental / under active development. Not yet recommended for
general use. The CLI behavior, built-in checks, and library API may change
without notice.

`checkleft` is a repository convention checker. It exists to enforce a
repository's house rules — naming conventions, forbidden imports, file-size
limits, doc-link integrity, and similar policies — at change-review time. It
runs a configured set of checks against the files in a source tree and reports
findings as human-readable output or JSON, so the same rules can guard a CI step
and a local pre-push run. It ships as both a standalone CLI (`checkleft`) and a
library, and is a standalone developer tool independent of the Boss automation
system.

## Architecture

`checkleft` is organized around a small set of cooperating abstractions:

- **Change detection.** Rather than scanning the whole tree, a run normally
  evaluates only what changed. The change-detection layer classifies the
  environment (PR build, merge-queue build, push-to-main, or a local branch),
  resolves the default/integration branch, computes the correct base commit, and
  produces a `ChangePlan` (a scoped diff, an "all files" plan, or an empty plan).
  It shells out to `git`/`jj` to inspect repository state and fetch history when
  a shallow clone lacks the needed commits.

- **Configuration.** `CHECKS.yaml` / `CHECKS.toml` files are discovered from the
  repository root down to each evaluated file; a config resolver merges them so
  child directories can extend or override the root. A root config (or a CLI
  flag) may also pull in an externally hosted config before local overrides
  apply.

- **Checks.** Every check implements a small `Check` / `ConfiguredCheck` trait
  pair and is keyed by id in a registry. **Built-in checks** are compiled in
  (the Rust/Bazel/workflow/docs conventions). **External checks** are resolved
  from packages — referenced by file path or as generated/exec implementations —
  letting a repo (or a shared, remotely hosted config) define checks that aren't
  baked into the binary. External checks run either as WebAssembly Component
  Model artifacts (component mode, via `wasmtime`) or as declarative invocations
  (declarative mode, where the framework owns binary execution and transform).

- **Runner and output.** The runner takes the change plan, the resolved config,
  and the registry, schedules each applicable check, applies per-check policy
  (severity overrides, bypasses), and collects `Finding`s into a `CheckResult`.
  Findings carry a location, message, remediation, and optional suggested fix,
  and serialize to the same JSON shape whether produced by a built-in or
  external check.

The crate is consumed both as the `checkleft` binary and as a library; external
check packages are an extension point rather than a compile-time dependency.

## Install

```bash
cargo install checkleft
```

## Usage

Run from the root of a Git or Jujutsu repository:

```bash
checkleft run
checkleft run --verbose
checkleft run --all
checkleft run --external-checks-file /path/to/shared/CHECKS.yaml
checkleft run --external-checks-url https://example.com/CHECKS.yaml
checkleft list
```

### JSON output

checkleft run --format json emits an object with a results array containing the
CheckResult values and a pr_description_surface status (scanned, not_applicable,
or unavailable). Consumers that previously iterated the top-level array should
iterate .results[] instead.

### Change detection is automatic

`checkleft run` (no flags) detects which files changed on its own. It
classifies the environment — PR build, merge-queue build, push-to-main, or
local branch — and computes the correct base commit without any help from the
caller. **No SHA or base-ref plumbing is needed in the CI step or repo
integration.**

For a repo using Buildkite or a similar CI system the entire CI step is:

```bash
bin/checkleft run
```

The flags below exist as **escape hatches** for unusual situations:

| Flag                      | When to use                                                                                                                                                                                                                                                                                                                                                         |
| ------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `--base-ref=<sha>`        | Override the auto-detected base (e.g. a custom merge strategy that produces a non-standard HEAD layout).                                                                                                                                                                                                                                                            |
| `--all`                   | Scan the entire repository regardless of what changed — catching and fixing pre-existing violations that per-diff runs would miss. Never use `--all` in a per-PR CI pipeline or to validate your own diff; the only sanctioned automatic use is a dedicated repo-integrity pipeline. Otherwise it is for deliberate manual sweeps and for work on checkleft itself. |
| `--default-branch=<name>` | Tell checkleft the default branch name when it differs from `main` (e.g. `master`, `trunk`).                                                                                                                                                                                                                                                                        |

`checkleft` looks for `CHECKS.yaml` or `CHECKS.toml` files from the repository
root down to the file being evaluated.

### Exit codes

`checkleft run` and `checkleft fix` use three distinct exit codes so a caller
can tell "the gate ran clean", "the gate ran and found problems", and "the gate
could not run at all" apart — the third case demands a different response
(fix the environment) than the second (fix the code), and must never be
confused with the first (nothing to do):

| Code | Meaning                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          |
| ---- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `0`  | Clean pass: either checks ran and found nothing, or there genuinely were no changes to check.                                                                                                                                                                                                                                                                                                                                                                                                    |
| `1`  | Checks ran and at least one `Error`-severity finding was reported, **or** checkleft failed for any other reason (bad config, git failure, etc.). Note this code is not exclusive to check findings.                                                                                                                                                                                                                                                                                              |
| `3`  | checkleft could not gather the inputs needed to run: it could not determine what changed — a missing merge base (root commit, unrelated histories, an unresolvable `--base-ref`), a detached HEAD with no accessible parent commit, or a shallow clone whose history never reaches the base even after deepening — or the GitHub API timed out while retrieving a PR description (after retries). This is **never** treated as "no changes"; it always fails loudly instead of silently passing. |

### Run before every push

`checkleft install` drops a git `pre-push` hook that runs `checkleft run`
against the outgoing changes before each push, so a convention violation is
caught locally instead of on CI:

```bash
checkleft install      # install the pre-push hook (idempotent)
checkleft uninstall    # remove it (alias: checkleft install --remove)
```

The hook is recognised by a marker line, so re-running `install` is a no-op,
and `install` / `uninstall` never touch a `pre-push` hook you wrote yourself.
When a check fires, fix the finding or add a `BYPASS_<CHECK>=<reason>` directive
to the commit message or PR description (see the bypass docs).

> **jujutsu note.** `jj git push` is a native implementation that does **not**
> run git hooks, so this hook does not fire for jj-driven pushes. In a
> jj-based workflow, run `checkleft run` before pushing (or wire it into your
> push tooling) rather than relying on the git hook.

> **`bazel run` note.** Under `bazel run`, Bazel chdirs into the target's
> runfiles tree. checkleft therefore honours `BUILD_WORKING_DIRECTORY` (the
> directory from which `bazel run` was invoked) so change detection still
> scopes against your real working copy — the same scope `cube pr create`'s
> push gate sees when it spawns checkleft with the workspace as cwd. Without
> that, a monorepo `bazel run //tools/checkleft -- run` can resolve thousands
> of spurious paths against bazel's execroot and report a false pass.

The root config can also set `settings.external_checks_url` to merge an
externally hosted root config before applying local root and child overrides.
The CLI flag `--external-checks-url` provides the same behavior for repos that
do not yet have a root config file.

## Minimal config

```yaml
checks:
  - id: typo
    check: typo
```

## Stale-exclusion auditing

Exclusions in a `CHECKS` file (e.g. a check's `exclude_structs` / `exclude_files`
list) are easy to add and easy to forget. Once the reason an exclusion existed
goes away — the excluded struct gains a builder, a referenced file is deleted —
the entry becomes dead weight that quietly weakens coverage.

`checkleft` audits for this. When a file an exclusion depends on changes in the
diff, the owning check re-evaluates that exclusion as if it were not present; if
the rule now passes without it, `checkleft` reports a finding **on the
`CHECKS` file entry itself** telling you the exclusion can be removed. The audit
is diff-gated (it only re-evaluates exclusions whose dependencies changed) and
fails safe (an exclusion whose dependency can't be pinned to concrete files is
never flagged).

Severity is configurable, globally via `[settings]` and per-check via
`[checks.policy]`. The default is `warning`; set `error` to fail CI on dead
exclusions, or `off` to disable the audit:

```toml
[settings]
# Global default for every check in this subtree (off | warning | error).
stale_exclusion_severity = "error"

[[checks]]
id = "rust/giant-structs"

[checks.policy]
# Per-check override of the global default.
stale_exclusion_severity = "warning"
```

## Surfacing findings in the GitHub UI

`checkleft run --annotations=<mode>` surfaces findings directly in the GitHub UI
— as inline PR-diff annotations, a checkleft-named entry in the Checks tab, or
alerts in the Security / code-scanning tab. Three backends are available:

| Backend                                                 | When to use                                                            |
| ------------------------------------------------------- | ---------------------------------------------------------------------- |
| `--annotations=gha`                                     | GitHub Actions; zero credentials                                       |
| `--annotations=check-run`                               | GHA or Buildkite; own "checkleft" check in the Checks tab              |
| `--annotations=sarif --annotations-out=checkleft.sarif` | GHA or Buildkite; Security tab alerts (requires GHAS on private repos) |

See [`docs/surface-findings-github-ui.md`](docs/surface-findings-github-ui.md)
for workflow YAML snippets, required permissions/secrets, and setup instructions
for each backend.

## Manual playground (checkleft-sandbox)

A private scratch repo, [`brianduff/checkleft-sandbox`](https://github.com/brianduff/checkleft-sandbox), exercises checkleft as an external consumer (prebuilt binary via rules_multitool, real Rust + Bazel tree). It is not part of automated testing. Operator notes: [`docs/checkleft-sandbox.md`](docs/checkleft-sandbox.md).

## Notes

- `checkleft` shells out to `git` or `jj` to discover repository state.
- Some built-in checks are specific to Bazel- or monorepo-style workflows.

### Check subprocess environment

npm bindings use Node **24.8.0**, downloaded from nodejs.org and checked against
embedded SHA-256 digests before extraction. The platform-specific distribution
is published atomically in checkleft's platform cache directory. macOS and Linux
on x86-64 and ARM64 are supported. Linux requires glibc **2.28 or newer** and
`getconf` for detection; musl/Alpine and older glibc hosts are unsupported, even
when using the musl checkleft binary. Use a supported glibc host for npm checks.
Other platforms fail closed. No host Node or
npx is consulted. Cache misses require network access. Package versions remain
pinned by each check's npm binding.

Check invocations, fixes, version probes and provisioning subprocesses clear the
ambient environment. PATH contains the resolved executable's directory, other declared tool directories, followed
by `/usr/bin:/bin:/usr/sbin:/sbin`. HOME and XDG_CONFIG_HOME point to a temporary
empty directory; LANG and LC_ALL are `C`, and TZ is `UTC`. The only inherited
variables are RUNFILES_DIR, RUNFILES_MANIFEST_FILE and TEST_SRCDIR (Bazel tool
runfiles), TMPDIR (temporary storage), and SYSTEMROOT (platform support), plus the network-transport variables HTTP_PROXY,
HTTPS_PROXY, NO_PROXY, ALL_PROXY (upper and lower case), SSL_CERT_FILE,
SSL_CERT_DIR and NODE_EXTRA_CA_CERTS.
RUSTUP_TOOLCHAIN, NODE_OPTIONS, ambient npm settings and user configuration are absent.
For npx, checkleft sets npm_config_cache to its own persistent cache and npm
user/global config paths to the empty HOME.
A check can explicitly declare string values in its CHECKS configuration under
`config.environment`, including HOME when user configuration is intentional. PATH remains framework-owned
and cannot be overridden.

Bazel and Bazelisk launchers are exempt from clearing: they run with the
caller's exact environment, the startup flags from `CI_BAZEL_STARTUP_FLAGS`
and, on `build`/`cquery`, the per-command flags from `CI_BAZEL_FLAGS` (CI's
`--config`, disk-cache GC cap, and the step's `--compilation_mode` /
`--config=ci-strip`), so server and cache keys match ordinary
builds. Those flags stay off `query`. The one addition is `USE_BAZEL_VERSION`, set from workspace
`.bazeliskrc` first, then `.bazelversion`, so the user version pin cannot
override the repository pin. A conflicting inherited `USE_BAZEL_VERSION` is an
error: unset it or match the repository pin. Other user `~/.bazeliskrc` keys,
including `BAZELISK_BASE_URL` and `BAZELISK_HOME`, still apply; checkleft does
not relocate Bazelisk caches or replace its download configuration.
Hermeticity of Bazel actions belongs in the repository's `.bazelrc`.
Repositories remain responsible for pinning their Bazel toolchains
and explicit path bindings. `format/rust` requires its rules_rust wrapper:
failure to resolve it is an error, with no PATH rustfmt fallback.
