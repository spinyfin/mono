use std::path::Path;

use crate::recipe_config::ConflictRules;
use crate::resolvers::{
    BazelModuleLockResolver, CargoLockResolver, InvalidRecipe, KeepBothRuleResolver, KeepBothUnionResolver,
    RecipeResolver,
};
use crate::{ConflictClass, ConflictedFile, DeterministicResolver, ResolveOutcome};

/// A file some resolver successfully resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedFile {
    pub path: String,
    pub class: ConflictClass,
    pub summary: String,
}

/// A file no resolver could handle — either no resolver matched it, or a
/// resolver matched but cleanly declined (a precondition wasn't met). A
/// clean "not for rung 0", distinct from [`FailedFile`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclinedFile {
    pub path: String,
    pub reason: String,
    /// `true` when a registered resolver matched this file and ran, then
    /// itself declined (`reason` is that resolver's own message); `false`
    /// when no registered resolver claimed the file at all (`applies_to`
    /// returned false for every resolver). Callers use this to distinguish
    /// "no resolver applies" from "a resolver ran and declined" — collapsing
    /// the two into one generic message previously sent conflict-ladder
    /// diagnosis down the wrong path (spinyfin/mono#2067 reconciliation).
    pub matched_resolver: bool,
}

/// A file whose matching resolver *attempted* resolution but failed
/// operationally — its regeneration command could not spawn or exited
/// non-zero. Distinct from [`DeclinedFile`] so callers can tell "no
/// resolver / not a formulaic conflict" apart from "a resolver's
/// environment is broken" (e.g. a missing toolchain or a gitignored build
/// artifact absent in a cold workspace), which is actionable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedFile {
    pub path: String,
    pub reason: String,
}

/// Outcome of running a whole conflicted-file set through the registry.
///
/// Per the rung-0 design: rung 0 only auto-retires when *every* file
/// resolves. A single decline or failure means the caller must discard any
/// partial resolution and climb to the next rung — `resolved` on the
/// `Declined` variant is informational (useful for telemetry on how close
/// rung 0 got), not a partial success to apply. `declined` and `failed`
/// are kept apart so the caller's verdict can distinguish "not every file
/// has a resolver" (climb, nothing wrong) from "a resolver matched but its
/// command failed operationally" (climb, but the environment is broken and
/// worth surfacing).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegistryResolution {
    AllResolved(Vec<ResolvedFile>),
    Declined {
        resolved: Vec<ResolvedFile>,
        declined: Vec<DeclinedFile>,
        failed: Vec<FailedFile>,
    },
}

/// Registry of [`DeterministicResolver`]s, dispatched by
/// [`DeterministicResolver::applies_to`]. This is the extension seam: use
/// [`ResolverRegistry::with_builtins`] for the shipped resolvers,
/// [`ResolverRegistry::with_rules_from_base`] to add the per-path rules
/// from `conflict-recipes.toml`, or [`ResolverRegistry::empty`] plus
/// [`ResolverRegistry::register`] to build a custom set.
pub struct ResolverRegistry {
    resolvers: Vec<Box<dyn DeterministicResolver>>,
}

impl ResolverRegistry {
    pub fn empty() -> Self {
        Self { resolvers: Vec::new() }
    }

    pub fn with_builtins() -> Self {
        Self::assemble(None, Vec::new())
    }

    /// Built-ins for a rebased PR: regenerate lockfiles from its base version.
    pub fn with_builtins_from_base(revision: &str) -> Self {
        Self::assemble(Some(revision), Vec::new())
    }

    /// Built-in generated-lockfile resolvers only (excluding source-file keep-both).
    pub fn with_lockfile_builtins() -> Self {
        Self::assemble_lockfiles(None)
    }

    /// Built-in generated-lockfile resolvers seeded from `revision`.
    pub fn with_lockfile_builtins_from_base(revision: &str) -> Self {
        Self::assemble_lockfiles(Some(revision))
    }

    /// Built-ins for a rebased PR plus the per-path `rules`.
    ///
    /// Fails, registering nothing, when a rule does not compile (an
    /// invalid glob or an empty command): a broken rule file must not be
    /// half-applied.
    pub fn with_rules_from_base(revision: &str, rules: &ConflictRules) -> Result<Self, InvalidRecipe> {
        let mut configured: Vec<Box<dyn DeterministicResolver>> = Vec::new();
        for recipe in &rules.recipes {
            configured.push(Box::new(RecipeResolver::from_recipe(recipe.clone())?));
        }
        for rule in &rules.keep_both {
            configured.push(Box::new(KeepBothRuleResolver::from_rule(rule.clone())?));
        }
        Ok(Self::assemble(Some(revision), configured))
    }

