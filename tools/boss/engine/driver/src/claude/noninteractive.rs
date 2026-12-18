//! Unattended Claude launches keep input available for the worker controller.
//!
//! Claude Code 2.1.346 introduced the built-in plan sidebar. It intercepts
//! prompts and watches a plan file without entering plan mode, so removing
//! EnterPlanMode/ExitPlanMode alone does not disable it. Disable the mod itself.
//! See https://code.claude.com/docs/en/permission-modes#plan-in-a-sidebar.

use crate::EnvDirective;

/// Disable built-in content panels without disabling Boss's lifecycle hooks,
/// repository instructions, or the CLI's security mod. Settings supplied with
/// `--settings` override personal/project plugin preferences for this launch.
pub fn apply_settings(value: &mut serde_json::Value) {
    for plugin in [
        "cc-plugin-plan@builtin",
        "cc-plugin-diff@builtin",
        "cc-plugin-easel@builtin",
        "cc-plugin-you-should-know@builtin",
        "cc-plugin-btw@builtin",
    ] {
        value["enabledPlugins"][plugin] = false.into();
    }
    // Also suppress classic approval/question dialogs and MCP elicitation.
    // Calls that need a person are refused, not automatically approved.
    value["permissions"]["denyInsteadOfPrompting"] = true.into();
    for directive in spawn_env() {
        if let EnvDirective::Set(key, val) = directive {
            // Settings env can override the launch shell: pin both surfaces.
            value["env"][key] = val.into();
        }
    }
}

/// Pin the updater off before CLI initialization; Boss owns CLI installation.
pub fn spawn_env() -> Vec<EnvDirective> {
    ["DISABLE_AUTOUPDATER", "CLAUDE_CODE_DISABLE_FEEDBACK_SURVEY"]
        .into_iter()
        .map(|key| EnvDirective::Set(key.to_owned(), "1".to_owned()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AgentDriver, LaunchOptions, SpawnRequest, claude::ClaudeDriver};

    #[test]
    fn settings_disable_panels_and_prompts_without_replacing_hooks_or_permissions() {
        let mut settings = serde_json::json!({
            "hooks": {"Stop": [{"hooks": [{"type": "command", "command": "boss-event"}]}]},
            "permissions": {"allow": ["Bash"], "deny": ["Read(/private/**)"]},
            "enabledPlugins": {"cc-plugin-plan@builtin": true, "other@team": true},
            "env": {"DISABLE_AUTOUPDATER": "0", "UNRELATED": "kept"}
        });
        let original = settings.clone();
        apply_settings(&mut settings);
        assert_eq!(settings["enabledPlugins"]["cc-plugin-plan@builtin"], false);
        assert_eq!(settings["enabledPlugins"]["cc-plugin-easel@builtin"], false);
        assert_eq!(settings["enabledPlugins"]["other@team"], true);
        assert_eq!(settings["permissions"]["denyInsteadOfPrompting"], true);
        assert_eq!(settings["permissions"]["allow"], original["permissions"]["allow"]);
        assert_eq!(settings["permissions"]["deny"], original["permissions"]["deny"]);
        assert_eq!(settings["hooks"], original["hooks"]);
        assert_eq!(settings["env"]["DISABLE_AUTOUPDATER"], "1");
        assert_eq!(settings["env"]["UNRELATED"], "kept");
    }

    #[test]
    fn kill_switch_restores_launch_tools_and_environment_in_each_permission_mode() {
        for mode in [None, Some("auto"), Some("dontAsk")] {
            for lean_environment in [false, true] {
                let request = SpawnRequest {
                    model: "sonnet",
                    effort: None,
                    settings_path: None,
                    non_opus_auto_mode: false,
                    permission_mode_override: mode,
                    run_id: None,
                };
                for disabled in [false, true] {
                    let plan = ClaudeDriver.spawn_invocation_with_options(
                        request,
                        &LaunchOptions {
                            disable_claude_noninteractive: disabled,
                            lean_environment,
                            ..LaunchOptions::default()
                        },
                    );
                    assert_eq!(plan.command.contains("EnterPlanMode,ExitPlanMode"), !disabled);
                    assert!(plan.command.contains("AskUserQuestion"));
                    assert_eq!(
                        plan.env
                            .contains(&EnvDirective::Set("DISABLE_AUTOUPDATER".into(), "1".into())),
                        !disabled
                    );
                    assert_eq!(
                        plan.env.contains(&EnvDirective::Set(
                            "CLAUDE_CODE_DISABLE_FEEDBACK_SURVEY".into(),
                            "1".into()
                        )),
                        !disabled
                    );
                }
            }
        }
    }
}
