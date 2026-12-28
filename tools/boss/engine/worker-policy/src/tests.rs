//! Tests for the worker exposure boundary.
//!
//! The policy half is deliberately tested by *behaviour of the decision*, not
//! by reciting the allowlist back — a test that mirrors the table would pass
//! for any table. So the assertions here are the properties that matter: the
//! verbs a live worker prompt actually instructs must be allowed (otherwise
//! this change breaks triage, CI-remediation, conflict and answer-agent runs
//! on the day it lands), the mutating taxonomy verbs must be denied *with a
//! redirect the worker can act on*, and nothing may be denied without a
//! message that says what to do next.

use super::*;
use boss_protocol::{
    BranchNaming, CoordinatorChatOperation, CoordinatorRecreateReason, CoordinatorThreadsOperation, CreateIdeaInput,
    ExecutionKind, ExecutionStatus, FrontendEvent, FrontendRequest, Idea, IdeaGraduationKind, IdeaPatch, IdeaStatus,
    Product, ProposalKind, Task, TaskKind, TaskStatus, WorkExecution, WorkItemDependencyDetail, WorkItemPatch, WorkRun,
    WorkerContextBundle, WorkerTierDenialReason,
};
use policy::variant_name;
use serde_json::json;

// ── Fixtures ─────────────────────────────────────────────────────────────────

fn execution() -> WorkExecution {
    WorkExecution::builder()
        .id("exec_1")
        .work_item_id("chore_1")
        .kind(ExecutionKind::TaskImplementation)
        .status(ExecutionStatus::Running)
        .repo_remote_url("git@github.com:o/r.git")
        .created_at("1700000000")
        .branch_naming(BranchNaming::BossExecPrefix)
        .build()
}

fn run() -> WorkRun {
    WorkRun::builder()
        .id("run_1")
        .agent_id("agent_1")
        .execution_id("exec_1")
        .created_at("1700000000")
        .status("active")
        .transcript_path("/Users/someone/Library/Application Support/Boss/transcripts/exec_1.jsonl")
        .artifacts_path("/Users/someone/Library/Application Support/Boss/artifacts/exec_1")
        .build()
}

/// Assert `request` is allowed, with the verb name in the failure message so
/// a regression says which one broke.
fn assert_allowed(request: FrontendRequest) {
    let decision = worker_verb_decision(&request);
    assert!(
        decision.is_allowed(),
        "{} must be allowed at worker tier, got {decision:?}",
        variant_name(&request),
    );
}

/// Assert `request` is denied, returning the denial for further assertions.
fn assert_denied(request: FrontendRequest) -> boss_protocol::WorkerTierDenial {
    let decision = worker_verb_decision(&request);
    let denial = decision
        .denial()
        .unwrap_or_else(|| panic!("{} must be denied at worker tier", variant_name(&request)))
        .clone();
    assert_eq!(denial.verb, variant_name(&request));
    denial
}

// ── The verbs live worker prompts instruct ───────────────────────────────────
//
// If any of these regress to denied, a whole worker kind stops working. They
// are listed one per prompt site rather than folded into a loop so a failure
// names the broken worker kind directly.

#[test]
fn triage_sanctioned_direct_create_stays_allowed() {
    // `boss task create --automation` (automation_triage.rs prompt). The
    // design keeps this create direct — it is already provenance-checked —
    // and mediates only the outcome declaration.
    assert_allowed(FrontendRequest::CreateAutomationTask {
        automation_id: "auto_1".into(),
        name: "Fix the flake".into(),
        description: None,
        target_files: vec![],
        target_symbols: vec![],
    });
}

#[test]
fn conflict_worker_telemetry_verbs_stay_allowed() {
    // `boss engine conflicts record-producer` — the worker preamble's
    // merge-conflict telemetry section instructs this by name.
    assert_allowed(FrontendRequest::RecordProducerSideConflict {
        execution_id: "exec_1".into(),
        head_branch: "boss/exec_1".into(),
        base_branch: "main".into(),
        conflicted_files: vec!["app.rs".into()],
        deterministic_resolvers: Default::default(),
    });
    // `boss engine conflicts mark-failed` (runner.rs conflict prompt).
    assert_allowed(FrontendRequest::MarkConflictResolutionFailed {
        attempt_id: "cr_1".into(),
        reason: "unresolvable".into(),
        evidence: None,
    });
}