    fn assemble_lockfiles(base_revision: Option<&str>) -> Self {
        let mut registry = Self::empty();
        let mut generated = crate::resolvers::GeneratedLockResolver::new();
        let mut cargo = CargoLockResolver::new();
        let mut bazel = BazelModuleLockResolver::new();
        if let Some(revision) = base_revision {
            generated = generated.with_base_revision(revision.into());
            cargo = cargo.with_base_revision(revision.into());
            bazel = bazel.with_base_revision(revision.into());
        }
        registry.register(Box::new(generated));
        registry.register(Box::new(cargo));
        registry.register(Box::new(bazel));
        registry
    }

    /// The one registration order. Lockfile resolvers come first, so no
    /// configured rule can displace them. With a `base_revision`, each
    /// seeds regeneration from that revision's lockfile. `configured`
    /// rules follow, in the order given. The built-in keep-both resolver
    /// comes last because it claims every Rust file: a rule for a Rust
    /// path has to be asked before it.
    fn assemble(base_revision: Option<&str>, configured: Vec<Box<dyn DeterministicResolver>>) -> Self {
        let mut registry = Self::assemble_lockfiles(base_revision);
        for resolver in configured {
            registry.register(resolver);
        }
        registry.register(Box::new(KeepBothUnionResolver::new()));
        registry
    }

    pub fn register(&mut self, resolver: Box<dyn DeterministicResolver>) {
        self.resolvers.push(resolver);
    }

    /// Attempt every conflicted file against the registry. Returns
    /// `AllResolved` only if every file matched some resolver and that
    /// resolver resolved it; the first matching resolver in registration
    /// order is used per file.
    pub async fn resolve_all(&self, workspace_path: &Path, files: &[ConflictedFile]) -> RegistryResolution {
        let mut resolved = Vec::new();
        let mut declined = Vec::new();
        let mut failed = Vec::new();

        // One INFO trace line per resolver invocation (conflict class,
        // resolver id, outcome) so rung-0 activity is answerable from the
        // engine trace — the "runs silently" logging gap this crate had
        // before (mono#1398/#1764 diagnosis).
        for file in files {
            match self.resolvers.iter().find(|resolver| resolver.applies_to(file)) {
                Some(resolver) => {
                    let class = resolver.class();
                    match resolver.resolve(workspace_path, file).await {
                        ResolveOutcome::Resolved { summary } => {
                            tracing::info!(
                                path = %file.path,
                                conflict_class = class.as_str(),
                                outcome = "resolved",
                                summary = %summary,
                                "deterministic_resolvers: resolver resolved conflicted file",
                            );
                            resolved.push(ResolvedFile {
                                path: file.path.clone(),
                                class,
                                summary,
                            });
                        }
                        ResolveOutcome::Declined { reason } => {
                            tracing::info!(
                                path = %file.path,
                                conflict_class = class.as_str(),
                                outcome = "declined",
                                reason = %reason,
                                "deterministic_resolvers: resolver declined conflicted file",
                            );
                            declined.push(DeclinedFile {
                                path: file.path.clone(),
                                reason,
                                matched_resolver: true,
                            });
                        }
                        ResolveOutcome::Failed { reason } => {
                            // The resolver matched and ran but its command
                            // failed operationally (spawn error / non-zero
                            // exit) — an environment/tooling problem, not a
                            // "this file has no resolver" decline. Logged at
                            // WARN and tracked separately so the ladder
                            // verdict can tell the two apart.
                            tracing::warn!(
                                path = %file.path,
                                conflict_class = class.as_str(),
                                outcome = "failed",
                                reason = %reason,
                                "deterministic_resolvers: resolver failed on conflicted file (operational/environment failure, not a decline)",
                            );
                            failed.push(FailedFile {
                                path: file.path.clone(),
                                reason,
                            });
                        }
                    }
                }
                None => {
                    let reason = "no registered resolver applies to this file".to_owned();
                    tracing::info!(
                        path = %file.path,
                        outcome = "declined",
                        reason = %reason,
                        "deterministic_resolvers: no resolver applies to conflicted file",
                    );
                    declined.push(DeclinedFile {
                        path: file.path.clone(),
                        reason,
                        matched_resolver: false,
                    });
                }
            }
        }

        if declined.is_empty() && failed.is_empty() {
            RegistryResolution::AllResolved(resolved)
        } else {
            RegistryResolution::Declined {
                resolved,
                declined,
                failed,
            }
        }
    }
}

