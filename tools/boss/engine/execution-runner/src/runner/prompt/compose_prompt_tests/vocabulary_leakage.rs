//! Worker prompts must not teach workers the engine's internal vocabulary.
//!
//! See [`crate::prose_vocabulary`] for why and for what counts as a hit. This
//! module runs every dispatch kind's assembled prompt and the probe and nudge
//! texts through that scanner; the generated worker rules are covered next to
//! their renderer.

use super::{
    ExecutionPromptParams, base_execution, bazel_workspace, chore_with_pr, chore_without_pr, ci_remediation_execution,
    compose_execution_prompt, design_task, revision_execution, revision_task_with_created_via, sample_ci_attempt,
    sample_conflict_attempt,
};
use crate::prose_vocabulary::{assert_no_forbidden_prose, forbidden_prose};
use crate::work::{CiRemediation, ConflictResolution, WorkExecution, WorkItem};
use boss_protocol::{EditorialRules, ExecutionKind, TaskKind};

struct Case {
    label: &'static str,
    execution: WorkExecution,
    work_item: WorkItem,
    conflict: Option<ConflictResolution>,
    ci: Option<CiRemediation>,
}

fn queue_ci(failure_kind: &str, failed_checks: Option<&str>) -> CiRemediation {
    let mut attempt = sample_ci_attempt();
    attempt.failure_kind = Some(failure_kind.into());
    if let Some(checks) = failed_checks {
        attempt.failed_checks = checks.into();
    }
    attempt
}

fn postmortem_task() -> WorkItem {
    let mut item = design_task();
    if let WorkItem::Task(task) = &mut item {
        task.kind = TaskKind::DesignPostmortem;
    }
    item
}

fn with_kind(mut execution: WorkExecution, kind: ExecutionKind) -> WorkExecution {
    execution.kind = kind;
    execution
}

fn case(
    label: &'static str,
    execution: WorkExecution,
    work_item: WorkItem,
    conflict: Option<ConflictResolution>,
    ci: Option<CiRemediation>,
) -> Case {
    Case {
        label,
        execution,
        work_item,
        conflict,
        ci,
    }
}

/// One representative `compose_execution_prompt` input per kind that composer
/// owns. Dedicated composers cover AnswerAgent, PrReviewGuide, and Progression.
fn representative_case(kind: &ExecutionKind) -> Case {
    const PR: &str = "https://github.com/org/repo/pull/42";
    match kind {
        ExecutionKind::AnswerAgent | ExecutionKind::PrReviewGuide | ExecutionKind::Progression => {
            unreachable!("dedicated composers cover {kind:?}")
        }
        ExecutionKind::TaskImplementation => case(
            "task",
            with_kind(base_execution(), kind.clone()),
            chore_without_pr(),
            None,
            None,
        ),
        ExecutionKind::ChoreImplementation => case("chore", base_execution(), chore_without_pr(), None, None),
        ExecutionKind::InvestigationImplementation => case(
            "investigation",
            with_kind(base_execution(), kind.clone()),
            chore_without_pr(),
            None,
            None,
        ),
        ExecutionKind::RevisionImplementation => {
            case("revision", revision_execution(PR), chore_with_pr(PR), None, None)
        }
        ExecutionKind::ConflictResolution => case(
            "conflict resolution",
            with_kind(revision_execution(PR), kind.clone()),
            revision_task_with_created_via(None, "merge-conflict:crz_frag_01"),
            Some(sample_conflict_attempt()),
            None,
        ),
        ExecutionKind::CiRemediation => case(
            "ci remediation",
            ci_remediation_execution(PR),
            chore_with_pr(PR),
            None,
            Some(sample_ci_attempt()),
        ),
        ExecutionKind::ProjectDesign => case(
            "project design",
            with_kind(base_execution(), kind.clone()),
            design_task(),
            None,
            None,
        ),
        ExecutionKind::ProductDesign => case(
            "product design",
            with_kind(base_execution(), kind.clone()),
            chore_without_pr(),
            None,
            None,
        ),
        ExecutionKind::PrReview => case(
            "pr review (generic)",
            with_kind(base_execution(), kind.clone()),
            chore_with_pr(PR),
            None,
            None,
        ),
        ExecutionKind::AutomationTriage => case(
            "automation triage (generic)",
            with_kind(base_execution(), kind.clone()),
            chore_without_pr(),
            None,
            None,
        ),
    }
}