#[test]
fn ci_remediation_worker_marks_stay_allowed() {
    // Every `boss engine ci …` verb the CI worker prompt instructs.
    assert_allowed(FrontendRequest::ClassifyCiRemediation {
        queue_ci_evidence: None,
        attempt_id: "ci_1".into(),
        triage_class: "tractable".into(),
    });
    assert_allowed(FrontendRequest::MarkCiRemediationFailed {
        queue_ci_evidence: None,
        attempt_id: "ci_1".into(),
        reason: "unfixable".into(),
    });
    assert_allowed(FrontendRequest::MarkCiRemediationNoop {
        attempt_id: "ci_1".into(),
        observed_sha: Some("abc123".into()),
        reason: Some("already-green".into()),
    });
    assert_allowed(FrontendRequest::MarkCiRemediationRetriggered {
        attempt_id: "ci_1".into(),
        new_id: "build_2".into(),
    });
    assert_allowed(FrontendRequest::MarkCiRemediationSucceededViaRebase {
        attempt_id: "ci_1".into(),
    });
}

#[test]
fn design_worker_design_doc_pointer_stays_allowed() {
    // `boss project set-design-doc` — named in the design's worker-tier
    // verb policy as a sanctioned telemetry verb for design workers.
    assert_allowed(FrontendRequest::SetProjectDesignDoc {
        input: boss_protocol::SetProjectDesignDocInput {
            project_id: "proj_1".into(),
            unset: false,
            design_doc_branch: None,
            design_doc_path: Some("docs/designs/thing.md".into()),
            design_doc_repo_remote_url: None,
        },
    });
    assert_allowed(FrontendRequest::ResolveProjectDesignDoc {
        project_id: "proj_1".into(),
    });
}

#[test]
fn investigation_worker_task_doc_pointer_stays_allowed() {
    // `boss task set-doc` — task-level analogue of set-design-doc when
    // the detector misses. Independent of kind.
    assert_allowed(FrontendRequest::SetTaskDocPointer {
        input: boss_protocol::SetTaskDocPointerInput {
            task_id: "task_1".into(),
            unset: false,
            doc_branch: None,
            doc_path: Some("docs/investigations/thing.md".into()),
            doc_repo_remote_url: None,
        },
    });
}

#[test]
fn product_design_doc_browsing_stays_allowed() {
    // The Designs-tab reads. Read-only against the product's own repo,
    // and equivalent to a `gh api` call the worker can already make from
    // its shell — so gating them would buy no isolation.
    assert_allowed(FrontendRequest::ListProductDesignDocs {
        product_id: "prod_1".into(),
        refresh: false,
    });
    assert_allowed(FrontendRequest::GetProductDesignDoc {
        repo_remote_url: "git@github.com:brianduff/flunge.git".into(),
        path: "docs/design-docs/thing.md".into(),
        git_ref: "b95bd654ec91f84f70f62127ef8d53317bd52ebb".into(),
    });
}

#[test]
fn answer_agent_reply_stays_allowed() {
    // `boss comment reply`. The handler resolves comment and run from the
    // caller's own BOSS_RUN_ID, so it cannot target another thread.
    assert_allowed(FrontendRequest::CommentsPostAnswer {
        proposed_edit: None,
        run_id: "exec_1".into(),
        body: "Here is the answer.".into(),
    });
}

#[test]
fn guide_outcome_stays_allowed() {
    assert_allowed(FrontendRequest::CommentsRecordGuideOutcome {
        run_id: "exec_1".into(),
        comment_id: "cmt_1".into(),
        disposition: boss_protocol::GuideCommentDisposition::NoChange,
        body: "Already handled.".into(),
        request_regeneration: false,
    });
}

#[test]
fn proposal_verbs_are_allowed() {
    assert_allowed(FrontendRequest::SubmitProposal {
        run_id: "exec_1".into(),
        kind: ProposalKind::Blocked,
        payload: json!({"reason": "stuck"}),
        idempotency_key: None,
    });
    assert_allowed(FrontendRequest::ListProposals {
        run_id: "exec_1".into(),
        kind: None,
        state: None,
    });
    assert_allowed(FrontendRequest::SubmitProposal {
        run_id: "exec_1".into(),
        kind: ProposalKind::ReviewReport,
        payload: json!({
            "batch_id": "rvb_1",
            "target_sha": "head_1",
            "report": {
                "batch_id": "rvb_1",
                "pr_url": "https://github.com/o/r/pull/1",
                "target_sha": "head_1",
                "phase": "pre_merge",
                "summary": "Clean.",
                "coverage": {"files_inspected": [], "files_omitted": [], "limitations": []},
                "findings": [],
            },
        }),
        idempotency_key: None,
    });
    assert_allowed(FrontendRequest::SubmitProposal {
        run_id: "exec_1".into(),
        kind: ProposalKind::ReviewVerdict,
        payload: json!({"batch_id": "rvb_1", "verdict": {"outcome": "approved"}}),
        idempotency_key: None,
    });
}

#[test]
fn get_worker_context_is_allowed() {
    assert_allowed(FrontendRequest::GetWorkerContext {
        run_id: "exec_1".into(),
    });
}

