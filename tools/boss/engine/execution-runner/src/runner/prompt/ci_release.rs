//! Launch eligibility and completion wording for releasing workers during CI.

use crate::work::WorkItem;
use boss_protocol::ExecutionKind;

/// Fail closed for CI-related briefs: recognizing intent from arbitrary prose
/// is unsafe, so even an incidental CI reference keeps the usual wait policy.
pub(crate) fn eligible(kind: &ExecutionKind, item: &WorkItem) -> bool {
    if !matches!(
        kind,
        ExecutionKind::TaskImplementation | ExecutionKind::ChoreImplementation | ExecutionKind::RevisionImplementation
    ) {
        return false;
    }
    let (WorkItem::Task(task) | WorkItem::Chore(task)) = item else {
        return false;
    };
    if task.created_via.starts_with("ci-fix:") || task.created_via.starts_with("merge-queue") {
        return false;
    }
    let brief = format!(
        "{} {} {}",
        task.name,
        task.description,
        super::super::work_item::work_item_details(item).unwrap_or_default()
    );
    !brief.split(|c: char| !c.is_alphanumeric()).any(|word| {
        ["ci", "buildkite", "checks"]
            .iter()
            .any(|term| word.eq_ignore_ascii_case(term))
    }) && !brief.to_ascii_lowercase().contains("continuous integration")
}

pub(super) fn build_gate() -> String {
    "\n## CI is your build (Bazel workspace with Buildkite CI)\n\n\
        This repository's PR CI supplies the full build and test gate. As in the usual CI build workflow, it replaces the full local build/test pass and the full rebuild after a rebase. Keep individual local builds and tests used during development, preserve every other local validation requirement, and report the commands and actual results. The cube push gate still runs checkleft; do not run a separate pass first. Never bypass a failed check.\n".to_owned()
}

pub(super) fn directive() -> &'static str {
    "\n## Finish the worker while CI runs\n\
    Complete all required local validation and artifacts, rebase as required, then publish with cube pr create or cube pr update. Verify the GitHub-confirmed head equals the exact commit you intended to ship. Submit pr-created and observe acceptance, then submit propose done --outcome delivered against that confirmed head as your last action. The engine verifies and records the head when accepting delivery.\n\
    Do not wait for CI or run boss pr checks --wait. This completion policy overrides generic instructions to follow CI before declaring delivery; it does not waive local tests, lint, or evidence requirements. Finish and observe every local command you started. Do not claim CI passed. If CI has already failed, report the observed failure without claiming delivery means green.\n\
    The engine keeps this PR out of review and merge until required checks pass on the delivered head, and handles missing, cancelled or failed CI through its existing observation and repair flow. Only a failure requiring a code fix starts a repair worker. Your run, worker slot and workspace are released when delivery is accepted.\n"
}
