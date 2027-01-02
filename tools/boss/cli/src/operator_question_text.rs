//! Human-readable rendering of an operator question for `boss task show`.

use boss_protocol::{OperatorAnswerType, OperatorQuestionRecord, ScopeDeferralStatus};

/// The lines `boss task show` prints for one question, answer or withdrawal.
///
/// A question whose two answers are named actions lists those names as
/// options (answerable with `boss task answer --choice "<name>"`, or with
/// `--yes` / `--no` as before); a genuine Yes/No question lists none.
pub(crate) fn operator_question_lines(record: &OperatorQuestionRecord) -> Vec<String> {
    let q = &record.question;
    let mut lines = vec![format!(
        "\nOperator question {} ({:?}): {}",
        q.id, record.status, q.text
    )];
    let answer_type = match &q.answer_type {
        OperatorAnswerType::YesNo => "yes_no",
        OperatorAnswerType::YesNoWait { .. } => "yes_no_wait",
        OperatorAnswerType::CreatePrerequisiteTask { .. } => "create_prerequisite_task",
        OperatorAnswerType::LinkPrerequisiteTask { .. } => "link_prerequisite_task",
        OperatorAnswerType::MultipleChoice { .. } => "multiple_choice",
        OperatorAnswerType::PerItemChoice { .. } => "per_item_choice",
        OperatorAnswerType::Prompt => "prompt",
    };
    lines.push(format!(
        "  Answer type: {answer_type}; asked: {}; execution: {}",
        q.asked_at, q.execution_id
    ));
    lines.push(format!("  Explanation: {}", q.explanation));
    if let OperatorAnswerType::YesNoWait { name, brief } = &q.answer_type {
        lines.push(format!("  Human prerequisite on No: {name}"));
        lines.extend(brief.lines().map(|line| format!("    {line}")));
        lines.push("  Yes proceeds now. No waits for human completion when human_prerequisite_answers is on (default); off restores restart on No.".into());
    }
    if let OperatorAnswerType::CreatePrerequisiteTask { name, brief, .. } = &q.answer_type {
        lines.push(format!("  Proposed prerequisite task: {name}"));
        lines.push("  Proposed brief:".into());
        lines.extend(brief.lines().map(|line| format!("    {line}")));
        if let Some(spec) = q.answer_type.file_count_bypass() {
            let suffix = if q.answer_type.no_coherent_split().is_some() {
                "Yes authorizes a file-count exception for this PR only; No continues the search for a split."
                    .to_owned()
            } else if q.answer_type.no_authorizes_file_count_bypass() {
                let label = q.answer_type.option_labels().map_or("No", |labels| labels.no.as_str());
                format!("{label} authorizes a file-count exception for this PR only.")
            } else {
                "Yes applies the split; No declines it without authorizing a file-count exception.".to_owned()
            };
            lines.push(format!(
                "  File-count split: {} files, limit {}. {suffix}",
                spec.files, spec.limit
            ));
        }
    }
    if let OperatorAnswerType::LinkPrerequisiteTask {
        name,
        pr_url,
        work_item_id,
        ..
    } = &q.answer_type
    {
        if !name.is_empty() {
            lines.push(format!("  Existing prerequisite task: {name}"));
        }
        if let Some(pr_url) = pr_url.as_deref().filter(|url| !url.is_empty()) {
            lines.push(format!("  Existing pull request: {pr_url}"));
        }
        if !work_item_id.is_empty() {
            lines.push(format!("  Existing task id: {work_item_id}"));
        }
    }
    if let Some(labels) = q.answer_type.option_labels() {
        lines.push("  Options:".into());
        lines.push(format!("    {} (--choice \"{}\" or --yes)", labels.yes, labels.yes));
        lines.push(format!("    {} (--choice \"{}\" or --no)", labels.no, labels.no));
    }
    if let OperatorAnswerType::MultipleChoice {
        choices,
        options,
        scope_deferral,
    } = &q.answer_type
    {
        if let Some(deferral) = scope_deferral {
            lines.extend(scope_deferral_lines(deferral, choices, "  "));
        }
        lines.push("  Options:".into());
        if options.len() == choices.len() {
            lines.extend(
                options
                    .iter()
                    .map(|option| format!("    {} [{}]", option.label, option.disposition)),
            );
        } else {
            lines.extend(choices.iter().map(|choice| format!("    {choice}")));
        }
    }
    if let OperatorAnswerType::PerItemChoice {
        items,
        choices,
        bulk_labels,
        subject,
    } = &q.answer_type
    {
        if let Some(subject) = subject {
            let pr_url = subject.pr_url.as_deref().filter(|url| !url.is_empty());
            match (subject.pr_number, pr_url) {
                (Some(number), Some(url)) => lines.push(format!("  PR: #{number} ({url})")),
                (Some(number), None) => lines.push(format!("  PR: #{number}")),
                (None, Some(url)) => lines.push(format!("  PR: {url}")),
                (None, None) => {}
            }
            let work_item_name = subject.work_item_name.as_deref().filter(|name| !name.is_empty());
            let work_item_id = subject.work_item_id.as_deref().filter(|id| !id.is_empty());
            match (work_item_name, work_item_id) {
                (Some(name), Some(id)) => lines.push(format!("  Work item: {name} ({id})")),
                (Some(name), None) => lines.push(format!("  Work item: {name}")),
                (None, Some(id)) => lines.push(format!("  Work item: {id}")),
                (None, None) => {}
            }
        }
        lines.push("  Items:".into());
        for item in items {
            if let Some(severity) = item.severity.as_deref().filter(|s| !s.is_empty()) {
                lines.push(format!("    {} [{severity}] {}", item.id, item.label));
            } else {
                lines.push(format!("    {}: {}", item.id, item.label));
            }
            if let Some(summary) = item.summary.as_deref().filter(|s| !s.is_empty()) {
                lines.push(format!("      Summary: {summary}"));
            }
            if let Some(detail) = item.detail.as_deref().filter(|s| !s.is_empty()) {
                lines.push(format!("      Detail: {detail}"));
            }
            if let Some(recommendation) = item.recommendation.as_deref().filter(|s| !s.is_empty()) {
                lines.push(format!("      Recommendation: {recommendation}"));
            }
            if let Some(evidence) = item.evidence.as_deref().filter(|s| !s.is_empty()) {
                lines.push(format!("      Evidence: {evidence}"));
            }
            if let Some(url) = item.source_url.as_deref().filter(|s| !s.is_empty()) {
                let label = item
                    .source_label
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Source");
                lines.push(format!("      {label}: {url}"));
            }
            if let Some(status) = &item.scope_deferral {
                lines.extend(scope_deferral_lines(status, choices, "      "));
            }
        }
        lines.push("  Options per item:".into());
        lines.extend(choices.iter().map(|choice| format!("    {choice}")));
        if !bulk_labels.is_empty() {
            lines.push("  Bulk options:".into());
            lines.extend(
                bulk_labels
                    .iter()
                    .map(|label| format!("    {label} (--choice \"{label}\")")),
            );
        }
        lines.push("  Answer with: --choice \"<id>=<option>;<id>=<option>\" (or JSON object)".into());
    }
    if let Some(answer) = &record.answer {
        lines.push(format!(
            "  Answer: {}; by: {}; at: {}",
            q.answer_type.describe_answer(answer),
            record.answered_by.as_deref().unwrap_or(""),
            record.answered_at.as_deref().unwrap_or("")
        ));
    }
    if let Some(dismissal) = &record.dismissal {
        lines.push(format!("  Dismissed by: {}; at: {}", dismissal.by, dismissal.at));
        if let Some(note) = &dismissal.note {
            lines.push(format!("  Note: {note}"));
        }
    }
    if let Some(reason) = &record.withdrawn_reason {
        lines.push(format!("  Withdrawn: {reason}"));
    }
    lines
}

