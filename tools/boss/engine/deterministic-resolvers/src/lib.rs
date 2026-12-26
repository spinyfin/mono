//! Deterministic resolver framework — rung 0 of the merge-conflict
//! escalation ladder described in
//! `docs/designs/merge-conflict-reduction-and-fast-resolution-for-parallel-tasks.md`
//! (§"Rung 0 — Deterministic resolvers").
//!
//! The engine core stays agnostic to any particular repo's tooling: all
//! format knowledge lives behind the [`DeterministicResolver`] trait and
//! its [`ResolverRegistry`], which is the extension seam the design calls
//! out: built-ins today, plus [`RecipeResolver`] and
//! [`KeepBothRuleResolver`] — the declarative mechanism (design
//! §"Extension mechanism — declarative resolution recipes") — for
//! user-configured per-path rules that don't warrant a compiled-in
//! resolver. See [`recipe_config`] for the rule formats and their
//! boss-side config file, which [`ResolverRegistry::with_rules_from_base`]
//! turns into registered resolvers. This crate is standalone and
//! unit-tested against fixture conflicts; it is wired into
//! `conflict_watch` via `boss_engine_core::conflict_ladder::attempt_rung0`,
//! live by default (see that module's `RUNG0_APPLY_LIVE`) whenever the
//! `conflict_ladder_mechanical_rebase` feature flag is enabled.

mod command;
pub mod conflict_lockfiles;
mod keep_both;
mod lockfile;
#[cfg(test)]
mod lockfile_base_tests;
mod recipe_config;
mod registry;
mod resolvers;

use std::path::Path;

use async_trait::async_trait;
pub use boss_conflict_diagnosis::ConflictedFile;

pub use keep_both::{InsertionKind, KeepBothResolution, KeepBothScope, keep_both_insertions};
pub use recipe_config::{ConflictRecipe, ConflictRecipesStore, ConflictRules, KeepBothRule};
pub use registry::{DeclinedFile, FailedFile, RegistryResolution, ResolvedFile, ResolverRegistry};
pub use resolvers::{
    BazelModuleLockResolver, CargoLockResolver, GeneratedLockResolver, InvalidRecipe, KeepBothRuleResolver,
    KeepBothUnionResolver, RecipeResolver, is_generated_lockfile, rustfmt_command,
};

/// Ladder-fixture constructors that inject a
/// [`boss_command_runner::CommandRunner`]. Production code uses
/// [`BazelModuleLockResolver::new`] / [`CargoLockResolver::new`].
#[cfg(any(test, feature = "test-support"))]
pub mod inject {
    use std::sync::Arc;

    use super::*;

    pub fn bazel_module_lock(runner: Arc<dyn boss_command_runner::CommandRunner>) -> BazelModuleLockResolver {
        BazelModuleLockResolver::with_runner(runner)
    }

    pub fn cargo_lock(runner: Arc<dyn boss_command_runner::CommandRunner>) -> CargoLockResolver {
        CargoLockResolver::with_runner(runner)
    }

    pub fn generated_lock(runner: Arc<dyn boss_command_runner::CommandRunner>) -> GeneratedLockResolver {
        GeneratedLockResolver::with_runner(runner)
    }
}

/// Coarse classification of a conflicted file's resolution strategy, kept
/// for telemetry attribution (`conflict_resolutions.conflict_class`,
/// wired up by a later task).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictClass {
    CargoLock,
    GeneratedLock,
    BazelModuleLock,
    /// Both sides inserted whole items or imports at the same spot and
    /// the built-in [`KeepBothUnionResolver`] kept both.
    KeepBothUnion,
    /// Resolved by a user-configured declarative rule — a
    /// [`RecipeResolver`] or a [`KeepBothRuleResolver`] — rather than a
    /// compiled-in resolver. Coarse on purpose; [`ResolvedFile::summary`]
    /// carries the specific rule name.
    Recipe,
}

impl ConflictClass {
    pub fn as_str(&self) -> &'static str {
        match self {
            ConflictClass::GeneratedLock => "generated_lock",
            ConflictClass::CargoLock => "cargo_lock",
            ConflictClass::BazelModuleLock => "bazel_module_lock",
            ConflictClass::KeepBothUnion => "keep_both_union",
            ConflictClass::Recipe => "recipe",
        }
    }
}

/// One formulaic-conflict resolution strategy, dispatched by
/// [`DeterministicResolver::applies_to`] against a [`ConflictedFile`].
///
/// `applies_to` should be a cheap, side-effect-free predicate over the
/// file's path/shape; `resolve` may shell out (e.g. to regenerate a
/// lockfile) and is the only method allowed to touch the workspace.
#[async_trait]
pub trait DeterministicResolver: Send + Sync {
    /// Class used for telemetry attribution.
    fn class(&self) -> ConflictClass;

    /// Whether this resolver knows how to handle `file`. The registry
    /// tries resolvers in registration order and dispatches to the first
    /// match.
    fn applies_to(&self, file: &ConflictedFile) -> bool;

    /// Attempt the resolution. `workspace_path` is the root of the leased
    /// workspace; `file.path` is relative to it.
    async fn resolve(&self, workspace_path: &Path, file: &ConflictedFile) -> ResolveOutcome;
}

/// Outcome of a single resolver's attempt at a single file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolveOutcome {
    /// The file is resolved; its content on disk represents both sides'
    /// changes.
    Resolved { summary: String },
    /// This resolver could not handle this instance — a clean "not for
    /// me" (a precondition wasn't met: the sibling manifest is missing,
    /// the content isn't the shape this resolver knows, etc.). The caller
    /// must climb to the next rung rather than treat this as a partial
    /// success — see [`RegistryResolution`].
    Declined { reason: String },
    /// This resolver matched the file and *attempted* resolution, but the
    /// attempt failed operationally: its regeneration command could not
    /// spawn or exited non-zero. This is distinct from [`Self::Declined`]
    /// precisely so a caller can tell "this file has no resolver / isn't
    /// a formulaic conflict" apart from "the resolver's environment is
    /// broken" (e.g. a missing toolchain or a gitignored build artifact
    /// absent in a cold workspace) — the latter is actionable: fix the
    /// environment, not the ladder. Like a decline it does not resolve
    /// the file, so the caller still climbs to the next rung; only the
    /// verdict/telemetry differs.
    Failed { reason: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conflict_class_as_str_maps_each_variant_to_its_telemetry_label() {
        // These strings are persisted as telemetry
        // (`conflict_resolutions.conflict_class`); pin the exact wire
        // values so a rename can't silently change the recorded label.
        assert_eq!(ConflictClass::CargoLock.as_str(), "cargo_lock");
        assert_eq!(ConflictClass::BazelModuleLock.as_str(), "bazel_module_lock");
        assert_eq!(ConflictClass::GeneratedLock.as_str(), "generated_lock");
        assert_eq!(ConflictClass::KeepBothUnion.as_str(), "keep_both_union");
        assert_eq!(ConflictClass::Recipe.as_str(), "recipe");
    }
}
