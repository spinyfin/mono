# Running checks

Use the repo wrapper:

```bash
./tools/checks <subcommand> [flags]
```

The wrapper builds and runs the checks binary (preferring Bazel, falling back to Cargo).

## Subcommands

## `run`

Run configured checks for a computed change set.

```bash
./tools/checks run [--all] [--base-ref <ref>] [--format <human|json>] [--show-progress[=<bool>]] [--timings] [--external-checks-url <url>]
```

Flags:

- `--all`: run checks for all tracked files.
- `--base-ref <ref>`: run checks against changes since `<ref>`.
- `--format human|json`: output format (`human` default).
- `--show-progress[=<bool>]`: show the interactive progress UI (see below). Auto-detected by default.
- `--timings`: print where the wall-clock time went (see below). Off by default.
- `--external-checks-url <url>`: fetch an external root `CHECKS.yaml` or `CHECKS.toml` and merge it before local config resolution.

Behavior:

When a diff adds, edits, renames, or deletes `CHECKS.yaml` or `CHECKS.toml`,
`run` also checks every tracked file below each affected configuration directory.
This includes untouched files and untouched lines in changed files. Both the old
and new directories of a renamed configuration are covered. Current inherited
rules apply after a configuration is deleted. Metadata and change-size checks
still run against the original diff, even when that pass reports findings.
Ordinary changes retain diff scope; `--all` remains an explicit integrity scan.
An unresolved changeset or failure to enumerate expanded coverage fails visibly.

- Exit code is `1` if any check reports an `error` finding.
- `warning` and `info` findings do not fail the command.

### Interactive progress UI (`--show-progress`)

When `run` is attended at an interactive, color-capable terminal it shows a live
progress display: failures and warnings stream into a scrolling log area while a
pinned status block at the bottom shows one line per check —

```text
⠹ typo: checking 12 files [1s]          (in progress; spinner + elapsed)
✔ workflow/shell-strict: 12 files passed [0ms]   (done, clean)
✖ file/size: 2 files failed [123ms]     (done, with findings)
```

A check that completes faster than a short debounce never flashes a spinner — it
settles straight into its result line.

This is presentation-only: it never changes which checks run, the findings, or
the exit code. Detection follows checkleft's existing color handling:

- **On** by default only when both stdout and stderr are interactive terminals,
  color is enabled, and the run is not in CI. Honors `NO_COLOR` / `CLICOLOR`.
- **Off** by default for pipes, redirects, CI, `--format=json`, and `NO_COLOR`.
- `--show-progress=false` forces it off; the resulting output is byte-identical
  to the non-interactive path. `--show-progress` (or `--show-progress=true`)
  forces it on.
- `CHECKLEFT_SHOW_PROGRESS=false` (or `0`) forces the UI off from the
  environment, and `true` (or `1`) forces it on. An explicit `--show-progress`
  wins.

### Timing breakdown (`--timings`)

`--timings` (or `CHECKLEFT_TIMINGS=1` in the environment, for when something
else runs checkleft for you) prints a breakdown to stderr after the run. It
works with `run` and `fix`, with either `--format`, and whether the run passes
or fails. It is reporting only: it does not change which checks run, what they
find, or the exit code.

```text
timings: 9.500s total
timings: phases, in order
timings:    0.120s  resolve change plan
timings:    0.140s  build runner
timings:    0.240s  resolve changeset and descriptions
timings:               0.090s  jj diff x2
timings:               0.110s  jj log x3
timings:    9.000s  run checks
timings: checks, slowest first (they run concurrently, so these overlap)
timings:    8.500s  lint/rust (3 files)
timings:               0.610s  bazel query
timings:               7.800s  bazel build  [waited for another Bazel command; discarded Bazel's analysis cache]
timings:    0.400s  format/rust (3 files)
timings:               0.280s  wait for `@rules_rust//tools/upstream_wrapper:rustfmt`, which another check is resolving
timings:               0.050s  rustfmt x3
timings:               19 more checks, each under 0.005s
```

- **Phases** are the sequential steps of the run and add up to roughly the
  total. The indented lines under a phase are the commands it ran that do not
  belong to any check, such as the VCS commands that work out what changed.
- **Checks** each report their own wall clock. Checks run concurrently, so the
  per-check times overlap and do not add up to the `run checks` phase.
- The indented lines under a check are what it spent that time on: each
  subprocess it started (repeated ones are merged, `x3`) and the host-side
  steps that are not the check's own logic, such as loading the wasm component
  or building and removing a sandbox. Host-side steps under 5 ms are left out,
  and checks that took less than that are counted on the last line instead of
  listed.
- A `wait for …` line is time a check spent waiting on another check in the
  same run: for the wasm component or the Bazel-provided tool that check was
  already loading (each is loaded once and shared), or, before a long Bazel
  build, for the other checks' short Bazel commands to go first.
- A `bazel` line is marked when Bazel reported that the command **waited for
  another Bazel command** (a Bazel server runs one command at a time, so a
  check queues behind your own `bazel build` or `bazel test` in the same
  workspace) or **discarded its analysis cache** (the command's options
  differed from the previous command's). Neither shows up in the command line,
  and either can make a fully cached build slow.
- A subprocess that **exits non-zero** is marked `[failed, exit N]` with the
  exit status, and one that **times out** is marked `[timed out]`. A check may
  still treat a non-zero exit as findings rather than an execution error; the
  mark is so the report does not look like a successful command.

## `list`

List check IDs configured for the computed change set.

```bash
./tools/checks list [--all] [--base-ref <ref>] [--external-checks-url <url>]
```

If no checks apply, output is:

```text
No configured checks found.
```

## Common workflows

Run on current local diff:

```bash
./tools/checks run
```

Run all checks locally before large refactors:

```bash
./tools/checks run --all
```

Use base ref in CI-like flows:

```bash
./tools/checks run --base-ref main --format=json
```

## PR workflow integration

Use `./tools/create-pr` for `gh pr create` and `gh pr edit` paths.

- It runs `./tools/checks run` first.
- Emergency local bypass for this pre-PR gate:

```bash
FLUNGE_SKIP_CHECKS=1 ./tools/create-pr create ...
```

`FLUNGE_SKIP_CHECKS=1` skips the preflight check run in `tools/create-pr`; it does not disable CI checks.
