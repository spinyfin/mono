//! Worker settings and prompt compilation, independent of engine storage.
use boss_engine_driver as driver;
pub use boss_engine_structured_output as structured_output;
use boss_pr_review as pr_review;
use boss_ssh_transport as ssh_transport;

#[cfg(test)]
use boss_prose_vocabulary as prose_vocabulary;

#[path = "../../execution-runner/src/answer_agent.rs"]
pub mod answer_agent;
#[path = "../../execution-runner/src/automation_triage.rs"]
pub mod automation_triage;
#[path = "../../core/src/build_info.rs"]
pub mod build_info;
#[path = "../../execution-runner/src/ci_failure.rs"]
pub mod ci_failure;
#[path = "../../execution-runner/src/operator_question.rs"]
pub mod operator_question;
#[path = "../../execution-runner/src/progression_agent.rs"]
pub mod progression_agent;
#[path = "../../execution-runner/src/prompt_fragments.rs"]
pub mod prompt_fragments;
#[path = "../../execution-runner/src/turn_end_wording.rs"]
pub mod turn_end_wording;
#[path = "../../execution-runner/src/worker_setup.rs"]
pub mod worker_prompt;
#[path = "../../execution-runner/src/worker_rules_sections.rs"]
mod worker_rules_sections;
#[path = "../../core/src/worker_setup.rs"]
pub mod worker_setup;

/// Paths materialized before launching a worker.
#[derive(Debug, Clone)]
pub struct WrittenFiles {
    pub claude_md_path: std::path::PathBuf,
    /// Settings live outside the workspace and are passed to the driver at spawn.
    pub settings_path: std::path::PathBuf,
    pub gitignore_path: std::path::PathBuf,
}
