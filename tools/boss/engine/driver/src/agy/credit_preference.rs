//! Copy only the owner's explicit AI-credit preference into private settings.
use std::path::Path;

use serde::Deserialize;

pub(super) fn owner_preference() -> Option<bool> {
    let Some(home) = crate::scoped_home::nonempty_env("HOME") else {
        tracing::warn!("agy credit preference unknown: owner home unavailable");
        return None;
    };
    read(&home)
}

pub(super) fn read(home: &Path) -> Option<bool> {
    read_settings(&home.join(".gemini/antigravity-cli/settings.json"))
}

pub(super) fn read_session(control: &Path) -> Option<bool> {
    read_settings(&control.join("session-settings.json"))
}

fn read_settings(path: &Path) -> Option<bool> {
    // Deserialize only this boolean. Ignore all other settings and never log
    // parser errors, file contents, or credential/account fields.
    #[derive(Deserialize)]
    struct Preference {
        #[serde(rename = "useG1Credits", default, deserialize_with = "explicit_boolean")]
        enabled: Option<bool>,
    }
    fn explicit_boolean<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<bool>, D::Error> {
        bool::deserialize(deserializer).map(Some)
    }
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            tracing::debug!("agy credit preference unspecified: settings missing");
            return None;
        }
        Err(_) => {
            tracing::warn!("agy credit preference unknown: settings unavailable");
            return None;
        }
    };
    match serde_json::from_reader::<_, Preference>(file) {
        Ok(Preference { enabled: Some(enabled) }) => Some(enabled),
        Ok(Preference { enabled: None }) => {
            tracing::debug!("agy credit preference unspecified: boolean absent");
            None
        }
        Err(_) => {
            tracing::warn!("agy credit preference unknown: invalid settings or boolean");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_and_probe_settings_keep_a_private_preference_snapshot() {
        use super::super::{home, permissions, test_environment};
        let tmp = tempfile::tempdir().unwrap();
        let host = tmp.path().join("host");
        let _home = crate::test_support::home_override(&host);
        let homes = tmp.path().join("homes");
        let _env = test_environment::env_for_provision_with_home_override(&homes);
        let workspace = tmp.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let path = host.join(".gemini/antigravity-cli/settings.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        for (input, expected) in [
            (r#"{"useG1Credits":true}"#, Some(true)),
            (r#"{"useG1Credits":false}"#, Some(false)),
            ("{}", None),
            (r#"{"useG1Credits":"true"}"#, None),
        ] {
            std::fs::write(&path, input).unwrap();
            let runtime = home::provision_agy_home(&workspace, "unused", "preference-worker").unwrap();
            let private = runtime.process_home.join(".gemini/antigravity-cli/settings.json");
            assert!(!std::fs::symlink_metadata(&private).unwrap().file_type().is_symlink());
            assert_eq!(read(&runtime.process_home), expected);
            // Changing the owner after provisioning must not change this run.
            std::fs::write(&path, "{}").unwrap();
            // CLI startup sparsifies its own mutable file; the pinned session
            // document must keep the original boolean even when false is omitted.
            std::fs::write(&private, "{}").unwrap();
            let settings = permissions::render_settings(
                &permissions::SettingsPlan::builder()
                    .worker_kind(crate::WorkerKind::Standard)
                    .workspace(&workspace)
                    .hooks_dir(&runtime.process_home.join(".gemini/config"))
                    .control_dir(&runtime.control_dir)
                    .rules_root(&homes.join("preference-worker/rules-root"))
                    .build(),
            )
            .unwrap();
            let session: serde_json::Value = serde_json::from_str(&settings.to_json().unwrap()).unwrap();
            assert_eq!(session.get("useG1Credits").and_then(|v| v.as_bool()), expected);
            assert_eq!(read_session(&runtime.control_dir), expected);
            home::restore_private_cli_settings_after_cli_start(&runtime.process_home, &workspace).unwrap();
            assert_eq!(read(&runtime.process_home), expected);
        }
    }

    #[tokio::test]
    async fn disabled_credit_policy_omits_preference_from_worker_and_probe_settings() {
        use super::super::{home, permissions, test_environment};
        let tmp = tempfile::tempdir().unwrap();
        let host = tmp.path().join("host");
        let _home = crate::test_support::home_override(&host);
        let homes = tmp.path().join("homes");
        let _env = test_environment::env_for_provision_with_home_override(&homes);
        let workspace = tmp.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let preference = host.join(".gemini/antigravity-cli/settings.json");
        std::fs::create_dir_all(preference.parent().unwrap()).unwrap();
        std::fs::write(&preference, r#"{"useG1Credits":true}"#).unwrap();
        let flags = boss_feature_flags::FeatureFlagsStore::new(tmp.path().join("flags.toml"));
        flags.set(boss_feature_flags::AGY_CREDIT_AWARE_FLAG, false).unwrap();
        let enabled = super::super::credit_preference_enabled(flags.path());
        let registry = crate::DriverRegistry::default().with_agy_credit_preference(enabled);
        for slug in ["agy", "agy-3p"] {
            let state = registry
                .require(slug)
                .unwrap()
                .provision_workspace(&workspace, "unused", slug)
                .await
                .unwrap()
                .unwrap();
            let runtime = home::AgyRuntimeState::from_driver_runtime_state(&state).unwrap();
            assert_settings_omit_preference(&runtime, &workspace, &homes);
        }
        let runtime = home::provision_quota_home(&workspace, enabled).unwrap();
        assert_settings_omit_preference(&runtime, &workspace, &homes);
        fn assert_settings_omit_preference(runtime: &home::AgyRuntimeState, workspace: &Path, homes: &Path) {
            let private = runtime.process_home.join(".gemini/antigravity-cli/settings.json");
            assert!(!std::fs::read_to_string(&private).unwrap().contains("useG1Credits"));
            let settings = permissions::render_settings(
                &permissions::SettingsPlan::builder()
                    .worker_kind(crate::WorkerKind::Standard)
                    .workspace(workspace)
                    .hooks_dir(&runtime.process_home.join(".gemini/config"))
                    .control_dir(&runtime.control_dir)
                    .rules_root(&homes.join("rules-root"))
                    .build(),
            )
            .unwrap();
            assert!(!settings.to_json().unwrap().contains("useG1Credits"));
            home::restore_private_cli_settings_after_cli_start(&runtime.process_home, workspace).unwrap();
            assert!(!std::fs::read_to_string(private).unwrap().contains("useG1Credits"));
        }
    }

    #[test]
    fn private_settings_copy_only_an_explicit_boolean_without_changing_the_owner() {
        let tmp = tempfile::tempdir().unwrap();
        let _home = crate::test_support::home_override(tmp.path());
        let path = tmp.path().join(".gemini/antigravity-cli/settings.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        assert_eq!(owner_preference(), None);
        for (input, expected) in [
            (r#"{"useG1Credits":true,"secret":"never-copy"}"#, Some(true)),
            (r#"{"useG1Credits":false,"secret":"never-copy"}"#, Some(false)),
            (r#"{"secret":"never-copy"}"#, None),
            (r#"{"useG1Credits":"true"}"#, None),
            (r#"{"useG1Credits":1}"#, None),
            (r#"{"useG1Credits":null}"#, None),
            ("invalid", None),
        ] {
            std::fs::write(&path, input).unwrap();
            assert_eq!(owner_preference(), expected);
            let rendered = super::super::home::render_private_cli_settings_json(tmp.path());
            let settings: serde_json::Value = serde_json::from_str(&rendered).unwrap();
            assert_eq!(settings.get("useG1Credits").and_then(|v| v.as_bool()), expected);
            assert!(!rendered.contains("secret"));
            assert!(!rendered.contains("never-copy"));
            assert_eq!(std::fs::read_to_string(&path).unwrap(), input);
        }
    }
}