#[test]
fn get_pr_status_and_get_pr_body_are_allowed() {
    assert_allowed(FrontendRequest::GetPrStatus {
        run_id: "exec_1".into(),
        refresh: false,
    });
    assert_allowed(FrontendRequest::GetPrStatus {
        run_id: "exec_1".into(),
        refresh: true,
    });
    assert_allowed(FrontendRequest::GetPrBody {
        run_id: "exec_1".into(),
    });
    assert_allowed(FrontendRequest::GetPrChecks {
        run_id: "exec_1".into(),
        wait: false,
        timeout_secs: None,
        pushed_head: None,
    });
    assert_allowed(FrontendRequest::GetPrChecks {
        run_id: "exec_1".into(),
        wait: true,
        timeout_secs: Some(30),
        pushed_head: None,
    });
    assert_allowed(FrontendRequest::GetConflictRules {
        run_id: "exec_1".into(),
        refresh: true,
    });
}

#[test]
fn taxonomy_reads_are_allowed() {
    assert_allowed(FrontendRequest::ListProducts);
    assert_allowed(FrontendRequest::GetWorkItem { id: "task_1".into() });
    assert_allowed(FrontendRequest::GetWorkItemByShortId {
        product_id: "prod_1".into(),
        short_id: 42,
    });
    assert_allowed(FrontendRequest::ListExecutions {
        work_item_id: Some("task_1".into()),
        include_revision_chain: false,
    });
    assert_allowed(FrontendRequest::ListRuns {
        execution_id: "exec_1".into(),
    });
}

// ── The mediation invariant ──────────────────────────────────────────────────

#[test]
fn mutating_taxonomy_verbs_are_denied_and_name_a_proposal_verb() {
    // The gap this task closes: `boss task create` from a worker shell used
    // to execute at RpcTier::User, unconditionally allowed.
    let denial = assert_denied(FrontendRequest::CreateTask {
        input: boss_protocol::CreateTaskInput::builder()
            .product_id("prod_1")
            .project_id("proj_1")
            .name("Something")
            .build(),
    });
    assert_eq!(denial.reason, WorkerTierDenialReason::MutatingTaxonomy);
    assert_eq!(denial.use_instead.as_deref(), Some("boss propose followup-task"));
    assert!(
        denial.message.contains("boss propose followup-task"),
        "the message must name the verb to use instead, got: {}",
        denial.message,
    );

    let denial = assert_denied(FrontendRequest::UpdateWorkItem {
        id: "task_1".into(),
        patch: Box::new(WorkItemPatch::default()),
    });
    assert_eq!(denial.reason, WorkerTierDenialReason::MutatingTaxonomy);
    assert_eq!(
        denial.use_instead.as_deref(),
        Some("boss propose (pr-created, effort-escalation, blocked, ...)")
    );

    let denial = assert_denied(FrontendRequest::UpdateWorkItem {
        id: "task_1".into(),
        patch: Box::new(WorkItemPatch {
            pr_url: Some("https://example/pr/1".into()),
            ..WorkItemPatch::default()
        }),
    });
    assert_eq!(denial.use_instead.as_deref(), Some("boss propose pr-created"));

    let denial = assert_denied(FrontendRequest::UpdateWorkItem {
        id: "task_1".into(),
        patch: Box::new(WorkItemPatch {
            effort_level: Some("large".into()),
            ..WorkItemPatch::default()
        }),
    });
    assert_eq!(denial.use_instead.as_deref(), Some("boss propose effort-escalation"));
}

#[test]
fn runtime_half_stays_closed() {
    // The sharpest edge: one worker reading another's transcript.
    let denial = assert_denied(FrontendRequest::TailRunTranscript {
        run_id: "exec_other".into(),
        lines: 100,
    });
    assert_eq!(denial.reason, WorkerTierDenialReason::RuntimeIsolation);

    for request in [
        FrontendRequest::GetDispatchState,
        FrontendRequest::ClearPredecessor {
            work_item_id: "chore_example".into(),
            discard_predecessor_work: true,
        },
        FrontendRequest::GetExecutionLaunchPrompt {
            execution_id: "exec_other".into(),
            launch_id: None,
        },
        FrontendRequest::ListWorkerLiveStates,
        FrontendRequest::ListTmuxWorkerStatuses,
        FrontendRequest::StopRun {
            run_id: "exec_other".into(),
        },
        FrontendRequest::SendInputToWorker {
            run_id: "exec_other".into(),
            text: "hi".into(),
        },
    ] {
        let denial = assert_denied(request);
        assert_eq!(denial.reason, WorkerTierDenialReason::RuntimeIsolation);
    }
}

