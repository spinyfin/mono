# Engine feature flags

`boss-feature-flags` provides toggleable on/off switches for optional or
risk-bearing engine behaviours. Each flag is a human-flippable toggle:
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
call one method — `is_enabled(&SOME_FLAG)` — at the site they want to gate.

`boss-feature-flags` is a leaf crate with no internal dependencies. It is
consumed by `boss-engine`, which re-exports it as `crate::feature_flags`,
constructs the store at boot from the Boss state root, and shares an
`Arc<FeatureFlagsStore>` across the subsystems that need it (the completion
handler, the runner, and the `ServerState` that backs the RPC handlers). The
`list_feature_flags` / `set_feature_flag` / `unset_feature_flag` RPCs operate
against the registry generically — they never name individual flags, so adding
a flag needs no protocol or UI change.

## Adding a flag

Declare each new flag next to its implementation in `<owning-crate>/src/flags.rs`.
New files under this crate’s legacy `src/flags/` directory are forbidden;
existing declarations can still be edited or deleted during migration.

```rust
use boss_feature_flags::{declare_flags, FlagDate, KillSwitch};

declare_flags! {
    pub const EXAMPLE: KillSwitch = KillSwitch {
        name: "example",
        category: "completion",
        description: "Enable the new completion behaviour; off restores the old path.",
        default_enabled: true,
        capability_id: None,
        added_on: FlagDate::new(2026, 12, 31),
    };
}
```

The macro emits typed constants, `FLAGS: &[FlagEntry]`, and `FLAG_DECLARATION`.
Export the module, add the owning crate’s `FLAG_DECLARATION` to
`app/src/flags.rs::ENGINE_DECLARATIONS`, and read `flags.is_enabled(&EXAMPLE)`.
The app joins declarations with the legacy registry and injects the result
into `FeatureFlagsStore::with_registries` at boot. New declarations follow
legacy entries; declaration order determines lane priority for new experiments.
The settings RPCs continue to use the injected store, with no schema change.

Choose one required lifecycle type. **Only `KillSwitch` and `LastingOption`
are wired for typed lookups today.**

- `KillSwitch`: requires a valid UTC `added_on: FlagDate`. Seven continuous
  days on is the retirement condition; turning it off resets the soak clock.
  Read with `flags.is_enabled(&EXAMPLE)`.
- `LastingOption`: requires an owner-facing `keep_reason` of at least 15
  non-whitespace characters, without placeholder text. It never auto-expires.
- `ExperimentFlag` and `RouteTrialFlag` exist as declaration types (keys are
  checked at const evaluation) but **must not be declared yet**. Arm
  assignment, `ExperimentKey::parse`, `is_token_experiment_flag`, retired
  lookups, routing, admission, and `bossctl` still iterate the legacy static
  registries (`EXPERIMENT_REGISTRY`, `ROUTE_TRIAL_REGISTRY`,
  `RETIRED_EXPERIMENTS`). A typed trial would show a toggle that never
  assigns anyone. `flag_wiring_test` rejects joined `ExperimentFlag`,
  `RouteTrialFlag`, and typed retired records until those readers consume
  `ENGINE_EXPERIMENTS` / `ENGINE_ROUTE_TRIALS` / `ENGINE_RETIRED_EXPERIMENTS`.
  Keep editing existing `src/flags/` experiment and trial files; new files
  there remain forbidden.

Cross-crate experiments belong in `boss-experiments` once the joined-list
readers land. Change kind by editing the typed declaration, preserving its
name and default. A kill switch becoming permanent replaces `added_on` with
`keep_reason`; experiment retirement retains its historical outcome. Never
delete an option merely because it has not changed.

`bazel test //tools/boss/engine/app:flag_wiring_test` scans production modules
in the actual engine dependency graph. It rejects unjoined declarations,
duplicate names, non-legacy string lookups, duplicate experiment/trial keys,
retired-key reuse, and typed experiment/trial/retired declarations. It also
checks saved settings and state timestamps. Legacy `&str` and borrowed
`String` lookups remain compatible until migration completes. New kill
switches and lasting options use typed constants.

**Spoke and ad-hoc stores.** `FeatureFlagsStore::new` loads only the legacy
registry. A typed `is_enabled(&SOME_FLAG)` call against that store still
honours the declaration's `default_enabled`; it does not silently read as
`false` when the name is absent from the legacy list. On-disk overrides apply
only when the store was built with `with_registries` (app boot injects
`ENGINE_FLAGS`). Spoke hosts use `peek_enabled` with a legacy name constant
and a `FeatureFlagsStore::new` replica; they do not see joined typed specs.
To honour overrides for a typed flag, pass the joined list into
`with_registries` rather than constructing `FeatureFlagsStore::new`.

## Safety contract

**Default kill switches ON; default OFF only for an explicitly requested dark launch.** A new flag's default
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
is broadly correct but occasionally wrong. Permanent optional capabilities use `LastingOption` with a reason.
Kill switches are not for hiding incomplete features (don't ship code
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

Do not declare new experiments with `ExperimentFlag` until routing and
lookup helpers consume `ENGINE_EXPERIMENTS`. Legacy per-file declarations
and generated `ExperimentKey` constants remain the live path. Existing
historical outcomes remain readable.

## Route trials

A route trial gives a new driver, model, tier or role a fixed share of
eligible work and measures it against comparable work routed normally.
`RouteTrialFlag` is the future declaration type; production routing and
admission still iterate `ROUTE_TRIAL_REGISTRY`, so a typed trial is not
assigned. Existing per-file trials retain their legacy registration.
`flag_wiring_test` rejects a joined `RouteTrialFlag` until those readers
consume `ENGINE_ROUTE_TRIALS`.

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
