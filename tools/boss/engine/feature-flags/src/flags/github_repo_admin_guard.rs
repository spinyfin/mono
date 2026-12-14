// Feature flag `github_repo_admin_guard`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Key of the GitHub repository settings / administration write guard flag.
pub const GITHUB_REPO_ADMIN_GUARD_FLAG: &str = "github_repo_admin_guard";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 235;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: GITHUB_REPO_ADMIN_GUARD_FLAG,
    description: "Refuse shell commands from worker sessions that mutate GitHub repository \
         settings or administration (mutating `gh api` calls against repository settings, branch \
         protection, rulesets, secrets, variables, environments, webhooks, collaborators, deploy \
         keys, pages, topics, security settings, or transfers; equivalent GraphQL mutations; and \
         mutating `gh repo`/`gh ruleset`/`gh secret`/`gh variable` subcommands). Read-only \
         queries and normal PR, issue, check, and release workflows stay allowed. DEFAULT ON. \
         Kill switch: set false with `bossctl flags set github_repo_admin_guard false` to disable \
         the guard at runtime with no code change, DB edit, or worker restart. Local workers read \
         the engine flags file; spoke workers read a replica next to the events socket that the \
         hub updates when this flag changes; SSH remote workers get no replica and keep the guard \
         enabled regardless of this flag.",
    category: "worker-isolation",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use super::GITHUB_REPO_ADMIN_GUARD_FLAG;
    use crate::tests::make_store;
    use tempfile::TempDir;

    #[test]
    fn github_repo_admin_guard_defaults_on_and_can_be_disabled() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(
            store.is_enabled(GITHUB_REPO_ADMIN_GUARD_FLAG),
            "github_repo_admin_guard must default enabled"
        );
        let snap = store.snapshot_all(None);
        let flag = snap
            .iter()
            .find(|s| s.name == GITHUB_REPO_ADMIN_GUARD_FLAG)
            .expect("github_repo_admin_guard must be in registry");
        assert!(flag.default_enabled);
        assert!(flag.enabled);
        assert_eq!(flag.category, "worker-isolation");

        store.set(GITHUB_REPO_ADMIN_GUARD_FLAG, false).unwrap();
        assert!(!store.is_enabled(GITHUB_REPO_ADMIN_GUARD_FLAG));
        let store2 = make_store(&tmp);
        store2.load().unwrap();
        assert!(!store2.is_enabled(GITHUB_REPO_ADMIN_GUARD_FLAG));
    }
}
