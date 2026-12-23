// Feature flag `engine_coordinator_prompt_render`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Key of the engine-side coordinator session-directory renderer flag.
pub const ENGINE_COORDINATOR_PROMPT_RENDER_FLAG: &str = "engine_coordinator_prompt_render";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 477;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: ENGINE_COORDINATOR_PROMPT_RENDER_FLAG,
    description: "Prepare the coordinator session directory (`CLAUDE.md`, `AGENTS.md`, \
         `.claude/settings.local.json`) inside `coordinator_tmux::start_new` from \
         `tools/boss/engine/coordinator-prompt`. DEFAULT ON. Kill switch: set false with \
         `bossctl flags set engine_coordinator_prompt_render false` to restore legacy \
         app-macos directory preparation with no restart.",
    category: "coordinator",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use super::ENGINE_COORDINATOR_PROMPT_RENDER_FLAG;
    use crate::tests::make_store;
    use tempfile::TempDir;

    #[test]
    fn engine_coordinator_prompt_render_defaults_on_and_can_be_disabled() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(
            store.is_enabled(ENGINE_COORDINATOR_PROMPT_RENDER_FLAG),
            "engine_coordinator_prompt_render must default enabled"
        );

        store.set(ENGINE_COORDINATOR_PROMPT_RENDER_FLAG, false).unwrap();
        assert!(!store.is_enabled(ENGINE_COORDINATOR_PROMPT_RENDER_FLAG));

        let reopened = make_store(&tmp);
        reopened.load().unwrap();
        assert!(!reopened.is_enabled(ENGINE_COORDINATOR_PROMPT_RENDER_FLAG));
    }
}
