# Engine feature flags

`boss-feature-flags` provides toggleable on/off switches for optional or
risk-bearing engine behaviours. Each flag is a human-flippable kill switch:
the engine consults it on every consumer-side check, so flipping a flag
changes behaviour live with no rebuild and no redeploy. Flags surface in the
macOS app under **Debug → Feature Flags**; toggling one there sends a
`set_feature_flag` RPC to the engine, which honours the new value immediately.
Flags can also be inspected and changed from the command line with
`bossctl flags list`, `bossctl flags set`, and `bossctl flags unset` through
the same engine RPCs.

This system is the implementation of incident 001 action item #5; see
`tools/boss/docs/postmortems/incident-001-pr-fan-out.md` §5 for the
motivation. In short: any engine behaviour that is (a) optional-for-correctness,
(b) has non-trivial blast radius when wrong, and (c) is hard to reason about
should be gated behind a flag the human can flip the moment they see it
misbehaving.

## Architecture

There are three pieces. A **registry** (per-file flags and experiments) is the single source of truth
for which flags exist, their human-readable descriptions, their grouping
category for the debug pane, and their defaults. A thread-safe **store**
holds an in-memory map of overrides keyed by flag name, falling back
to the registry default for any flag without an entry, and mirrors
that map to a TOML file. `set` writes an explicit override, `unset` removes
the override so the flag falls back to its registry default again, and
`is_overridden` (also surfaced as `overridden` on `FeatureFlagSnapshot`)
distinguishes an explicit on-disk override from a registry default. Consumers
call one method — `is_enabled("name")` — at the site they want to gate.

`boss-feature-flags` is a leaf crate with no internal dependencies. It is
consumed by `boss-engine`, which re-exports it as `crate::feature_flags`,
constructs the store at boot from the Boss state root, and shares an
`Arc<FeatureFlagsStore>` across the subsystems that need it (the completion
handler, the runner, and the `ServerState` that backs the RPC handlers). The
`list_feature_flags` / `set_feature_flag` / `unset_feature_flag` RPCs operate
against the registry generically — they never name individual flags, so adding
a flag needs no protocol or UI change.

## Adding a flag

Two steps; the first adds one new file and edits nothing shared.

**1. Register the flag.** Create `src/flags/<your_flag_name>.rs`:

```rust
use crate::FeatureFlagSpec;

/// Debug-pane position: lower sorts first, ties break by name.
pub const RANK: u32 = 1000;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "your_flag_name",
    description: "What this flag does and what the off-position means.",
    category: "completion", // group label in the debug pane
    default_enabled: true,  // see §Safety contract
    capability_id: None,
};
```

That is all. The build collects every file in `src/flags/` into `REGISTRY`
(a Bazel genrule over `glob(["src/flags/*.rs"])`; `build.rs` does the same
under Cargo), so neither `lib.rs` nor `BUILD.bazel` names the flag and two
PRs adding flags never conflict. The file name is the module name, so use
the flag name. Each file is spliced into a module, so use `//` comments, not
`//!`. `REGISTRY` sorts per-file flags by `RANK` (ties by name). Ranks may share
values, so independent additions need no rank allocation or shared edits.
`registry_baseline_order_is_pinned` protects existing order while allowing new entries.
Public string key constants and `u64` treatment constants in entry files are
re-exported automatically at the crate root; no central export list is needed.

**Experiments and companion flags.** A `src/flags/` file may also declare,
alongside or instead of `SPEC`:

```rust
use crate::{ApplicableDrivers, ExperimentFocus, ExperimentLane, ExperimentSpec, FeatureFlagSpec};

pub const YOUR_EXPERIMENT_EXPERIMENT: &str = "your_experiment";
pub const YOUR_EXPERIMENT_AB_SPLIT_FLAG: &str = "your_experiment_ab_split";
pub const EXPERIMENT_PRIORITY: u32 = 15; // lower wins a lane first
pub const EXPERIMENT: ExperimentSpec = ExperimentSpec {
    key: YOUR_EXPERIMENT_EXPERIMENT,
    lane: Some(ExperimentLane::WorkerPrompt),
    requires: &[],
    splits: true,
    focus: ExperimentFocus {
        primary_stage: "filed_work", // must name a pipeline stage; see usage-report
        applicable_drivers: ApplicableDrivers::All,
        run_predicate: None,
    },
};
// Companion flags (e.g. the `_ab_split` flag), each with a rank.
pub const COMPANIONS: &[(u32, FeatureFlagSpec)] = &[/* ... */];
```

The build collects them into `EXPERIMENT_REGISTRY` (ordered by priority, ties
by key) and
`REGISTRY`. Lane precedence is the priority order, not file order.
`primary_stage` must name a known pipeline stage; usage-report tests enforce this.

