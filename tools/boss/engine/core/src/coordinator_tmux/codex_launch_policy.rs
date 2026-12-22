//! One generation's Codex policy, shared by config, adapter startup and ACP setup.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use boss_engine_driver::codex::toml_basic_string;
use boss_engine_driver::scoped_home::trust_path_variants;

/// Flag-off fallback for newly provisioned coordinator generations.
pub const SANDBOX_MODE: &str = "read-only";

/// Automatic approval reviewer configured alongside `approval_policy = "on-request"`
/// when both routine access and `coordinator_codex_auto_review` are enabled.
pub const APPROVALS_REVIEWER_AUTO_REVIEW: &str = "auto_review";

/// Well-known local credential files/directories under the user's HOME that
/// sandboxed coordinator tools should not read once outbound network is enabled.
/// Tooling config required for routine coordinator reads (such as `~/.config/gh`
/// for `gh pr view`) is intentionally not listed here; see
/// `tools/boss/docs/coordinator-codex-launch-policy.md`.
pub const DENIED_USER_CREDENTIAL_PATHS: &[&str] = &[
    ".ssh",
    ".aws",
    ".gnupg",
    ".kube",
    ".netrc",
    ".npmrc",
    ".pypirc",
    ".docker/config.json",
    ".cargo/credentials",
    ".cargo/credentials.toml",
    ".codex/auth.json",
    ".claude/.credentials.json",
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CodexLaunchPolicy {
    #[default]
    ReadOnly,
    RoutineAccess,
    RoutineAutoReview,
}

impl CodexLaunchPolicy {
    pub fn from_enabled(enabled: bool) -> Self {
        Self::from_flags(enabled, true)
    }

    pub fn from_flags(routine_access: bool, auto_review: bool) -> Self {
        if !routine_access {
            Self::ReadOnly
        } else if auto_review {
            Self::RoutineAutoReview
        } else {
            Self::RoutineAccess
        }
    }

    pub fn uses_routine_access(self) -> bool {
        matches!(self, Self::RoutineAccess | Self::RoutineAutoReview)
    }

    pub fn uses_auto_review(self) -> bool {
        matches!(self, Self::RoutineAutoReview)
    }

    pub fn mode(self) -> &'static str {
        match self {
            Self::ReadOnly => SANDBOX_MODE,
            Self::RoutineAccess | Self::RoutineAutoReview => "permission-profile:boss-coordinator",
        }
    }

    pub fn config(self) -> String {
        match self {
            Self::ReadOnly => format!("sandbox_mode = \"{SANDBOX_MODE}\"\n"),
            Self::RoutineAccess => "default_permissions = \"boss-coordinator\"\n".to_owned(),
            Self::RoutineAutoReview => format!(
                "approvals_reviewer = \"{APPROVALS_REVIEWER_AUTO_REVIEW}\"\n\
                 default_permissions = \"boss-coordinator\"\n"
            ),
        }
    }

    pub fn tables(self, codex_home: &Path) -> String {
        let user_home = std::env::var_os("HOME").map(PathBuf::from);
        self.tables_with_user_home(codex_home, user_home.as_deref())
    }

    pub fn tables_with_user_home(self, codex_home: &Path, user_home: Option<&Path>) -> String {
        match self {
            Self::ReadOnly => String::new(),
            Self::RoutineAccess | Self::RoutineAutoReview => {
                let mut tables = String::from(
                    "[permissions.boss-coordinator]\n\
                 description = \"Coordinator workspace, temporary files and network access\"\n\
                 extends = \":workspace\"\n\
                 [permissions.boss-coordinator.network]\n\
                 enabled = true\n",
                );
                // The CLI reads its credentials before launching sandboxed tools.
                // Deny both logical and physical spellings of isolated auth.json
                // and well-known user credential paths to those tools and children.
                tables.push_str("[permissions.boss-coordinator.filesystem]\n");
                let mut denied = BTreeSet::new();
                for home in trust_path_variants(codex_home) {
                    let auth = Path::new(&home).join("auth.json");
                    denied.insert(auth.display().to_string());
                }
                if let Some(user_home) = user_home.filter(|path| path.is_absolute()) {
                    for home in trust_path_variants(user_home) {
                        for rel in DENIED_USER_CREDENTIAL_PATHS {
                            denied.insert(Path::new(&home).join(rel).display().to_string());
                        }
                    }
                }
                for path in denied {
                    tables.push_str(&format!("{} = \"deny\"\n", toml_basic_string(&path)));
                }
                tables
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn routine_access_retains_consent_and_guard_configuration() {
        let workspace = Path::new("/tmp/coordinator-session");
        let guard = Path::new("/tmp/coordinator-home/guard.sh");
        let render = |policy| {
            let body = super::super::codex_policy::render_coordinator_codex_config(
                workspace,
                Path::new("/tmp/coordinator-home"),
                guard,
                policy,
            );
            toml::from_str::<toml::Value>(&body).unwrap()
        };
        let routine = render(CodexLaunchPolicy::from_flags(true, true));
        let manual_routine = render(CodexLaunchPolicy::from_flags(true, false));
        let legacy = render(CodexLaunchPolicy::from_flags(false, true));
        assert_eq!(
            routine["permissions"]["boss-coordinator"]["filesystem"]["/tmp/coordinator-home/auth.json"].as_str(),
            Some("deny")
        );
        // Never combine legacy sandbox settings with a named profile: Codex
        // would silently select the legacy settings instead.
        assert!(routine.get("sandbox_mode").is_none());
        assert_eq!(routine["default_permissions"].as_str(), Some("boss-coordinator"));
        assert_eq!(routine["approval_policy"].as_str(), Some("on-request"));
        assert_eq!(
            routine["approvals_reviewer"].as_str(),
            Some(APPROVALS_REVIEWER_AUTO_REVIEW)
        );
        assert_eq!(
            routine["permissions"]["boss-coordinator"]["extends"].as_str(),
            Some(":workspace")
        );
        assert_eq!(
            routine["permissions"]["boss-coordinator"]["network"]["enabled"].as_bool(),
            Some(true)
        );
        assert!(manual_routine.get("sandbox_mode").is_none());
        assert!(manual_routine.get("approvals_reviewer").is_none());
        assert_eq!(manual_routine["default_permissions"].as_str(), Some("boss-coordinator"));
        assert_eq!(manual_routine["approval_policy"].as_str(), Some("on-request"));
        assert_eq!(manual_routine["permissions"], routine["permissions"]);
        assert_eq!(legacy["sandbox_mode"].as_str(), Some("read-only"));
        assert!(legacy.get("approvals_reviewer").is_none());
        assert!(legacy.get("default_permissions").is_none());
        assert!(legacy.get("permissions").is_none());
        assert_eq!(routine["hooks"], legacy["hooks"]);
        assert_eq!(
            routine["cli_auth_credentials_store"],
            legacy["cli_auth_credentials_store"]
        );
        assert_eq!(routine["shell_environment_policy"], legacy["shell_environment_policy"]);
    }

    #[test]
    fn routine_access_denies_well_known_user_credential_paths() {
        let user_home = Path::new("/tmp/test-user-home");
        let codex_home = Path::new("/tmp/coordinator-home");
        let rendered = CodexLaunchPolicy::RoutineAccess.tables_with_user_home(codex_home, Some(user_home));
        let parsed: toml::Value = toml::from_str(&rendered).unwrap();
        let fs_table = parsed["permissions"]["boss-coordinator"]["filesystem"]
            .as_table()
            .expect("filesystem deny table");
        assert_eq!(
            fs_table
                .get("/tmp/coordinator-home/auth.json")
                .and_then(toml::Value::as_str),
            Some("deny")
        );
        for rel in DENIED_USER_CREDENTIAL_PATHS {
            let expected = user_home.join(rel).display().to_string();
            assert_eq!(
                fs_table.get(&expected).and_then(toml::Value::as_str),
                Some("deny"),
                "expected deny for {expected}"
            );
        }
        assert!(
            CodexLaunchPolicy::ReadOnly
                .tables_with_user_home(codex_home, Some(user_home))
                .is_empty()
        );
    }
}
