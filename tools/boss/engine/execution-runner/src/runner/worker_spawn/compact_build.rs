//! Opt-in command delivery; no hooks, PATH changes or command interception.
use std::path::Path;

use boss_protocol::{ExecutionKind, WorkExecution};

use crate::work::TreatmentApplications;

pub(super) fn apply(
    prompt: String,
    treated: bool,
    driver: &str,
    workspace: &Path,
    execution: &WorkExecution,
    remote: bool,
    applications: &mut TreatmentApplications,
) -> String {
    let key = crate::feature_flags::flags::compact_build_output_v1::COMPACT_BUILD_OUTPUT_EXPERIMENT;
    if !treated {
        return prompt;
    }
    let eligible = !remote
        && matches!(driver, "claude" | "codex")
        && matches!(
            execution.kind,
            ExecutionKind::TaskImplementation
                | ExecutionKind::ChoreImplementation
                | ExecutionKind::RevisionImplementation
        )
        && ["MODULE.bazel", "WORKSPACE", "WORKSPACE.bazel"]
            .iter()
            .any(|marker| workspace.join(marker).is_file());
    if !eligible {
        super::application::decision(applications, key, false, None, "ineligible_driver_kind_or_workspace");
        return prompt;
    }
    match boss_worker_settings::compact_build::prepare(workspace, &execution.id) {
        Ok(script) => {
            super::application::decision(applications, key, true, Some("prompt"), "");
            format!("{prompt}{}", boss_worker_settings::compact_build::directive(&script))
        }
        Err(error) => {
            tracing::warn!(%error, "compact build command unavailable; keeping original build output");
            super::application::decision(applications, key, false, None, "command_install_failed");
            prompt
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::feature_flags::{ExperimentArm, ExperimentArmSet};
    use crate::work::TreatmentApplication;

    #[test]
    fn compact_build_delivery_keeps_control_disabled_and_ineligible_unchanged() {
        let key = crate::feature_flags::flags::compact_build_output_v1::COMPACT_BUILD_OUTPUT_EXPERIMENT;
        for (arm, driver, kind, remote, bazel, expected) in [
            (None, "codex", ExecutionKind::TaskImplementation, false, true, false),
            (
                Some(ExperimentArm::Control),
                "codex",
                ExecutionKind::TaskImplementation,
                false,
                true,
                false,
            ),
            (
                Some(ExperimentArm::Stopped),
                "codex",
                ExecutionKind::TaskImplementation,
                false,
                true,
                false,
            ),
            (
                Some(ExperimentArm::Treatment),
                "codex",
                ExecutionKind::TaskImplementation,
                false,
                true,
                true,
            ),
            (
                Some(ExperimentArm::Treatment),
                "claude",
                ExecutionKind::RevisionImplementation,
                false,
                true,
                true,
            ),
            (
                Some(ExperimentArm::Treatment),
                "grok",
                ExecutionKind::TaskImplementation,
                false,
                true,
                false,
            ),
            (
                Some(ExperimentArm::Treatment),
                "codex",
                ExecutionKind::PrReview,
                false,
                true,
                false,
            ),
            (
                Some(ExperimentArm::Treatment),
                "codex",
                ExecutionKind::TaskImplementation,
                true,
                true,
                false,
            ),
            (
                Some(ExperimentArm::Treatment),
                "codex",
                ExecutionKind::TaskImplementation,
                false,
                false,
                false,
            ),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            if bazel {
                std::fs::write(tmp.path().join("MODULE.bazel"), "").unwrap();
            }
            let mut arms = ExperimentArmSet::new();
            if let Some(arm) = arm {
                arms.insert(key, arm);
            }
            let mut applications = super::super::application::initial(&arms);
            let execution = WorkExecution::builder()
                .id("exec_test")
                .work_item_id("item")
                .repo_remote_url("https://github.com/example/repo")
                .kind(kind)
                .status(boss_protocol::ExecutionStatus::Running)
                .created_at("2026-12-22T00:00:00Z")
                .build();
            let prompt = apply(
                "original prompt".into(),
                arms.is_treated(key),
                driver,
                tmp.path(),
                &execution,
                remote,
                &mut applications,
            );
            assert_eq!(prompt.contains("Compact build and test output"), expected);
            assert_eq!(tmp.path().join(".boss-compact-build").exists(), expected);
            if expected {
                assert_eq!(applications[key], TreatmentApplication::applied(Some("prompt")));
                let script = tmp.path().join(".boss-compact-build/exec_test/compact_build.py");
                assert!(script.is_file());
                assert!(prompt.contains(script.to_str().unwrap()));
            } else {
                assert_eq!(prompt, "original prompt");
            }
        }
    }
}