#[test]
fn coordinator_verbs_stay_closed() {
    for request in [
        FrontendRequest::PlanProject {
            project_id: "proj_1".into(),
            dry_run: false,
            force: false,
            cap: None,
        },
        FrontendRequest::MergeWhenReady {
            confirmed_revisions: vec![],
            work_item_id: "task_1".into(),
            design_plan_consent: None,
        },
        FrontendRequest::RecreateCoordinator {
            force_without_handoff: false,
            expected_spawn_token: "token".into(),
            reason: CoordinatorRecreateReason::OperatorReset,
        },
        FrontendRequest::CoordinatorChat {
            operation: CoordinatorChatOperation::Send {
                active_thread_id: None,
                queue_only: false,
                text: "hi".into(),
                client_message_id: "c1".into(),
                attachments: vec![],
            },
        },
        FrontendRequest::CoordinatorChat {
            operation: CoordinatorChatOperation::Fetch { after_seq: 0 },
        },
        FrontendRequest::CoordinatorThreads {
            operation: CoordinatorThreadsOperation::List {
                product_id: None,
                all_products: false,
                include_closed: false,
                search: None,
            },
        },
        FrontendRequest::CoordinatorThreads {
            operation: CoordinatorThreadsOperation::Close {
                thread_id: "thr_1".into(),
            },
        },
        FrontendRequest::GetCoordinatorHandoff { redeliver: false },
        FrontendRequest::GetCoordinatorHandoff { redeliver: true },
        FrontendRequest::SetCoordinatorHandoff {
            authorization: String::new(),
            body: "- greyarea is down".into(),
            expected_write_id: None,
            mutation: None,
        },
        FrontendRequest::VerifyCoordinatorResetRequest {
            authorization: false,
            request_id: "id".into(),
        },
        FrontendRequest::ListCoordinatorGuidance { product_id: None },
    ] {
        let denial = assert_denied(request);
        assert_eq!(denial.reason, WorkerTierDenialReason::CoordinatorOnly);
    }
}

#[test]
fn every_denial_tells_the_worker_what_to_do_next() {
    // A bare "denied" is the failure mode this whole project exists to kill:
    // the worker on the other end has to decide what to do next, and prose
    // it cannot act on sends it back to guessing.
    for request in [
        FrontendRequest::CreateTask {
            input: boss_protocol::CreateTaskInput::builder()
                .product_id("prod_1")
                .project_id("proj_1")
                .name("x")
                .build(),
        },
        FrontendRequest::DeleteWorkItem { id: "task_1".into() },
        FrontendRequest::GetDispatchState,
        FrontendRequest::ListHosts,
        FrontendRequest::TrunkStatus,
    ] {
        let verb = variant_name(&request);
        let denial = assert_denied(request);
        assert!(
            denial.message.contains(&verb),
            "denial must name the refused verb, got: {}",
            denial.message,
        );
        let actionable = denial.use_instead.is_some() || denial.message.contains("boss propose blocked");
        assert!(
            actionable,
            "{verb}'s denial must either redirect or point at the blocked escape hatch, got: {}",
            denial.message,
        );
    }
}

// ── Verb naming ──────────────────────────────────────────────────────────────

#[test]
fn variant_name_recovers_the_rust_variant_from_the_wire_tag() {
    // Tricky cases: consecutive capitals (`CiRemediation`), an embedded
    // acronym serde splits oddly (`GitHubAuthStart` → `git_hub_auth_start`),
    // and a short-id suffix.
    assert_eq!(variant_name(&FrontendRequest::ListProducts), "ListProducts");
    assert_eq!(variant_name(&FrontendRequest::GitHubAuthStart), "GitHubAuthStart");
    assert_eq!(
        variant_name(&FrontendRequest::MarkCiRemediationNoop {
            attempt_id: "ci_1".into(),
            observed_sha: Some("abc".into()),
            reason: Some("already-green".into()),
        }),
        "MarkCiRemediationNoop",
    );
    assert_eq!(
        variant_name(&FrontendRequest::GetWorkItemByShortId {
            product_id: "prod_1".into(),
            short_id: 42,
        }),
        "GetWorkItemByShortId",
    );
}

// ── Sanitization ─────────────────────────────────────────────────────────────

