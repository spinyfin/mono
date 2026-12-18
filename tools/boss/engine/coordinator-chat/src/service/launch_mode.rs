//! A reversible presentation gate; journals and reducer snapshots retain native facts.
use std::{fmt, sync::Arc};

use boss_protocol::{CoordinatorChatAgentLaunchMode, CoordinatorChatItem, CoordinatorChatItemKind};

/// Consulted for each fetch and push, including recovered generations.
#[derive(Clone)]
pub struct CodexLaunchModeGate(Arc<dyn Fn() -> bool + Send + Sync>);

impl CodexLaunchModeGate {
    pub fn new(enabled: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self(Arc::new(enabled))
    }

    pub(super) fn suppress(&self, agent_name: Option<&str>) -> bool {
        crate::reducer::is_codex_agent(agent_name) && !(self.0)()
    }
}

impl Default for CodexLaunchModeGate {
    fn default() -> Self {
        Self::new(|| true)
    }
}

impl fmt::Debug for CodexLaunchModeGate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CodexLaunchModeGate").finish_non_exhaustive()
    }
}

pub(super) fn project_item(mut item: CoordinatorChatItem, suppress: bool) -> CoordinatorChatItem {
    if suppress && let CoordinatorChatItemKind::Agent(agent) = &mut item.kind {
        agent.launch_mode = CoordinatorChatAgentLaunchMode::Unknown;
    }
    item
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_protocol::{CoordinatorChatAgentItem, CoordinatorChatAgentStatus};
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn runtime_rollback_preserves_native_facts_and_claude_modes() {
        let enabled = Arc::new(AtomicBool::new(true));
        let switch = enabled.clone();
        let gate = CodexLaunchModeGate::new(move || switch.load(Ordering::SeqCst));
        let item = CoordinatorChatItem {
            id: "child".into(),
            seq: 1,
            updated_seq: 1,
            ts_ms: 1000,
            kind: CoordinatorChatItemKind::Agent(
                CoordinatorChatAgentItem::builder()
                    .session_id("child")
                    .name("Inspect")
                    .status(CoordinatorChatAgentStatus::Running)
                    .launch_mode(CoordinatorChatAgentLaunchMode::Background)
                    .build(),
            ),
        };
        assert_eq!(project_item(item.clone(), gate.suppress(Some("codex-acp"))), item);
        enabled.store(false, Ordering::SeqCst);
        let projected = project_item(item.clone(), gate.suppress(Some("codex-acp")));
        let CoordinatorChatItemKind::Agent(agent) = projected.kind else {
            panic!()
        };
        assert_eq!(agent.launch_mode, CoordinatorChatAgentLaunchMode::Unknown);
        assert_eq!(
            project_item(item.clone(), gate.suppress(Some("claude-agent-acp"))),
            item
        );
        enabled.store(true, Ordering::SeqCst);
        assert_eq!(project_item(item.clone(), gate.suppress(Some("codex-acp"))), item);
    }
}