impl Default for ResolverRegistry {
    fn default() -> Self {
        Self::with_builtins()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::command::FakeCommandRunner;
    use async_trait::async_trait;

    struct AlwaysResolves {
        class: ConflictClass,
    }

    #[async_trait]
    impl DeterministicResolver for AlwaysResolves {
        fn class(&self) -> ConflictClass {
            self.class
        }
        fn applies_to(&self, _file: &ConflictedFile) -> bool {
            true
        }
        async fn resolve(&self, _workspace_path: &Path, _file: &ConflictedFile) -> ResolveOutcome {
            ResolveOutcome::Resolved {
                summary: "ok".to_owned(),
            }
        }
    }

    struct AlwaysDeclines;

    #[async_trait]
    impl DeterministicResolver for AlwaysDeclines {
        fn class(&self) -> ConflictClass {
            ConflictClass::CargoLock
        }
        fn applies_to(&self, _file: &ConflictedFile) -> bool {
            true
        }
        async fn resolve(&self, _workspace_path: &Path, _file: &ConflictedFile) -> ResolveOutcome {
            ResolveOutcome::Declined {
                reason: "nope".to_owned(),
            }
        }
    }

    /// Matches every file but reports an operational failure — stands in
    /// for the cold-workspace bazel env failure (`bazel mod deps` exiting
    /// non-zero because a gitignored artifact is absent).
    struct AlwaysFails;

    #[async_trait]
    impl DeterministicResolver for AlwaysFails {
        fn class(&self) -> ConflictClass {
            ConflictClass::BazelModuleLock
        }
        fn applies_to(&self, _file: &ConflictedFile) -> bool {
            true
        }
        async fn resolve(&self, _workspace_path: &Path, _file: &ConflictedFile) -> ResolveOutcome {
            ResolveOutcome::Failed {
                reason: "bazel blew up".to_owned(),
            }
        }
    }

    /// Only claims one specific path, so a test can mix it with another
    /// resolver to produce a batch where some files resolve and one
    /// doesn't.
    struct ResolvesOnly {
        path: &'static str,
        class: ConflictClass,
    }

    #[async_trait]
    impl DeterministicResolver for ResolvesOnly {
        fn class(&self) -> ConflictClass {
            self.class
        }
        fn applies_to(&self, file: &ConflictedFile) -> bool {
            file.path == self.path
        }
        async fn resolve(&self, _workspace_path: &Path, _file: &ConflictedFile) -> ResolveOutcome {
            ResolveOutcome::Resolved {
                summary: "ok".to_owned(),
            }
        }
    }

    struct DeclinesOnly {
        path: &'static str,
    }

    #[async_trait]
    impl DeterministicResolver for DeclinesOnly {
        fn class(&self) -> ConflictClass {
            ConflictClass::CargoLock
        }
        fn applies_to(&self, file: &ConflictedFile) -> bool {
            file.path == self.path
        }
        async fn resolve(&self, _workspace_path: &Path, _file: &ConflictedFile) -> ResolveOutcome {
            ResolveOutcome::Declined {
                reason: "nope".to_owned(),
            }
        }
    }

    fn file(path: &str) -> ConflictedFile {
        ConflictedFile {
            path: path.to_owned(),
            marker_count: None,
            shape: "content".to_owned(),
        }
    }

    #[tokio::test]
    async fn all_resolved_when_every_file_matches() {
        let mut registry = ResolverRegistry::empty();
        registry.register(Box::new(AlwaysResolves {
            class: ConflictClass::CargoLock,
        }));
        let result = registry.resolve_all(Path::new("/tmp"), &[file("Cargo.lock")]).await;
        match result {
            RegistryResolution::AllResolved(files) => assert_eq!(files.len(), 1),
            other => panic!("expected AllResolved, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn declined_when_no_resolver_applies() {
        let registry = ResolverRegistry::empty();
        let result = registry.resolve_all(Path::new("/tmp"), &[file("weird.bin")]).await;
        match result {
            RegistryResolution::Declined {
                declined,
                resolved,
                failed,
            } => {
                assert_eq!(declined.len(), 1);
                assert!(resolved.is_empty());
                // No resolver ever ran for this file — callers (e.g. the
                // conflict ladder's decline log) must be able to tell this
                // apart from a resolver that matched and then declined.
                assert!(
                    !declined[0].matched_resolver,
                    "no resolver applied; matched_resolver must be false"
                );
                // A missing resolver is a decline, not an operational failure.
                assert!(failed.is_empty());
            }
            other => panic!("expected Declined, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn one_declined_file_declines_the_whole_batch_even_with_partial_success() {
        let mut registry = ResolverRegistry::empty();
        registry.register(Box::new(ResolvesOnly {
            path: "Cargo.lock",
            class: ConflictClass::CargoLock,
        }));
        registry.register(Box::new(DeclinesOnly {
            path: "MODULE.bazel.lock",
        }));

        let result = registry
            .resolve_all(Path::new("/tmp"), &[file("Cargo.lock"), file("MODULE.bazel.lock")])
            .await;

        match result {
            RegistryResolution::Declined {
                resolved,
                declined,
                failed,
            } => {
                assert_eq!(resolved.len(), 1);
                assert_eq!(resolved[0].path, "Cargo.lock");
                assert_eq!(declined.len(), 1);
                assert_eq!(declined[0].path, "MODULE.bazel.lock");
                assert!(failed.is_empty());
            }
            other => panic!("expected Declined even though one file resolved, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn declined_batch_reports_resolver_reason() {
        let mut registry = ResolverRegistry::empty();
        registry.register(Box::new(AlwaysDeclines));

        let result = registry.resolve_all(Path::new("/tmp"), &[file("Cargo.lock")]).await;

        match result {
            RegistryResolution::Declined {
                resolved,
                declined,
                failed,
            } => {
                assert!(resolved.is_empty());
                assert_eq!(declined.len(), 1);
                assert_eq!(declined[0].reason, "nope");
                // A resolver matched and ran, then declined — distinct from
                // the no-resolver-applies case above.
                assert!(
                    declined[0].matched_resolver,
                    "a resolver matched and declined; matched_resolver must be true"
                );
                assert!(failed.is_empty());
            }
            other => panic!("expected Declined, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn failed_resolver_lands_in_failed_not_declined() {
        // A resolver that matches but whose command fails operationally
        // (spawn error / non-zero exit) must surface as `failed`, kept
        // apart from clean declines so the caller can tell an environment
        // failure from "no resolver applies".
        let mut registry = ResolverRegistry::empty();
        registry.register(Box::new(AlwaysFails));

        let result = registry
            .resolve_all(Path::new("/tmp"), &[file("MODULE.bazel.lock")])
            .await;

        match result {
            RegistryResolution::Declined {
                resolved,
                declined,
                failed,
            } => {
                assert!(resolved.is_empty());
                assert!(
                    declined.is_empty(),
                    "an operational failure must not be recorded as a decline"
                );
                assert_eq!(failed.len(), 1);
                assert_eq!(failed[0].path, "MODULE.bazel.lock");
                assert_eq!(failed[0].reason, "bazel blew up");
            }
            other => panic!("expected Declined carrying a failed file, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn recipe_resolver_drops_into_the_registry_alongside_builtins() {
        // Proves the design's "drop in without rework" claim: a
        // declarative recipe registers through the same `register`
        // method as any compiled-in resolver — no registry API change
        // was needed to support recipes.
        let recipe = crate::ConflictRecipe {
            name: "generated_schema".to_owned(),
            glob: "**/schema.generated.json".to_owned(),
            resolve_command: vec!["make".to_owned(), "regen-schema".to_owned()],
            verify_command: None,
            workdir: None,
        };
        let runner = Arc::new(FakeCommandRunner::success_writing_file("schema.generated.json", "{}\n"));
        let recipe_resolver = RecipeResolver::with_runner(recipe, runner);

        let mut registry = ResolverRegistry::with_builtins();
        registry.register(Box::new(recipe_resolver));

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("schema.generated.json"), "<<<<<<< ours\n").unwrap();

        let result = registry.resolve_all(dir.path(), &[file("schema.generated.json")]).await;

        match result {
            RegistryResolution::AllResolved(resolved) => {
                assert_eq!(resolved.len(), 1);
                assert_eq!(resolved[0].class, ConflictClass::Recipe);
            }
            other => panic!("expected AllResolved, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn first_registered_matching_resolver_wins_tie_break() {
        // Both resolvers apply to every file; registration order must
        // decide which one resolves it. First registered → CargoLock.
        let mut registry = ResolverRegistry::empty();
        registry.register(Box::new(AlwaysResolves {
            class: ConflictClass::CargoLock,
        }));
        registry.register(Box::new(AlwaysResolves {
            class: ConflictClass::BazelModuleLock,
        }));

        let result = registry.resolve_all(Path::new("/tmp"), &[file("Cargo.lock")]).await;

        match result {
            RegistryResolution::AllResolved(files) => {
                assert_eq!(files.len(), 1);
                assert_eq!(files[0].class, ConflictClass::CargoLock);
            }
            other => panic!("expected AllResolved, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn tie_break_follows_registration_order_not_resolver_identity() {
        // Symmetric to the previous test with the order swapped: the same
        // two resolvers, registered in the opposite order, now yield the
        // other class. This proves registration order — not which resolver
        // instance it is — decides the winner.
        let mut registry = ResolverRegistry::empty();
        registry.register(Box::new(AlwaysResolves {
            class: ConflictClass::BazelModuleLock,
        }));
        registry.register(Box::new(AlwaysResolves {
            class: ConflictClass::CargoLock,
        }));

        let result = registry.resolve_all(Path::new("/tmp"), &[file("Cargo.lock")]).await;

        match result {
            RegistryResolution::AllResolved(files) => {
                assert_eq!(files.len(), 1);
                assert_eq!(files[0].class, ConflictClass::BazelModuleLock);
            }
            other => panic!("expected AllResolved, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn first_match_wins_even_when_it_declines() {
        // The first matching resolver declines; a later resolver would
        // have resolved the same file. Per the `.find()` semantics the
        // registry does NOT fall through — it records the first resolver's
        // decline rather than the second resolver's success.
        let mut registry = ResolverRegistry::empty();
        registry.register(Box::new(AlwaysDeclines));
        registry.register(Box::new(AlwaysResolves {
            class: ConflictClass::CargoLock,
        }));

        let result = registry.resolve_all(Path::new("/tmp"), &[file("Cargo.lock")]).await;

        match result {
            RegistryResolution::Declined {
                resolved,
                declined,
                failed,
            } => {
                assert!(resolved.is_empty(), "later resolver must not resolve the file");
                assert_eq!(declined.len(), 1);
                assert_eq!(declined[0].reason, "nope");
                assert!(failed.is_empty());
            }
            other => panic!("expected Declined from the first matching resolver, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn with_builtins_registers_cargo_and_bazel_lock_resolvers() {
        let registry = ResolverRegistry::with_builtins();
        assert!(registry.resolvers.iter().any(|r| r.applies_to(&file("Cargo.lock"))));
        assert!(
            registry
                .resolvers
                .iter()
                .any(|r| r.applies_to(&file("MODULE.bazel.lock")))
        );
        assert!(registry.resolvers.iter().any(|r| r.applies_to(&file("mod.rs"))));
        assert!(
            registry
                .resolvers
                .iter()
                .any(|r| r.applies_to(&file("src/work/schema_init.rs")))
        );
        assert!(!registry.resolvers.iter().any(|r| r.applies_to(&file("random.txt"))));
    }

    fn first_match(registry: &ResolverRegistry, path: &str) -> Option<ConflictClass> {
        registry
            .resolvers
            .iter()
            .find(|resolver| resolver.applies_to(&file(path)))
            .map(|resolver| resolver.class())
    }

    #[test]
    fn configured_rules_sit_between_the_lockfile_resolvers_and_the_keep_both_builtin() {
        let rules = ConflictRules {
            recipes: vec![crate::ConflictRecipe {
                name: "everything_locked".to_owned(),
                glob: "**/*.lock".to_owned(),
                resolve_command: vec!["true".to_owned()],
                verify_command: None,
                workdir: None,
            }],
            keep_both: vec![crate::KeepBothRule {
                name: "migration_registry".to_owned(),
                glob: "**/schema_migration_registry.rs".to_owned(),
                format_command: None,
            }],
        };
        let registry = ResolverRegistry::with_rules_from_base("main@origin", &rules).unwrap();

        // A rule cannot displace a built-in lockfile resolver…
        assert_eq!(first_match(&registry, "Cargo.lock"), Some(ConflictClass::CargoLock));
        assert_eq!(
            first_match(&registry, "MODULE.bazel.lock"),
            Some(ConflictClass::BazelModuleLock)
        );
        // …but handles what no built-in claims…
        assert_eq!(first_match(&registry, "vendor/other.lock"), Some(ConflictClass::Recipe));
        // …and is asked before the keep-both built-in for a Rust path it names.
        assert_eq!(
            first_match(&registry, "db/src/schema_migration_registry.rs"),
            Some(ConflictClass::Recipe)
        );
        assert_eq!(
            first_match(&registry, "db/src/schema_init.rs"),
            Some(ConflictClass::KeepBothUnion)
        );
        assert_eq!(first_match(&registry, "notes.txt"), None);
    }

    #[test]
    fn a_rule_that_does_not_compile_registers_nothing() {
        let rules = ConflictRules {
            recipes: Vec::new(),
            keep_both: vec![crate::KeepBothRule {
                name: "broken".to_owned(),
                glob: "[".to_owned(),
                format_command: None,
            }],
        };
        let err = ResolverRegistry::with_rules_from_base("main@origin", &rules)
            .err()
            .expect("an invalid glob must fail the whole registry");
        assert!(err.to_string().contains("broken"), "{err}");
    }

    #[test]
    fn empty_rules_give_the_same_resolvers_as_the_builtins() {
        let with_rules = ResolverRegistry::with_rules_from_base("main@origin", &ConflictRules::default()).unwrap();
        let builtins = ResolverRegistry::with_builtins_from_base("main@origin");
        let classes = |registry: &ResolverRegistry| -> Vec<&'static str> {
            registry.resolvers.iter().map(|r| r.class().as_str()).collect()
        };
        assert_eq!(classes(&with_rules), classes(&builtins));
        assert_eq!(
            classes(&builtins),
            ["generated_lock", "cargo_lock", "bazel_module_lock", "keep_both_union"]
        );
    }

    #[tokio::test]
    async fn cargo_lock_and_bazel_module_lock_both_resolve_deterministically_together() {
        // Regression coverage for spinyfin/mono#2032 : a
        // conflicted-file set that is exactly {Cargo.lock, MODULE.bazel.lock}
        // must resolve as a single AllResolved batch — proving the two
        // built-in resolvers dispatch independently and don't interfere
        // with each other when both fire in the same evaluation. Uses fake
        // command runners (real `bazel mod deps --lockfile_mode=update`
        // needs a full bazel workspace with registries/toolchains — not
        // hermetic in a bare temp dir, per `BazelModuleLockResolver`'s own
        // doc comment) rather than `ResolverRegistry::with_builtins()`,
        // which always shells out to the real tools.
        //
        // Runs the same batch twice, with fresh runners and a fresh
        // workspace each round, to prove a SECOND, independent conflict —
        // `main` churning again after a prior resolution already landed,
        // exactly the incident's "re-conflict" shape — resolves exactly as
        // deterministically as the first, i.e. nothing about the registry's
        // dispatch is first-time-only.
        for round in 0..2 {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
            std::fs::write(dir.path().join("MODULE.bazel"), "module(name = \"x\")\n").unwrap();

            let cargo_runner = Arc::new(FakeCommandRunner::success_writing_file("Cargo.lock", "[[package]]\n"));
            let bazel_runner = Arc::new(FakeCommandRunner::success_writing_file("MODULE.bazel.lock", "{}\n"));

            let mut registry = ResolverRegistry::empty();
            registry.register(Box::new(CargoLockResolver::with_runner(cargo_runner)));
            registry.register(Box::new(BazelModuleLockResolver::with_runner(bazel_runner)));

            let result = registry
                .resolve_all(dir.path(), &[file("Cargo.lock"), file("MODULE.bazel.lock")])
                .await;

            match result {
                RegistryResolution::AllResolved(resolved) => {
                    assert_eq!(resolved.len(), 2, "round {round}: both lockfiles must resolve");
                    assert!(
                        resolved
                            .iter()
                            .any(|r| r.path == "Cargo.lock" && r.class == ConflictClass::CargoLock),
                        "round {round}: Cargo.lock must resolve via CargoLockResolver"
                    );
                    assert!(
                        resolved
                            .iter()
                            .any(|r| r.path == "MODULE.bazel.lock" && r.class == ConflictClass::BazelModuleLock),
                        "round {round}: MODULE.bazel.lock must resolve via BazelModuleLockResolver"
                    );
                }
                other => panic!("round {round}: expected AllResolved, got {other:?}"),
            }
        }
    }
}
