//! Project one validated plan entry onto the task fields the engine writes.
//!
//! First materialization and later plan corrections both go through here, so
//! a corrected task reads exactly like a freshly populated one.

use boss_protocol::{EffortLevel, ProjectPlanEntry, TaskKind};

use crate::footprint::parse_task_footprint_with_bypass_source;

/// The task fields derived from one plan entry.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct ProjectedEntry {
    pub name: String,
    /// Task description including the effort audit footer, which task
    /// insertion lifts into the effort columns.
    pub description: String,
    /// The effort audit footer on its own.
    pub effort_audit: String,
    pub kind: TaskKind,
    pub effort: EffortLevel,
    pub ordinal: i64,
    pub deferred: bool,
    pub human_driven: bool,
    pub target_repo_remote_url: Option<String>,
}

/// `index` is the entry's position in the plan, used when it has no ordinal.
pub fn project_entry(entry: &ProjectPlanEntry, index: usize) -> ProjectedEntry {
    let reasoning = entry
        .reasoning
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace('"', "'");
    let effort_audit = format!(
        "[effort-classification] level=`{}` matched-rule=`project-plan` reasons=\"{reasoning}\"",
        entry.effort.as_str()
    );

    let mut description = entry.description.trim().to_owned();
    if let Some(step) = &entry.human_step {
        description.push_str(&format!(
            "\n\nAction: {}\n\nWhy required: {}\n\nWhy human: {}\n\nDone when: {}\n\n",
            step.action.trim(),
            step.why_required.trim(),
            step.why_human.trim(),
            step.done_when.trim(),
        ));
        description.push_str(&effort_audit);
    } else {
        let footprint_markdown = entry.render_footprint_markdown();
        let footprint_brief =
            parse_task_footprint_with_bypass_source(&footprint_markdown, Some(entry.description.as_str()))
                .map(|footprint| footprint.brief())
                .unwrap_or(footprint_markdown);

        if !entry.deliverables.is_empty() {
            description.push_str("\n\nMajor deliverables:\n");
            for (deliverable_index, deliverable) in entry.deliverables.iter().enumerate() {
                description.push_str(&format!("{}. {}\n", deliverable_index + 1, deliverable.trim()));
            }
            description = description.trim_end().to_owned();
        }
        insert_footprint_block(&mut description, &footprint_brief);
        description.push_str(&effort_audit);
    }

    ProjectedEntry {
        name: entry.title.trim().to_owned(),
        description,
        effort_audit,
        kind: entry.kind.clone(),
        effort: entry.effort,
        ordinal: entry.ordinal.unwrap_or(index as i64),
        deferred: entry.deferred,
        human_driven: entry.human_step.is_some(),
        target_repo_remote_url: entry.target_repo_remote_url.clone(),
    }
}

fn insert_footprint_block(description: &mut String, brief: &str) {
    // Task insertion lifts the effort audit into columns and removes its footer.
    let at = description.find("[effort-classification]").unwrap_or(description.len());
    description.insert_str(
        at,
        &format!("\n\nExpected implementation footprint (from the design):\n{brief}\n\n"),
    );
}
