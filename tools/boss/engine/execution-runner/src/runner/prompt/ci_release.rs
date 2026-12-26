//! Launch eligibility and completion wording for releasing workers during CI.

use crate::work::WorkItem;
use boss_protocol::{CREATED_VIA_CI_FIX_PREFIX, ExecutionKind};

/// Fail closed for CI-related briefs: recognizing intent from arbitrary prose
/// is unsafe, so explicit CI references keep the usual wait policy. Bare
/// `"checks"` is excluded from word matching so ordinary verb use (e.g.
/// "the handler checks the lease") stays eligible.
const CI_PHRASES: &[&str] = &[
    "continuous integration",
    "required checks",
    "ci checks",
    "pr checks",
    "status checks",
    "buildkite checks",
    "github checks",
];

fn brief_allows(item: &WorkItem) -> bool {
    let (WorkItem::Task(task) | WorkItem::Chore(task)) = item else {
        return false;
    };
    if task.created_via.starts_with(CREATED_VIA_CI_FIX_PREFIX) {
        return false;
    }
    let brief = format!(
        "{} {} {}",
        task.name,
        task.description,
        super::super::work_item::work_item_details(item).unwrap_or_default()
    );
    let has_ci_word = brief
        .split(|c: char| !c.is_alphanumeric())
        .any(|word| ["ci", "buildkite"].iter().any(|term| word.eq_ignore_ascii_case(term)));
    let lower = brief.to_ascii_lowercase();
    !has_ci_word && !CI_PHRASES.iter().any(|phrase| lower.contains(phrase))
}

pub(crate) fn eligible(kind: &ExecutionKind, item: &WorkItem, root_item: Option<&WorkItem>) -> bool {
    if !matches!(
        kind,
        ExecutionKind::TaskImplementation | ExecutionKind::ChoreImplementation | ExecutionKind::RevisionImplementation
    ) {
        return false;
    }
    brief_allows(item) && root_item.is_none_or(brief_allows)
}

pub(super) fn directive() -> &'static str {
    "\n## Finish the worker while CI runs\n\
    Complete all required local validation and artifacts, rebase as required, then publish with cube pr create or cube pr update. Verify the GitHub-confirmed head equals the exact commit you intended to ship. Submit pr-created and observe acceptance, then submit propose done --outcome delivered against that confirmed head as your last action. The engine verifies and records the head when accepting delivery.\n\
    Do not wait for CI or run boss pr checks --wait. This completion policy overrides generic instructions to follow CI before declaring delivery; it does not waive local tests, lint, or evidence requirements. Finish and observe every local command you started. Do not claim CI passed. If CI has already failed, report the observed failure without claiming delivery means green.\n\
    The engine keeps this PR out of review and merge until required checks pass on the delivered head, and handles missing, cancelled or failed CI through its existing observation and repair flow. Only a failure requiring a code fix starts a repair worker. Your run, worker slot and workspace are released when delivery is accepted.\n"
}
