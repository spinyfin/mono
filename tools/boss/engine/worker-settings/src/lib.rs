//! Worker settings and prompt compilation, independent of engine storage.
use boss_engine_driver as driver;
pub use boss_engine_structured_output as structured_output;
use boss_pr_review as pr_review;
use boss_ssh_transport as ssh_transport;

#[cfg(test)]
use boss_prose_vocabulary as prose_vocabulary;

pub mod answer_agent;
pub mod automation_triage;
pub mod build_info;
pub mod ci_failure;
pub mod compact_build;
pub mod operator_question;
pub mod progression_agent;
pub mod prompt_fragments;
pub mod turn_end_wording;
pub mod worker_prompt;
mod worker_rules_sections;
pub mod workspace_files;

/// Paths materialized before launching a worker.
#[derive(Debug, Clone)]
pub struct WrittenFiles {
    pub claude_md_path: std::path::PathBuf,
    /// Settings live outside the workspace and are passed to the driver at spawn.
    pub settings_path: std::path::PathBuf,
    pub gitignore_path: std::path::PathBuf,
}
