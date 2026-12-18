//! One generation's Codex policy, shared by config, adapter startup and ACP setup.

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
            Self::ReadOnly => "read-only",
            Self::RoutineAccess => "permission-profile:boss-coordinator",
        }
    }

    pub fn config(self) -> &'static str {
        match self {
            Self::ReadOnly => "sandbox_mode = \"read-only\"\n",
            Self::RoutineAccess => "default_permissions = \"boss-coordinator\"\n",
        }
    }

    pub fn tables(self) -> &'static str {
        match self {
            Self::ReadOnly => "",
            Self::RoutineAccess => {
                "[permissions.boss-coordinator]\n\
                 description = \"Coordinator workspace, temporary files and network access\"\n\
                 extends = \":workspace\"\n\
                 [permissions.boss-coordinator.network]\n\
                 enabled = true\n"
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
            let body = super::super::render_coordinator_codex_config(
                workspace,
                guard,
                CodexLaunchPolicy::from_enabled(enabled),
            );
            toml::from_str::<toml::Value>(&body).unwrap()
        };
        let routine = render(true);
        let legacy = render(false);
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