**Typed experiment keys.** The file name must equal the experiment's key
(`src/flags/<key>.rs`); the build fails otherwise. For each file declaring
`EXPERIMENT` the build generates `ExperimentKey::<KEY>` (for example
`ExperimentKey::YOUR_EXPERIMENT`), which carries the registry entry:
`ExperimentKey::YOUR_EXPERIMENT.spec()` needs no lookup and cannot fail. Each
`src/retired/<key>.rs` file likewise generates `RetiredExperimentKey::<KEY>`, a
separate type for historical reports that never converts into an
`ExperimentKey`. Retiring an experiment deletes its `EXPERIMENT` declaration, so
its `ExperimentKey` constant disappears and every remaining reference stops
compiling: the build and Clippy catch it, not a test run. Refer to registered
experiments through `ExperimentKey`, never through `experiment_spec("…")` with
`expect`. Text from outside the engine (CLI arguments, recorded arm sets,
protocol input) becomes a key only through `ExperimentKey::parse`,
`RetiredExperimentKey::parse` or `KnownExperimentKey::parse`, which return
`UnknownExperimentKey` rather than panicking. The string-keyed functions and
`*_EXPERIMENT` string constants remain while call sites migrate.

Per-file modules are public under `boss_feature_flags::flags`. Declare constants
with entry-specific names such as `YOUR_EXPERIMENT_EXPERIMENT` and
`YOUR_EXPERIMENT_AB_SPLIT_FLAG` in the same file. Exported string and treatment
constant names must be unique across `src/flags/`, because they are automatically
re-exported at the crate root. Import them downstream as
`boss_feature_flags::YOUR_EXPERIMENT_EXPERIMENT` or through
`boss_feature_flags::flags::your_experiment::YOUR_EXPERIMENT_EXPERIMENT`. No shared
root export list needs editing; existing root exports remain available for compatibility.

**2. Check it at the consumer site.** Anywhere the engine wants to
gate optional behaviour:

```rust
if !self.feature_flags.is_enabled("your_flag_name") {
    return /* the off-path outcome */;
}
```

`feature_flags` is `Arc<FeatureFlagsStore>`; the completion handler
holds one (`with_feature_flags(...)`), and any subsystem that needs
its own can take an `Arc<FeatureFlagsStore>` parameter from
`ServerState::feature_flags`.

That's it. No protocol changes, no UI changes — the debug pane lists
every registered flag automatically, and the engine RPC handlers
(`list_feature_flags`, `set_feature_flag`) operate against the
registry without knowing which flags exist.

## Safety contract

**Default ON unless the flag is known-risky.** A new flag's default
governs the behaviour of every install that has never opened the
debug pane. If you flip the default to OFF, every running engine
that hasn't toggled the flag loses the gated behaviour on the next
release. The default-ON rule means:

- Most flags wrap a feature in a "kill switch" — leaving the feature
  ON for everyone, available to be killed by hand.
- A flag whose default is OFF is really a "manual opt-in" feature.
  Use sparingly; most things that are off-by-default should not be
  in the codebase yet. Experiment flags (below) are a deliberate case
  of this: they ship off by design.