/// Extra `compose_execution_prompt` scenarios that are not 1:1 with a kind
/// (resumed PR, queue eviction, rendered review findings, and so on).
fn extra_scenario_cases() -> Vec<Case> {
    const PR: &str = "https://github.com/org/repo/pull/42";
    vec![
        case(
            "task, resumed PR",
            with_kind(base_execution(), ExecutionKind::TaskImplementation),
            chore_with_pr(PR),
            None,
            None,
        ),
        case(
            "revision, rendered review findings",
            revision_execution(PR),
            review_findings_task(PR),
            None,
            None,
        ),
        case(
            "revision, conflict",
            revision_execution(PR),
            revision_task_with_created_via(None, "merge-conflict:crz_frag_01"),
            Some(sample_conflict_attempt()),
            None,
        ),
        case(
            "revision, ci fix",
            revision_execution(PR),
            revision_task_with_created_via(None, "ci-fix:crm_frag_01"),
            None,
            Some(sample_ci_attempt()),
        ),
        case(
            "revision, queue eviction",
            revision_execution(PR),
            revision_task_with_created_via(None, "ci-fix:crm_frag_01"),
            None,
            Some(queue_ci("trunk_queue_eviction", None)),
        ),
        case(
            "revision, queue eviction without a build",
            revision_execution(PR),
            revision_task_with_created_via(None, "ci-fix:crm_frag_01"),
            None,
            Some(queue_ci("trunk_queue_eviction", Some("[]"))),
        ),
        case(
            "revision, queue rebounce",
            revision_execution(PR),
            revision_task_with_created_via(None, "ci-fix:crm_frag_01"),
            None,
            Some(queue_ci("merge_queue_rebounce", None)),
        ),
        case(
            "revision, review guide comment",
            revision_execution(PR),
            revision_task_with_created_via(None, "guide-comment:rgs_1"),
            None,
            None,
        ),
        case(
            "design postmortem",
            with_kind(base_execution(), ExecutionKind::ProjectDesign),
            postmortem_task(),
            None,
            None,
        ),
    ]
}

fn review_findings_task(pr: &str) -> WorkItem {
    let result = boss_pr_review::ReviewResult::from_json(
        r#"{"pr_url":"https://github.com/org/repo/pull/42","head_sha":"abc",
        "summary":"Correct the missing validation.","revision_warranted":true,
        "findings":[{"severity":"high","category":"correctness","confidence":"high",
        "title":"Validate input","file":"src/input.rs","location":"parse_input",
        "detail":"Reject empty input before parsing."}]}"#,
    )
    .unwrap();
    let mut item = chore_with_pr(pr);
    if let WorkItem::Task(task) | WorkItem::Chore(task) = &mut item {
        let origin = boss_pr_review::ReviewOrigin { pr_number: Some(42) };
        task.name = boss_pr_review::render_revision_title(origin, result.findings.len());
        task.description = boss_pr_review::render_revision_instructions(&result, origin);
        assert_no_forbidden_prose(
            "post-merge follow-up title",
            &boss_pr_review::render_post_merge_followup_title(origin, result.findings.len()),
        );
        assert!(task.description.contains("review of PR #42 found"));
    }
    item
}

fn record_hits(label: &str, prompt: &str, failures: &mut Vec<String>) {
    for hit in forbidden_prose(prompt) {
        failures.push(format!("[{label}] {hit}"));
    }
}

fn scan_composed_case(case: &Case, workspace: &std::path::Path, rules: &EditorialRules, failures: &mut Vec<String>) {
    for seams in [false, true] {
        for editorial in [false, true] {
            let prompt = compose_execution_prompt(
                ExecutionPromptParams::builder()
                    .review_signal_checks(|_| &[])
                    .execution(&case.execution)
                    .work_item(&case.work_item)
                    .workspace_path(workspace)
                    .maybe_conflict_attempt(case.conflict.as_ref())
                    .maybe_ci_attempt(case.ci.as_ref())
                    .editorial_rules(rules)
                    .pr_template_set(&crate::pr_template::PrTemplateSet::default())
                    .editorial_enabled(editorial)
                    .run_done_proposals_seam_enabled(seams)
                    .build(),
            );
            // The shared writing rule rides along with every kind exactly once.
            assert_eq!(
                prompt.matches("**Write in project terms.**").count(),
                1,
                "[{} seams={seams} editorial={editorial}] shared writing rule missing or duplicated",
                case.label,
            );
            record_hits(
                &format!("{} seams={seams} editorial={editorial}", case.label),
                &prompt,
                failures,
            );
        }
    }
}

