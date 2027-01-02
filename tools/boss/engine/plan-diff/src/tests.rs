use super::*;
use boss_protocol::{EffortLevel, ProposedEdge, TaskKind};

fn entry(id: Option<&str>, handle: Option<&str>, title: &str) -> ProjectPlanEntry {
    ProjectPlanEntry {
        target_repo_remote_url: None,
        handle: handle.map(str::to_owned),
        id: id.map(str::to_owned),
        title: title.to_owned(),
        kind: TaskKind::ProjectTask,
        deliverables: vec!["Ship it".to_owned()],
        likely_changed_files: vec!["src/lib.rs".to_owned()],
        estimated_changed_files: 1,
        estimated_changed_lines: 100,
        generated_deletions: None,
        effort: EffortLevel::Small,
        reasoning: "One reviewable unit.".to_owned(),
        description: format!("Implement {title}."),
        ordinal: None,
        deferred: false,
    }
}

fn plan(entries: Vec<ProjectPlanEntry>) -> ProjectPlan {
    ProjectPlan {
        entries,
        edges: vec![],
        merge_order_hints: vec![],
        confidence: Default::default(),
        notes: "One bounded unit per entry.".to_owned(),
    }
}

#[test]
fn matches_by_id_and_treats_unknown_ids_as_adds() {
    let old = plan(vec![
        entry(Some("storage"), Some("storage"), "Add storage"),
        entry(Some("cli"), Some("cli"), "Wire the CLI"),
    ]);
    let mut new_entries = vec![
        entry(Some("storage"), Some("storage"), "Add storage"),
        entry(Some("cli"), Some("cli"), "Wire the CLI (fixed)"),
        entry(Some("docs"), Some("docs"), "Document the plan"),
    ];
    new_entries[1].description = "Fixed CLI.".to_owned();
    let new = plan(new_entries);
    let diff = diff_plan(&old, &new, &[]).unwrap();
    assert_eq!(diff.summary(), "updates 1 task, adds 1");
    assert!(
        diff.matched
            .iter()
            .any(|entry| entry.fate == EntryFate::Changed && entry.key == "id:cli")
    );
}

#[test]
fn refuses_to_guess_titles_when_old_entries_lack_ids() {
    let old = plan(vec![entry(None, Some("storage"), "Add storage")]);
    let new = plan(vec![entry(None, Some("storage"), "Add storage layer")]);
    let err = diff_plan(&old, &new, &[]).unwrap_err();
    assert!(err.contains("does not guess"), "{err}");
}

#[test]
fn extra_continues_are_refused_when_every_old_entry_has_an_id() {
    let old = plan(vec![entry(Some("storage"), Some("storage"), "Add storage")]);
    let new = plan(vec![entry(Some("storage"), Some("storage"), "Add storage")]);
    let err = match_plan_entries(
        &old,
        &new,
        &[PlanEntryContinuation {
            new: "storage".to_owned(),
            previous: "storage".to_owned(),
        }],
    )
    .unwrap_err();
    assert!(err.contains("omit continues"), "{err}");
}

#[test]
fn refuses_a_new_entry_without_an_id_when_the_stored_plan_has_ids() {
    let old = plan(vec![entry(Some("storage"), Some("storage"), "Add storage")]);
    let new = plan(vec![entry(None, Some("storage"), "Add storage")]);
    let err = match_plan_entries(&old, &new, &[]).unwrap_err();
    assert!(err.contains("keep those ids"), "{err}");
}

#[test]
fn refuses_an_unlisted_same_handle_when_continues_is_partial() {
    let old = plan(vec![
        entry(None, Some("cleanup"), "Clean flags"),
        entry(None, Some("docs"), "Tidy the docs"),
    ]);
    let new = plan(vec![
        entry(Some("cleanup-core"), Some("cleanup-core"), "Clean core flags"),
        entry(None, Some("docs"), "Rewrite the docs"),
    ]);
    let err = match_plan_entries(
        &old,
        &new,
        &[PlanEntryContinuation {
            new: "cleanup-core".to_owned(),
            previous: "cleanup".to_owned(),
        }],
    )
    .unwrap_err();
    assert!(err.contains("state the continuation explicitly"), "{err}");
}

#[test]
fn continues_maps_handle_or_exact_title() {
    let old = plan(vec![
        entry(None, Some("cleanup-a"), "Clean flags A"),
        entry(None, None, "Remove leftover files"),
    ]);
    let new = plan(vec![
        entry(Some("cleanup-core"), Some("cleanup-core"), "Clean core flags"),
        entry(Some("remove-files"), None, "Remove leftover generated files"),
    ]);
    let continues = vec![
        PlanEntryContinuation {
            new: "cleanup-core".to_owned(),
            previous: "cleanup-a".to_owned(),
        },
        PlanEntryContinuation {
            new: "remove-files".to_owned(),
            previous: "Remove leftover files".to_owned(),
        },
    ];
    let diff = diff_plan(&old, &new, &continues).unwrap();
    assert_eq!(diff.matched.len(), 2);
    assert!(diff.matched.iter().all(|entry| entry.fate == EntryFate::Changed));
}

#[test]
fn edge_change_marks_an_otherwise_identical_entry_touched() {
    let mut old = plan(vec![entry(Some("a"), Some("a"), "A"), entry(Some("b"), Some("b"), "B")]);
    old.edges = vec![ProposedEdge {
        dependent: "b".to_owned(),
        prerequisite: "a".to_owned(),
    }];
    let new = plan(vec![entry(Some("a"), Some("a"), "A"), entry(Some("b"), Some("b"), "B")]);
    let diff = diff_plan(&old, &new, &[]).unwrap();
    assert_eq!(diff.summary(), "updates 1 task");
    assert!(
        diff.matched
            .iter()
            .any(|entry| entry.key == "id:b" && entry.edges_changed)
    );
}
