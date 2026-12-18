//! One generation's Codex policy, shared by config, adapter startup and ACP setup.

use std::path::Path;

use boss_engine_driver::codex::toml_basic_string;
use boss_engine_driver::scoped_home::trust_path_variants;

/// Flag-off fallback for newly provisioned coordinator generations.
pub const SANDBOX_MODE: &str = "read-only";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CodexLaunchPolicy {
    #[default]
    ReadOnly,
    RoutineAccess,
}

impl CodexLaunchPolicy {
    pub fn from_enabled(enabled: bool) -> Self {
        if enabled { Self::RoutineAccess } else { Self::ReadOnly }
    }

    pub fn mode(self) -> &'static str {
        match self {
            Self::ReadOnly => SANDBOX_MODE,
            Self::RoutineAccess => "permission-profile:boss-coordinator",
        }
    }

    pub fn config(self) -> String {
        match self {
            Self::ReadOnly => format!("sandbox_mode = \"{SANDBOX_MODE}\"\n"),
            Self::RoutineAccess => "default_permissions = \"boss-coordinator\"\n".to_owned(),
        }
    }

    pub fn tables(self, codex_home: &Path) -> String {
        match self {
            Self::ReadOnly => String::new(),
            Self::RoutineAccess => {
                let mut tables = String::from(
                    "[permissions.boss-coordinator]\n\
                 description = \"Coordinator workspace, temporary files and network access\"\n\
                 extends = \":workspace\"\n\
                 [permissions.boss-coordinator.network]\n\
                 enabled = true\n",
                );
                // The CLI reads its credentials before launching sandboxed tools.
                // Deny both logical and physical spellings to those tools and children.
                tables.push_str("[permissions.boss-coordinator.filesystem]\n");
                for home in trust_path_variants(codex_home) {
                    let auth = Path::new(&home).join("auth.json");
                    tables.push_str(&format!(
                        "{} = \"deny\"\n",
                        toml_basic_string(&auth.display().to_string())
                    ));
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
        let render = |enabled| {
            let body = super::super::codex_policy::render_coordinator_codex_config(
                workspace,
                Path::new("/tmp/coordinator-home"),
                guard,
                CodexLaunchPolicy::from_enabled(enabled),
            );
            toml::from_str::<toml::Value>(&body).unwrap()
        };
        let routine = render(true);
        let legacy = render(false);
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
            routine["permissions"]["boss-coordinator"]["extends"].as_str(),
            Some(":workspace")
        );
        assert_eq!(
            routine["permissions"]["boss-coordinator"]["network"]["enabled"].as_bool(),
            Some(true)
        );
        assert_eq!(legacy["sandbox_mode"].as_str(), Some("read-only"));
        assert!(legacy.get("default_permissions").is_none());
        assert!(legacy.get("permissions").is_none());
        assert_eq!(routine["hooks"], legacy["hooks"]);
        assert_eq!(
            routine["cli_auth_credentials_store"],
            legacy["cli_auth_credentials_store"]
        );
        assert_eq!(routine["shell_environment_policy"], legacy["shell_environment_policy"]);
    }
}