/// What a scope decision gives up, what tracks it and what each answer does.
/// Shared by whole-card and per-finding questions.
fn scope_deferral_lines(deferral: &ScopeDeferralStatus, choices: &[String], indent: &str) -> Vec<String> {
    let mut lines = Vec::new();
    if deferral.required_by_original_brief {
        lines.push(format!("{indent}Notice: The original brief required this."));
    }
    if !deferral.gives_up.is_empty() {
        lines.push(format!("{indent}Gives up: {}", deferral.gives_up));
    }
    if deferral.records.is_empty() {
        lines.push(format!("{indent}Deferred scope tracking: no follow-up is filed"));
    } else {
        lines.push(format!("{indent}Deferred scope tracking:"));
        for rec in &deferral.records {
            let id_label = match rec.display_id.as_deref() {
                Some(disp) => format!("{disp} ({})", rec.id),
                None => rec.id.clone(),
            };
            let status_suffix = rec.status.as_deref().map(|s| format!(" ({s})")).unwrap_or_default();
            let pr_suffix = rec.pr_url.as_deref().map(|url| format!(" [{url}]")).unwrap_or_default();
            lines.push(format!(
                "{indent}  [task] {id_label}{status_suffix}: {}{pr_suffix}",
                rec.summary
            ));
        }
    }
    if !choices.is_empty() && deferral.choice_effects.len() == choices.len() {
        for (choice, effect) in choices.iter().zip(&deferral.choice_effects) {
            lines.push(format!("{indent}{choice}: {effect}"));
        }
    } else {
        lines.push(format!("{indent}Confirm effect: {}", deferral.confirm_effect));
        if let Some(reject_effect) = deferral.reject_effect.as_deref() {
            lines.push(format!("{indent}Reject effect: {reject_effect}"));
        }
    }
    if !deferral.archived_task_ids.is_empty() {
        lines.push(format!(
            "{indent}Archived follow-up tasks: {}",
            deferral.archived_task_ids.join(", ")
        ));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_protocol::{
        AnswerOptionLabels, FileCountBypassSpec, OperatorAnswer, OperatorChoiceItem, OperatorQuestionStatus,
        OperatorQuestionSubject, OperatorQuestionView,
    };

    fn record(answer_type: OperatorAnswerType, answer: Option<OperatorAnswer>) -> OperatorQuestionRecord {
        OperatorQuestionRecord::builder()
            .question(
                OperatorQuestionView::builder()
                    .id("oq_example")
                    .text("Split this 48-file change?")
                    .answer_type(answer_type)
                    .explanation("Context:\nToo big.")
                    .asked_at("1700000000")
                    .execution_id("exec_example")
                    .build(),
            )
            .work_item_id("task_example")
            .status(if answer.is_some() {
                OperatorQuestionStatus::Answered
            } else {
                OperatorQuestionStatus::Open
            })
            .maybe_answer(answer)
            .maybe_answered_by(Some("human".to_owned()))
            .maybe_answered_at(Some("1700000100".to_owned()))
            .build()
    }

    fn split(labels: Option<AnswerOptionLabels>) -> OperatorAnswerType {
        OperatorAnswerType::CreatePrerequisiteTask {
            name: "Extract the first PR".into(),
            brief: "Land the first capability.".into(),
            file_count_bypass: Some(FileCountBypassSpec::new(48, 30)),
            option_labels: labels,
            existing_id: None,
            existing_pr: None,
        }
    }

    #[test]
    fn a_split_question_lists_its_options_and_the_answer_by_name() {
        let open =
            operator_question_lines(&record(split(Some(AnswerOptionLabels::split_or_bypass())), None)).join("\n");
        assert!(open.contains("Options:\n    Split (--choice \"Split\" or --yes)\n    Bypass limit (--choice \"Bypass limit\" or --no)"), "{open}");
        assert!(
            open.contains("Bypass limit authorizes a file-count exception for this PR only."),
            "{open}"
        );
        let answered = operator_question_lines(&record(
            split(Some(AnswerOptionLabels::split_or_bypass())),
            Some(OperatorAnswer::YesNo { value: false }),
        ))
        .join("\n");
        assert!(answered.contains("Answer: Bypass limit (no); by: human"), "{answered}");
    }

    #[test]
    fn a_question_without_option_names_is_listed_as_yes_no() {
        let old =
            operator_question_lines(&record(split(None), Some(OperatorAnswer::YesNo { value: false }))).join("\n");
        assert!(!old.contains("Options:"), "{old}");
        assert!(
            old.contains("No declines it without authorizing a file-count exception."),
            "{old}"
        );
        assert!(!old.contains("Bypass limit"), "{old}");
        assert!(old.contains("Answer: No; by: human"), "{old}");
        let yes_no = operator_question_lines(&record(OperatorAnswerType::YesNo, None)).join("\n");
        assert!(!yes_no.contains("Options:"), "{yes_no}");
        let choice = operator_question_lines(&record(
            OperatorAnswerType::MultipleChoice {
                choices: vec!["a".into(), "b".into()],
                options: vec![],
                scope_deferral: None,
            },
            Some(OperatorAnswer::MultipleChoice { value: "b".into() }),
        ))
        .join("\n");
        assert!(choice.contains("Options:\n    a\n    b"), "{choice}");
        assert!(choice.contains("Answer: b;"), "{choice}");

        let typed_choice = operator_question_lines(&record(
            OperatorAnswerType::multiple_choice(vec![
                boss_protocol::OperatorChoiceOption::archive("Chore is obsolete, archive it"),
                boss_protocol::OperatorChoiceOption::resume("Retry"),
            ]),
            None,
        ))
        .join("\n");
        assert!(
            typed_choice.contains("Options:\n    Chore is obsolete, archive it [archive]\n    Retry [resume]"),
            "{typed_choice}"
        );
    }

    #[test]
    fn a_question_with_no_coherent_split_describes_the_yes_exception() {
        let mut answer_type = split(None);
        if let OperatorAnswerType::CreatePrerequisiteTask { name, brief, .. } = &mut answer_type {
            name.clear();
            brief.clear();
        }
        let listed = operator_question_lines(&record(answer_type, None)).join("\n");
        assert!(
            listed.contains("Yes authorizes a file-count exception for this PR only"),
            "{listed}"
        );
        assert!(listed.contains("No continues the search for a split"), "{listed}");
        assert!(!listed.contains("Yes applies the split"), "{listed}");
    }

    #[test]
    fn a_link_question_lists_the_existing_task_and_pull_request() {
        let listed = operator_question_lines(&record(
            OperatorAnswerType::LinkPrerequisiteTask {
                existing_id: None,
                existing_pr: Some("https://github.com/acme/widget/pull/9".into()),
                work_item_id: "task_abc".into(),
                name: "Land the wiring".into(),
                pr_url: Some("https://github.com/acme/widget/pull/9".into()),
            },
            None,
        ))
        .join("\n");
        assert!(listed.contains("Answer type: link_prerequisite_task"), "{listed}");
        assert!(
            listed.contains("Existing prerequisite task: Land the wiring"),
            "{listed}"
        );
        assert!(
            listed.contains("Existing pull request: https://github.com/acme/widget/pull/9"),
            "{listed}"
        );
        assert!(listed.contains("Existing task id: task_abc"), "{listed}");
    }

    #[test]
    fn a_per_item_question_renders_subject_pr_and_work_item() {
        let item = OperatorChoiceItem::builder()
            .id("f1")
            .label("Handle missing config key")
            .file("src/config.rs")
            .build();
        let full = operator_question_lines(&record(
            OperatorAnswerType::PerItemChoice {
                items: vec![item.clone()],
                choices: vec!["Add to PR".into(), "Drop".into()],
                bulk_labels: Vec::new(),
                subject: Some(OperatorQuestionSubject {
                    pr_number: Some(42),
                    pr_url: Some("https://github.com/example/repo/pull/42".into()),
                    work_item_id: Some("task_owner".into()),
                    work_item_name: Some("Add bracket seeding".into()),
                }),
            },
            None,
        ))
        .join("\n");
        assert!(
            full.contains("  PR: #42 (https://github.com/example/repo/pull/42)"),
            "{full}"
        );
        assert!(full.contains("  Work item: Add bracket seeding (task_owner)"), "{full}");
        assert!(full.contains("    f1: Handle missing config key"), "{full}");

        let partial = operator_question_lines(&record(
            OperatorAnswerType::PerItemChoice {
                items: vec![item],
                choices: vec!["Add to PR".into()],
                bulk_labels: Vec::new(),
                subject: Some(OperatorQuestionSubject {
                    pr_number: Some(42),
                    pr_url: Some(String::new()),
                    work_item_id: Some("task_owner".into()),
                    work_item_name: None,
                }),
            },
            None,
        ))
        .join("\n");
        assert!(partial.contains("  PR: #42\n"), "{partial}");
        assert!(partial.contains("  Work item: task_owner\n"), "{partial}");

        let finding_item = OperatorChoiceItem::builder()
            .id("C3")
            .label("Production calibration snapshot not performed")
            .severity("high")
            .summary("Requires live production metrics.")
            .evidence("Sandbox cannot reach production DB.")
            .recommendation("Worker cannot do this: requires production data.")
            .recommended_choice("Accept: leave out of this PR")
            .source_url("https://github.com/spinyfin/mono/pull/4315#discussion_r1")
            .source_label("Review comment")
            .build();
        let scope = operator_question_lines(&record(
            OperatorAnswerType::PerItemChoice {
                items: vec![finding_item],
                choices: vec!["Accept: leave out of this PR".into(), "Fix in this PR".into()],
                bulk_labels: vec!["Accept all".into(), "Fix all".into()],
                subject: None,
            },
            None,
        ))
        .join("\n");
        assert!(
            scope.contains("    C3 [high] Production calibration snapshot not performed"),
            "{scope}"
        );
        assert!(
            scope.contains("      Summary: Requires live production metrics."),
            "{scope}"
        );
        assert!(
            scope.contains("      Recommendation: Worker cannot do this: requires production data."),
            "{scope}"
        );
        assert!(
            scope.contains("      Evidence: Sandbox cannot reach production DB."),
            "{scope}"
        );
        assert!(
            scope.contains("      Review comment: https://github.com/spinyfin/mono/pull/4315#discussion_r1"),
            "{scope}"
        );
        assert!(scope.contains("    Accept all (--choice \"Accept all\")"), "{scope}");
        assert!(scope.contains("    Fix all (--choice \"Fix all\")"), "{scope}");
    }

    #[test]
    fn a_mixed_per_item_question_renders_each_finding_with_its_disposition_kind() {
        let scope_item = OperatorChoiceItem::builder()
            .id("C1")
            .label("Production calibration snapshot not performed")
            .severity("high")
            .summary("Proposed deferral: Requires live production database metrics.")
            .detail("Proposed as deferred scope.")
            .recommendation("Worker cannot do this: requires production data.")
            .recommended_choice("Accept: defer or confirm rejection")
            .evidence("Sandbox cannot reach production DB.")
            .build();
        let rejected_item = OperatorChoiceItem::builder()
            .id("C2")
            .label("Add a test for empty input")
            .severity("high")
            .summary("Rejected (rejected_premise): Missing test for empty input.")
            .detail("Rejected as rejected_premise.")
            .recommendation("No recommendation.")
            .evidence("src/lib.rs:42 already covers empty input.")
            .build();
        let rendered = operator_question_lines(&record(
            OperatorAnswerType::PerItemChoice {
                items: vec![scope_item, rejected_item],
                choices: vec!["Accept: defer or confirm rejection".into(), "Fix in this PR".into()],
                bulk_labels: vec!["Accept all".into(), "Fix all".into()],
                subject: None,
            },
            None,
        ))
        .join("\n");
        assert!(
            rendered.contains("    C1 [high] Production calibration snapshot not performed\n      Summary: Proposed deferral: Requires live production database metrics.\n      Detail: Proposed as deferred scope."),
            "{rendered}"
        );
        assert!(
            rendered.contains("    C2 [high] Add a test for empty input\n      Summary: Rejected (rejected_premise): Missing test for empty input.\n      Detail: Rejected as rejected_premise."),
            "{rendered}"
        );
        assert!(
            rendered.contains("    Accept: defer or confirm rejection"),
            "{rendered}"
        );
    }

    #[test]
    fn scope_deferral_lines_render_linked_record_or_no_followup_filed() {
        let linked = operator_question_lines(&record(
            OperatorAnswerType::multiple_choice(vec![
                boss_protocol::OperatorChoiceOption::resume("Confirm: accept the scope disposition"),
                boss_protocol::OperatorChoiceOption::resume("Reject: fix the finding in this PR"),
            ])
            .with_scope_deferral(
                boss_protocol::ScopeDeferralStatus::builder()
                    .claimed_tracking(true)
                    .gives_up("Confirm leaves out of this PR: C1 (high) — Geometry.")
                    .confirm_effect("Tracked in T7 (\"Deferred: Geometry\") (autostart on, gated on this PR merging). Confirm leaves it scheduled to start automatically once this PR merges.")
                    .reject_effect("Reject archives T7 (\"Deferred: Geometry\") with the reason recorded and resumes the revision to fix the finding in this PR.")
                    .records(vec![
                        boss_protocol::ScopeDeferralRecord::builder()
                            .id("task_7")
                            .work_item_id("task_7")
                            .display_id("T7")
                            .status("gated on PR merge, autostart on")
                            .summary("Deferred: Geometry")
                            .build(),
                    ])
                    .build(),
            ),
            None,
        ))
        .join("\n");
        assert!(
            linked.contains("[task] T7 (task_7) (gated on PR merge, autostart on): Deferred: Geometry"),
            "{linked}"
        );
        assert!(
            linked.contains("Gives up: Confirm leaves out of this PR: C1 (high) — Geometry."),
            "{linked}"
        );
        assert!(linked.contains("Confirm effect: Tracked in T7"), "{linked}");
        assert!(linked.contains("Reject effect: Reject archives T7"), "{linked}");

        let unrecorded = operator_question_lines(&record(
            OperatorAnswerType::multiple_choice(vec![
                boss_protocol::OperatorChoiceOption::resume("Confirm: accept the scope disposition"),
                boss_protocol::OperatorChoiceOption::resume("Reject: fix the finding in this PR"),
            ])
            .with_scope_deferral(
                boss_protocol::ScopeDeferralStatus::builder()
                    .claimed_tracking(true)
                    .required_by_original_brief(true)
                    .gives_up("Confirm leaves out of this PR: C1 (high) — Byte-level stall timeout.")
                    .confirm_effect("Confirm drops this work; nothing will be filed.")
                    .records(vec![])
                    .build(),
            ),
            None,
        ))
        .join("\n");
        assert!(
            unrecorded.contains("Notice: The original brief required this."),
            "{unrecorded}"
        );
        assert!(
            unrecorded.contains("Deferred scope tracking: no follow-up is filed"),
            "{unrecorded}"
        );
        assert!(
            unrecorded.contains("Confirm effect: Confirm drops this work; nothing will be filed."),
            "{unrecorded}"
        );
    }

    #[test]
    fn a_per_item_scope_question_flags_what_the_original_brief_required() {
        let item = OperatorChoiceItem::builder()
            .id("C1")
            .label("Byte-level stall timeout")
            .scope_deferral(Box::new(
                boss_protocol::ScopeDeferralStatus::builder()
                    .claimed_tracking(false)
                    .required_by_original_brief(true)
                    .gives_up("Leaves out of this PR: C1 (high).")
                    .confirm_effect("Accept files a follow-up for this finding that starts once this PR merges.")
                    .records(vec![])
                    .build(),
            ))
            .build();
        let rendered = operator_question_lines(&record(
            OperatorAnswerType::PerItemChoice {
                items: vec![item],
                choices: vec!["Accept: leave out of this PR".into(), "Fix in this PR".into()],
                bulk_labels: Vec::new(),
                subject: None,
            },
            None,
        ))
        .join("\n");
        for expected in [
            "      Notice: The original brief required this.",
            "      Gives up: Leaves out of this PR: C1 (high).",
            "      Deferred scope tracking: no follow-up is filed",
            "      Confirm effect: Accept files a follow-up",
        ] {
            assert!(rendered.contains(expected), "{rendered}");
        }
    }
}
