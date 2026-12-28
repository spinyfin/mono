#[cfg(test)]
pub(crate) use bazel::BazelForbiddenDepsCheck;

mod bazel;
mod code_patterns;
mod config_normalize;
mod doc_structure;
mod forbidden_imports_deps;
mod frontend_no_legacy_api;
mod no_check_level_file_scoping;
mod repo_visibility;
mod rust_test_rule_coverage;
mod todo_expiry;
mod typo;
mod workflow_action_version;
mod workflow_run_patterns;
mod workflow_shell_strict;
mod workflow_yaml;

use anyhow::Result;

use crate::check::CheckRegistry;

pub fn register_builtin_checks(registry: &mut CheckRegistry) -> Result<()> {
    registry.register(bazel::BazelForbiddenDepsCheck::default())?;
    registry.register(bazel::BazelPoliciesCheck)?;
    registry.register(bazel::BazelrcPoliciesCheck)?;
    registry.register(bazel::BazelversionPoliciesCheck)?;
    registry.register(code_patterns::CodePatternsCheck)?;
    registry.register(doc_structure::DocStructureCheck)?;
    registry.register(forbidden_imports_deps::ForbiddenImportsDepsCheck)?;
    registry.register(frontend_no_legacy_api::FrontendNoLegacyApiCheck)?;
    registry.register(no_check_level_file_scoping::NoCheckLevelFileScopingCheck)?;
    registry.register(repo_visibility::RepoVisibilityCheck)?;
    registry.register(rust_test_rule_coverage::RustTestRuleCoverageCheck)?;
    registry.register(todo_expiry::TodoExpiryCheck)?;
    registry.register(typo::TypoCheck)?;
    registry.register(workflow_action_version::WorkflowActionVersionCheck)?;
    registry.register(workflow_run_patterns::WorkflowRunPatternsCheck)?;
    registry.register(workflow_shell_strict::WorkflowShellStrictCheck)?;
    Ok(())
}