**The flag is the kill switch, not the design.** Flags are for cases
where you want a human-toggleable escape hatch from a behaviour that
is broadly correct but occasionally wrong. They are not for permanent
configuration knobs (use the metadata KV or a config file for those)
and they are not for hiding incomplete features (don't ship code
that doesn't work yet).

## Experiments

A token-spend experiment is a change that half of PR families get and half
do not, measured against each other and stopped in one click. It is built
from the flags above rather than beside them:

- **One registry entry.** `EXPERIMENT_REGISTRY` collects per-file declarations of each
  experiment's `key`, optional `lane`, the flags it `requires`, and whether it
  `splits`. Explicit priority determines lane order.
- **Flags in the ordinary registry**, category `experiments`: `<key>` (default
  **off**), `<key>_ab_split` (default **on**; only for experiments that
  split) and one master switch, `token_experiments` (default **on**). Three
  states result: off, split (half of families treated) and all (every family
  treated). An experiment key is a manual opt-in by design, so the "default ON"
  rule in the safety contract below does not apply to it: every experiment
  ships inert.
- **A pure assignment.** `experiment_state` turns flag values into a state
  (applying the master switch, required flags and the lane rule: when two
  experiments in one lane are on, the one with the lowest priority runs and the other
  is held) and `assign_arm` turns a state and a bucket in `[0, 100)` into an
  arm. The bucket is a hash of the PR family and the experiment key, computed
  by the work database, so this crate takes no dependency on it. Below 50 is
  treatment.
- **A canonical record.** `ExperimentArmSet` is the arm of every experiment
  that was running at a launch, encoded as a sorted JSON object
  (`{"worker_autocompact":"treatment"}`; `{}` when nothing ran). The engine writes
  it into the execution's launch record and reuses it for later runs of the
  same execution; see
  [`tools/boss/docs/token-experiments.md`](../../docs/token-experiments.md).

Consumers never read an experiment flag directly. The runner resolves the
arm set once per launch (`FeatureFlagsStore::resolve_experiment_arms`), turns
it into plain options for the prompt composer and the drivers, and passes the
rest of the engine the recorded set.

To add an experiment: create a per-file declaration with `EXPERIMENT`,
`EXPERIMENT_PRIORITY` and flags with category `experiments` (a test fails if the two
registries disagree), and add its section to the operator doc. A key names one
treatment for its whole life: change a threshold under a new key, and never
reuse a key. Retire an experiment by removing its `EXPERIMENT` declaration (which
removes `ExperimentKey::<KEY>`) and adding `src/retired/<key>.rs` with a
`pub const RETIRED: RetiredExperiment` and a `pub const ORDER: u32` for its
retirement order. Bazel and the Cargo fallback collect these files into
`RETIRED_EXPERIMENTS`
(dropping one removes its treatment, flags, and registry entry);
`boss cost experiment <key>` still reports recorded arms and says the
experiment is retired.

## Route trials

A route trial gives a new driver, model, tier or role a fixed share of
eligible work and measures it against comparable work routed normally. It is
declared in the same per-file way as an experiment: one `src/flags/<key>.rs`
file that exports `SPEC` (the on/off flag, default **off**, category
`experiments`) plus `TRIAL` and `TRIAL_PRIORITY`. The build collects every
`pub const TRIAL` into `ROUTE_TRIAL_REGISTRY`, ordered by priority, ties by
key. Tests specific to one trial live in its flag file; shared lane and key
tests live in `src/experiments/tests.rs`.

```rust
use crate::{
    EXPERIMENT_FLAG_CATEGORY, FeatureFlagSpec, Products, Repos, RouteTrialSpec, TrialCandidate,
    TrialEligibility, TrialGuardrails, TrialRootEligibility,
};

pub const RANK: u32 = 2000;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "route_trial_example",
    description: "What this trial sends to the candidate, and that it ships off.",
    category: EXPERIMENT_FLAG_CATEGORY,
    default_enabled: false,
    capability_id: None,
};
pub const TRIAL_PRIORITY: u32 = 10; // lower wins the Routing lane first
pub const TRIAL: RouteTrialSpec = RouteTrialSpec {
    key: "route_trial_example",
    candidate: TrialCandidate::Driver("agy-3p"),
    eligibility: TrialEligibility {
        classes: &["implementation"],
        roles: &[],
        root: TrialRootEligibility {
            effort_levels: &["trivial", "small", "medium"],
            reasoning: &["standard"],
            products: Products::All,
            repos: Repos::All,
        },
    },
    treatment_buckets: 10, // of 100
    guardrails: TrialGuardrails::DEFAULT,
};
```

The file name must equal the trial's key (`src/flags/<key>.rs`); the build
fails otherwise. Candidate, eligibility, share and guardrails are named by
string, so this crate has no engine dependency. An engine test fails if a
trial names an unknown class or driver.

**The share is part of the key.** Flags are booleans, and a changeable share
would change who is enrolled, which is a new population. The owner's control
is on or off. Changing `treatment_buckets` (or eligibility) requires a new
key, typically a version suffix. There is no `<key>_ab_split` companion: a
running trial always splits at its compiled-in share. Families whose bucket
is below that share are treatment; the rest are control.

**Lane.** Trials occupy `ExperimentLane::Routing`. One trial splits in that
lane at a time, by the same first-registered-wins rule as experiments. A
held trial records nothing. Trials are not gated by `token_experiments`;
the trial's own flag is the switch.

The production trial currently declared is `bedrock_opencode_trial_5pct`
(`TrialCandidate::Driver("bedrock")`, 5 treatment buckets, Standard-reasoning
implementation and revision). A `*_fixture.rs` file is collected into unit
tests only, so both the Bazel genrule and the Cargo fallback stay covered
without depending on that live candidate.

## File format and race semantics

The store writes its state to
`~/Library/Application Support/Boss/feature-flags.toml` (a temp dir in
tests). The file is a flat `flag_name = bool` mapping; flags that are
absent fall back to the registry default. Example:

```toml
detect_pr_cold_fallback = false
```

Writes use a temp-then-rename, so a concurrent reader either sees the
old file or the new one — never a half-written file. The in-memory
map is the source of truth between reads; `set` updates the map
_before_ it writes, so the next consumer-side `is_enabled` call sees
the new value the instant the RPC returns.

Stale entries in the file (names that no longer match any registered
flag) are dropped on load. Unknown flags are forward-compat: an older
engine binary loading a file with a future flag silently ignores it. A
malformed file makes `load` return an error rather than panic, so the
engine can log and continue on its existing in-memory state.

Per-flag state-duration metadata (`enabled`, `since_epoch_secs`, and
whether the timestamp is `exact` or a first-seen lower bound) is
persisted in a sibling `feature-flags-state.toml` sidecar next to
`feature-flags.toml` using the same atomic temp-then-rename write path.
The sidecar also has an `experiments` table recording each effective state
(`off`, `held`, `split`, or `all`), its timestamp, and exactness. Older
flags-only sidecars seed experiment timing from the latest relevant flag
record; experiments with possible lane or exclusive-pair holders retain
that time as a no-later-than bound.
Keeping timestamps in a sidecar leaves `feature-flags.toml` a flat
`flag_name = bool` mapping for older engines and hook scripts.