/// Every non-null value a forbidden key holds anywhere in the serialized
/// event, nesting included, as `(key, rendered value)` pairs.
///
/// Presence of the key is not itself a leak: [`WorkRun::transcript_path`] is
/// a plain `Option<String>` with no `skip_serializing_if`, so a sanitized row
/// still serializes `"transcript_path": null`. What must never survive is a
/// *value* — so that is what this looks for.
fn forbidden_values(event: &FrontendEvent) -> Vec<(String, String)> {
    fn walk(value: &serde_json::Value, out: &mut Vec<(String, String)>) {
        match value {
            serde_json::Value::Object(map) => {
                for (key, child) in map {
                    if SANITIZED_EXECUTION_FIELDS.contains(&key.as_str()) && !child.is_null() {
                        out.push((key.clone(), child.to_string()));
                    }
                    walk(child, out);
                }
            }
            serde_json::Value::Array(items) => items.iter().for_each(|item| walk(item, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(&serde_json::to_value(event).expect("event must serialize"), &mut out);
    out
}

fn assert_nothing_leaked(event: &FrontendEvent) {
    let leaked = forbidden_values(event);
    assert!(
        leaked.is_empty(),
        "sanitized event still carries runtime-half values {leaked:?}; extend `sanitize.rs` to strip them",
    );
}

#[test]
fn run_transcript_and_artifacts_paths_are_stripped() {
    let before = FrontendEvent::RunResult { run: run() };
    // Guard the guard: the fixture must actually carry both paths, or this
    // test would pass against a sanitizer that does nothing.
    let mut before_keys = forbidden_values(&before)
        .into_iter()
        .map(|(key, _)| key)
        .collect::<Vec<_>>();
    before_keys.sort();
    assert_eq!(before_keys, vec!["artifacts_path", "transcript_path"]);

    let after = sanitize_event_for_worker(before);
    assert_nothing_leaked(&after);
    let FrontendEvent::RunResult { run } = after else {
        panic!("sanitizing must not change the variant");
    };
    assert!(run.transcript_path.is_none());
    assert!(run.artifacts_path.is_none());
    // Everything else survives — a sanitizer that blanked the row would
    // satisfy the forbidden-key assertion while making the read useless.
    assert_eq!(run.id, "run_1");
    assert_eq!(run.execution_id, "exec_1");
    assert_eq!(run.status, "active");
}

#[test]
fn every_run_carrying_event_is_sanitized() {
    for event in [
        FrontendEvent::RunResult { run: run() },
        FrontendEvent::RunCreated { run: run() },
        FrontendEvent::RunsList {
            execution_id: "exec_1".into(),
            runs: vec![run(), run()],
        },
    ] {
        let mut expected = serde_json::to_value(&event).unwrap();
        if let Some(runs) = expected.get_mut("runs") {
            for run in runs.as_array_mut().unwrap() {
                run["transcript_path"] = serde_json::Value::Null;
                run["artifacts_path"] = serde_json::Value::Null;
            }
        } else {
            expected["run"]["transcript_path"] = serde_json::Value::Null;
            expected["run"]["artifacts_path"] = serde_json::Value::Null;
        }
        let after = sanitize_event_for_worker(event);
        assert_nothing_leaked(&after);
        assert_eq!(serde_json::to_value(after).unwrap(), expected);
    }
}

#[test]
fn execution_rows_carry_no_runtime_half_fields() {
    // `remote_pid` / `shell_pid` are DB columns `mappers.rs` does not map, and
    // `host_id` is stripped by `sanitize_execution` (see
    // `execution_host_id_is_stripped_for_workers`). A row that carries none
    // of them must pass through the sanitizer untouched; adding another
    // runtime-half field to the struct fails this test until `sanitize.rs`
    // strips it.
    for event in [
        FrontendEvent::ExecutionResult { execution: execution() },
        FrontendEvent::ExecutionsList {
            work_item_id: Some("chore_1".into()),
            executions: vec![execution()],
        },
        FrontendEvent::ExecutionCreated { execution: execution() },
        FrontendEvent::ExecutionRequested { execution: execution() },
        FrontendEvent::ExecutionCancelled { execution: execution() },
        FrontendEvent::RunReaped {
            run_id: "run_1".into(),
            execution: execution(),
        },
        FrontendEvent::PrReviewTriggered {
            execution: execution(),
            work_item_id: "chore_1".into(),
            pr_url: "https://github.com/o/r/pull/1".into(),
            batch_id: Some("batch_1".into()),
            batch_generation: Some(4),
            batch_execution_ids: vec!["exec_1".into(), "exec_2".into()],
            already_active: true,
        },
    ] {
        let before = serde_json::to_value(&event).unwrap();
        let after = sanitize_event_for_worker(event);
        assert_nothing_leaked(&after);
        assert_eq!(serde_json::to_value(after).unwrap(), before);
    }
}

#[test]
fn execution_experiments_are_stripped_for_workers() {
    let mut with_experiments = execution();
    *with_experiments.experiments = boss_protocol::ExecutionExperiments {
        arms: Some(std::collections::BTreeMap::from([(
            "terse_worker_output".into(),
            "treatment".into(),
        )])),
        launch: Some(boss_protocol::ExperimentLaunch {
            launch_id: 7,
            applications: std::collections::BTreeMap::from([(
                "terse_worker_output".into(),
                boss_protocol::ExperimentApplication {
                    applied: true,
                    reason: None,
                    channel: None,
                },
            )]),
        }),
        family: None,
    };

    for event in [
        FrontendEvent::ExecutionResult {
            execution: with_experiments.clone(),
        },
        FrontendEvent::ExecutionsList {
            work_item_id: Some("chore_1".into()),
            executions: vec![with_experiments],
        },
    ] {
        let after = sanitize_event_for_worker(event);
        match after {
            FrontendEvent::ExecutionResult { execution } => {
                assert_eq!(*execution.experiments, boss_protocol::ExecutionExperiments::default());
            }
            FrontendEvent::ExecutionsList { executions, .. } => {
                assert_eq!(
                    *executions[0].experiments,
                    boss_protocol::ExecutionExperiments::default()
                );
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }
}

#[test]
fn execution_host_id_is_stripped_for_workers() {
    let mut placed = execution();
    placed.host_id = Some("zakalwe".into());
    // Guard the guard: the fixture must actually carry the host, or this
    // test would pass against a sanitizer that does nothing.
    let before = FrontendEvent::ExecutionsList {
        work_item_id: Some("chore_1".into()),
        executions: vec![placed.clone()],
    };
    assert_eq!(
        forbidden_values(&before)
            .into_iter()
            .map(|(key, _)| key)
            .collect::<Vec<_>>(),
        vec!["host_id"],
    );

    for event in [
        FrontendEvent::ExecutionResult {
            execution: placed.clone(),
        },
        before,
    ] {
        let after = sanitize_event_for_worker(event);
        assert_nothing_leaked(&after);
    }

    // The rest of the row survives: only the runtime half is closed.
    let mut waiting = placed;
    waiting.dispatch_wait_reason = Some("pool_exhausted".into());
    waiting.last_error = Some("workspace lease failed".into());
    let FrontendEvent::ExecutionResult { execution } =
        sanitize_event_for_worker(FrontendEvent::ExecutionResult { execution: waiting })
    else {
        panic!("sanitizing must not change the variant");
    };
    assert_eq!(execution.host_id, None);
    assert_eq!(execution.dispatch_wait_reason.as_deref(), Some("pool_exhausted"));
    assert_eq!(execution.last_error.as_deref(), Some("workspace lease failed"));
}

fn worker_context_bundle() -> WorkerContextBundle {
    WorkerContextBundle {
        task: Task::builder()
            .id("task_1")
            .product_id("prod_1")
            .created_at("1700000000")
            .description("Do a thing")
            .kind(TaskKind::Task)
            .name("A task")
            .status(TaskStatus::Todo)
            .updated_at("1700000000")
            .build(),
        project: None,
        product: Product::builder()
            .id("prod_1")
            .created_at("1700000000")
            .description("A product")
            .name("Widgets")
            .slug("widgets")
            .status("active")
            .updated_at("1700000000")
            .build(),
        sibling_tasks: vec![],
        own_dependencies: WorkItemDependencyDetail {
            work_item_id: "task_1".into(),
            dependents: vec![],
            prerequisites: vec![],
        },
        attention_groups: vec![],
        proposals: vec![],
    }
}

/// `boss context`'s bundle carries no `WorkExecution`/`WorkRun` rows, so it
/// has nothing to strip — but it still has to be a deliberate, named
/// pass-through in the event declaration (a
/// compile error otherwise), and this pins that it stays leak-free even so.
#[test]
fn worker_context_result_carries_no_runtime_half_fields() {
    let event = FrontendEvent::WorkerContextResult {
        bundle: Box::new(worker_context_bundle()),
    };
    assert_nothing_leaked(&sanitize_event_for_worker(event));
}

/// Capture replies are `#[worker(passthrough)]`. They still must not grow
/// host, endpoint, or credential keys on the serialized wire.
#[test]
fn capture_events_carry_no_fleet_identity() {
    fn keys(event: &FrontendEvent) -> Vec<String> {
        fn walk(value: &serde_json::Value, out: &mut Vec<String>) {
            match value {
                serde_json::Value::Object(map) => {
                    for (key, child) in map {
                        out.push(key.clone());
                        walk(child, out);
                    }
                }
                serde_json::Value::Array(items) => items.iter().for_each(|item| walk(item, out)),
                _ => {}
            }
        }
        let mut out = Vec::new();
        walk(&serde_json::to_value(event).unwrap(), &mut out);
        out
    }
    let events = [
        FrontendEvent::CaptureJob {
            job: boss_protocol::CaptureJobView::builder()
                .cleanup_verified(true)
                .cursor(1)
                .fallback_eligible(false)
                .request_id("aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee")
                .state(boss_protocol::CaptureJobState::Succeeded)
                .build(),
        },
        FrontendEvent::CaptureRefused {
            refusal: boss_protocol::CaptureRefusal::builder()
                .code(boss_protocol::CaptureRefusalCode::RemoteUnavailable)
                .fallback_eligible(true)
                .message("no eligible capture host before the queue deadline")
                .request_id("aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee")
                .build(),
        },
        FrontendEvent::CaptureLocalFallbackAuthorized {
            authorization: boss_protocol::CaptureLocalFallbackAuthorization::builder()
                .after_unavailable("aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee")
                .request_id("bbbbbbbb-cccc-4ddd-8eee-ffffffffffff")
                .runner_requirement(boss_protocol::CAPTURE_LOCAL_RUNNER_REQUIREMENT)
                .warning(boss_protocol::CAPTURE_LOCAL_FALLBACK_WARNING)
                .build(),
        },
    ];
    for event in events {
        let sanitized = sanitize_event_for_worker(event);
        assert_nothing_leaked(&sanitized);
        let found = keys(&sanitized);
        for forbidden in [
            "host",
            "host_id",
            "endpoint",
            "credential",
            "certificate",
            "private_key",
        ] {
            assert!(
                !found.iter().any(|key| key == forbidden),
                "capture event leaked {forbidden}"
            );
        }
    }
}

/// `boss ci log` is reachable by workers (the handler confines it to their own
/// PR); retrying CI stays coordinator-only.
#[test]
fn workers_may_read_ci_logs_but_not_retry_ci_jobs() {
    assert_allowed(FrontendRequest::ReadCiJobLog {
        run_id: Some("exec_1".into()),
        pr: "1".into(),
        job: None,
    });
    assert_allowed(FrontendRequest::CancelCapture {
        run_id: "e".into(),
        request_id: "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee".into(),
    });
    assert_allowed(FrontendRequest::CaptureStatus {
        run_id: "e".into(),
        request_id: "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee".into(),
    });
    assert_allowed(FrontendRequest::CaptureSubmit {
        run_id: "e".into(),
        request_id: "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee".into(),
        repository: "spinyfin/mono".into(),
        commit_sha: "a".repeat(40),
        source: boss_protocol::CaptureSourceKind::Remote,
        plan_json: "{}".into(),
        selected_states: vec![],
        required_render_profile: None,
        wait_timeout_ms: 60_000,
        build_timeout_ms: None,
        capture_timeout_ms: None,
        output_dir: "captures".into(),
        local_after_unavailable: None,
        tree_digest: None,
        upload_id: None,
    });
    assert_allowed(FrontendRequest::CaptureUploadSourceChunk {
        run_id: "e".into(),
        request_id: "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee".into(),
        upload_id: "up".into(),
        offset: 0,
        data_base64: String::new(),
        manifest_json: None,
        eof: true,
    });
    assert_allowed(FrontendRequest::CaptureWatch {
        run_id: "e".into(),
        request_id: "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee".into(),
        cursor: 0,
        timeout_ms: 1_000,
    });
    assert_allowed(FrontendRequest::DownloadCaptureResultChunk {
        run_id: "e".into(),
        request_id: "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee".into(),
        artifact: "board.png".into(),
        offset: 0,
        max_bytes: 256 * 1024,
    });
    assert_denied(FrontendRequest::RetryCiJob {
        pr: "o/r#1".into(),
        job: String::new(),
        reason: "flaky".into(),
    });
}

/// `boss pr status` / `boss pr body` carry no `WorkExecution`/`WorkRun`
/// rows either — same reasoning as `worker_context_result_carries_no_runtime_half_fields`.
#[test]
fn pr_status_and_pr_body_results_carry_no_runtime_half_fields() {
    let status_event = FrontendEvent::PrStatusResult {
        status: boss_protocol::PrStatusView::builder()
            .pr_url("https://github.com/o/r/pull/1")
            .mergeable("mergeable")
            .build(),
    };
    assert_nothing_leaked(&sanitize_event_for_worker(status_event));

    let body_event = FrontendEvent::PrBodyResult {
        body: boss_protocol::PrBodyView::builder()
            .pr_url("https://github.com/o/r/pull/1")
            .body("## Summary\n...")
            .build(),
    };
    assert_nothing_leaked(&sanitize_event_for_worker(body_event));

    let checks_event = FrontendEvent::PrChecksResult {
        checks: boss_protocol::PrChecksView::builder()
            .outcome(boss_protocol::PrChecksOutcome::Pass)
            .pr_url("https://github.com/o/r/pull/1")
            .head_sha("abc")
            .build(),
    };
    assert_nothing_leaked(&sanitize_event_for_worker(checks_event));
}

#[test]
fn unrelated_events_pass_through_untouched() {
    for event in [
        FrontendEvent::ProductsList { products: vec![] },
        FrontendEvent::ShutdownAccepted,
        FrontendEvent::WorkRuntimePatch {
            product_id: "prod_1".into(),
            items: vec![],
            absent: vec!["task_1".into()],
        },
        // TopicEvent remains pass-through, including its own host vocabulary;
        // execution/run redaction must not turn into a recursive JSON scrubber.
        FrontendEvent::TopicEvent {
            topic: "worker.pane".into(),
            revision: 7,
            origin_session_id: "session_1".into(),
            origin_request_id: Some("request_1".into()),
            event: boss_protocol::TopicEventPayload::WorkerPaneCapture {
                run_id: "run_1".into(),
                host_id: "host_1".into(),
                state: boss_protocol::PaneCaptureState::Live,
                text: "pane contents".into(),
                truncated: true,
                observed_unix_ms: Some(100),
                received_unix_ms: 200,
                detail: Some("details".into()),
            },
        },
    ] {
        let before = serde_json::to_value(&event).unwrap();
        let after = sanitize_event_for_worker(event);
        assert_eq!(serde_json::to_value(after).unwrap(), before);
    }
}

fn idea_with_body() -> Idea {
    Idea::builder()
        .id("idea_1")
        .product_id("prod_1")
        .body("# Secret draft\n\nDo not leak this to a worker.")
        .created_at("1700000000")
        .name("Secret")
        .status(IdeaStatus::Draft)
        .updated_at("1700000000")
        .build()
}

/// Idea verbs are coordinator-only, but `GetWorkTree` is an allowed
/// taxonomy read whose payload now includes `ideas`. Sanitization must
/// strip those bodies so the worktree cannot defeat the verb gate.
#[test]
fn work_tree_strips_ideas_for_workers() {
    let product = Product::builder()
        .id("prod_1")
        .created_at("1700000000")
        .description("A product")
        .name("Widgets")
        .slug("widgets")
        .status("active")
        .updated_at("1700000000")
        .build();
    let before = FrontendEvent::WorkTree {
        product: product.clone(),
        attention_items: vec![],
        attention_groups: vec![],
        attention_members: vec![],
        planner_runs: vec![],
        projects: vec![],
        tasks: vec![],
        chores: vec![],
        task_runtimes: vec![],
        dependencies: vec![],
        ideas: vec![idea_with_body()],
        done_sections: vec![],
        dependency_refs: vec![],
        external_dependency_refs: vec![],
    };
    let mut expected = serde_json::to_value(&before).unwrap();
    expected["ideas"] = json!([]);
    let after = sanitize_event_for_worker(before);
    assert_eq!(serde_json::to_value(&after).unwrap(), expected);
    let FrontendEvent::WorkTree {
        ideas,
        product: after_product,
        tasks,
        chores,
        ..
    } = after
    else {
        panic!("sanitizing must not change the variant");
    };
    assert!(ideas.is_empty(), "workers must not receive idea bodies via WorkTree");
    assert_eq!(after_product.id, product.id);
    assert!(tasks.is_empty());
    assert!(chores.is_empty());
}

#[test]
fn work_tree_updates_strip_ideas_for_workers() {
    for base_sequence in [None, Some(1)] {
        let event = FrontendEvent::WorkTreeUpdate {
            update: boss_protocol::work_tree_delta::WorkTreeUpdate {
                product_id: "prod_1".into(),
                sequence: 2,
                base_sequence,
                changes: serde_json::json!({"ideas": [{"body": "private draft"}], "tasks": []}),
            },
        };
        let FrontendEvent::WorkTreeUpdate { update } = sanitize_event_for_worker(event) else {
            panic!("update")
        };
        assert!(!serde_json::to_string(&update).unwrap().contains("private draft"));
        assert_eq!(update.changes["tasks"], serde_json::json!([]));
        if base_sequence.is_none() {
            assert_eq!(update.changes["ideas"], serde_json::json!([]));
        } else {
            assert!(update.changes.get("ideas").is_none());
        }
    }
}

#[test]
fn idea_verbs_stay_closed_and_get_work_tree_stays_allowed() {
    for request in [
        FrontendRequest::CreateIdea {
            input: CreateIdeaInput::builder().product_id("prod_1").name("Draft").build(),
        },
        FrontendRequest::GetIdea { id: "idea_1".into() },
        FrontendRequest::ListIdeas {
            product_id: "prod_1".into(),
            status: None,
        },
        FrontendRequest::UpdateIdea {
            id: "idea_1".into(),
            patch: IdeaPatch::default(),
        },
        FrontendRequest::DeleteIdea { id: "idea_1".into() },
        FrontendRequest::GraduateIdea {
            id: "idea_1".into(),
            target: IdeaGraduationKind::Chore,
            name: None,
            effort_level: None,
            reasoning: None,
        },
    ] {
        let denial = assert_denied(request);
        assert_eq!(denial.reason, WorkerTierDenialReason::CoordinatorOnly);
    }
    assert_allowed(FrontendRequest::GetWorkTree {
        delta: false,
        product_id: "prod_1".into(),
        fetch_seq: None,
        done_sections: None,
    });
}

#[test]
fn answer_proposal_approval_and_dismissal_are_not_worker_actions() {
    assert_denied(FrontendRequest::CommentsApproveEdit {
        entry_id: "cte_example".into(),
        instruction: None,
    });
    assert_denied(FrontendRequest::CommentsDismissEdit {
        entry_id: "cte_example".into(),
    });
}