fn execution_for(kind: ExecutionKind, work_item_id: &str) -> WorkExecution {
    let mut execution = with_kind(base_execution(), kind);
    execution.work_item_id = work_item_id.to_owned();
    execution
}

#[tokio::test]
async fn worker_prompts_for_every_dispatch_kind_avoid_internal_vocabulary() {
    let workspace = bazel_workspace();
    let rules = EditorialRules::default();
    let mut failures = Vec::new();
    let (_dir, db) = crate::test_support::open_db();

    let answer_comment = {
        let (_root, series) = crate::test_support::seed_published_guide(&db, 9);
        crate::test_support::add_guide_comment(&db, &series, "why does this retry forever?")
    };
    let review_guide_comparison = {
        let product = crate::test_support::create_product(&db);
        let root = crate::test_support::create_active_chore(&db, &product, "Review changes");
        let packet = boss_pr_review_sources::SourcePacket {
            schema_version: 3,
            canonical_pr_url: "https://github.com/org/repo/pull/42".into(),
            pr_number: 42,
            title: "Review changes".into(),
            body: None,
            base_repository: "org/repo".into(),
            head_repository: "org/repo".into(),
            observed_base_sha: "base".into(),
            probe_base_sha: None,
            merge_base_sha: "merge-base".into(),
            head_sha: "head".into(),
            files: vec![],
            omissions: vec![],
            commits: None,
        };
        match db
            .persist_pr_review_guide_source_capture(&root, 1, crate::work::PrSourceCaptureTrigger::Creation, &packet)
            .unwrap()
        {
            crate::work::PrSourceCapturePersistOutcome::Stored(capture)
            | crate::work::PrSourceCapturePersistOutcome::Existing(capture) => capture.comparison_id,
            crate::work::PrSourceCapturePersistOutcome::IgnoredStaleObservation => {
                panic!("capture must persist")
            }
        }
    };
    let progression_item = {
        let product = crate::test_support::create_product(&db);
        let chore_id = crate::test_support::create_active_chore(&db, &product, "Lease failed");
        assert!(
            db.bounce_dispatch_failed_to_backlog(&chore_id, "cube_workspace_lease_failed", "cube refused the lease",)
                .unwrap()
        );
        chore_id
    };

    for kind in ExecutionKind::ALL {
        match kind {
            ExecutionKind::AnswerAgent => {
                let prompt = crate::runner::answer_agent_prompt::compose_answer_agent_prompt(
                    &db,
                    &execution_for(kind.clone(), &answer_comment.id),
                )
                .await;
                record_hits("answer-agent", &prompt, &mut failures);
            }
            ExecutionKind::PrReviewGuide => {
                let prompt = crate::runner::review_guide_prompt::compose_review_guide_prompt(
                    &db,
                    &execution_for(kind.clone(), &review_guide_comparison),
                    workspace.path(),
                    false,
                    &mut Default::default(),
                )
                .expect("review-guide composer must yield a prompt");
                record_hits("pr-review-guide", &prompt, &mut failures);
            }
            ExecutionKind::Progression => {
                let prompt = crate::runner::progression_prompt::compose_progression_prompt(
                    &db,
                    &execution_for(kind.clone(), &progression_item),
                    workspace.path(),
                )
                .await;
                record_hits("progression", &prompt, &mut failures);
            }
            ExecutionKind::TaskImplementation
            | ExecutionKind::ChoreImplementation
            | ExecutionKind::InvestigationImplementation
            | ExecutionKind::RevisionImplementation
            | ExecutionKind::ConflictResolution
            | ExecutionKind::CiRemediation
            | ExecutionKind::ProjectDesign
            | ExecutionKind::ProductDesign
            | ExecutionKind::PrReview
            | ExecutionKind::AutomationTriage => {
                scan_composed_case(&representative_case(kind), workspace.path(), &rules, &mut failures);
            }
        }
    }

    for extra in extra_scenario_cases() {
        scan_composed_case(&extra, workspace.path(), &rules, &mut failures);
    }

    failures.sort();
    failures.dedup();
    assert!(
        failures.is_empty(),
        "worker prompts leak internal vocabulary ({} distinct hits):\n{}",
        failures.len(),
        failures.join("\n"),
    );
}
