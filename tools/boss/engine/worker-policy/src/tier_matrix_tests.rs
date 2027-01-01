//! The per-tier decision matrix: every sanctioned worker write is denied to
//! progression, and the progression allow-set is pinned to an explicit table.

use super::*;
use boss_protocol::{FrontendRequest, ProposalKind, WorkerTierDenialReason};
use serde_json::json;
use std::collections::BTreeSet;

fn req(value: serde_json::Value) -> FrontendRequest {
    serde_json::from_value(value.clone()).unwrap_or_else(|e| panic!("fixture {value} is not a FrontendRequest: {e}"))
}

/// One request per verb progression may call. A new progression Allow must add
/// a row here, so it shows as a diff; the fixtures are the independent expected
/// set, not a copy of the contract.
fn progression_allowed_fixtures() -> Vec<FrontendRequest> {
    vec![
        req(json!({"type": "comments_banner_state", "artifact_kind": "task", "artifact_id": "t"})),
        req(json!({"type": "comments_get", "comment_id": "c"})),
        req(json!({"type": "comments_list", "artifact_kind": "task", "artifact_id": "t"})),
        req(json!({"type": "find_work_items_by_pr", "pr_number": 1})),
        req(json!({"type": "get_attention_group", "id": "a"})),
        req(json!({"type": "get_attention_item", "id": "a"})),
        req(json!({"type": "get_conflict_rules", "run_id": "e"})),
        req(json!({"type": "get_decision", "id": "d"})),
        req(json!({"type": "get_done_history", "query": {"product_id": "p"}})),
        req(json!({"type": "get_engine_version"})),
        req(json!({"type": "get_execution", "id": "e"})),
        req(json!({"type": "get_merge_click_history", "filter": {"work_item_id": "t"}})),
        req(json!({"type": "get_pr_body", "run_id": "e"})),
        req(json!({"type": "get_pr_checks", "run_id": "e"})),
        req(json!({"type": "get_pr_status", "run_id": "e"})),
        req(json!({"type": "get_product_design_doc", "repo_remote_url": "u", "path": "p", "git_ref": "main"})),
        req(json!({"type": "get_run", "id": "r"})),
        req(json!({"type": "get_work_item", "id": "t"})),
        req(json!({"type": "get_work_item_by_short_id", "product_id": "p", "short_id": 1})),
        req(json!({"type": "get_work_repository_urls", "product_id": "p"})),
        req(json!({"type": "get_work_runtime_patch", "product_id": "p", "item_ids": []})),
        req(json!({"type": "get_work_tree", "product_id": "p"})),
        req(json!({"type": "get_worker_context", "run_id": "e"})),
        req(json!({"type": "list_answer_agent_runs", "comment_id": "c"})),
        req(json!({"type": "list_attachments", "run_id": "e"})),
        req(json!({"type": "list_attention_groups", "product_id": "p"})),
        req(json!({"type": "list_attention_items", "execution_id": "e"})),
        req(json!({"type": "list_attention_items_for_work_item", "work_item_id": "t"})),
        req(json!({"type": "list_chores", "product_id": "p"})),
        req(json!({"type": "list_decisions", "product_id": "p"})),
        req(json!({"type": "list_deferred_scope_attentions", "product_id": "p"})),
        req(json!({"type": "list_dependencies", "work_item": "t"})),
        req(json!({"type": "list_dependencies_detailed", "work_item": "t"})),
        req(json!({"type": "list_executions", "work_item_id": null})),
        req(json!({"type": "list_operator_questions", "id": "t"})),
        req(json!({"type": "list_product_design_docs", "product_id": "p"})),
        req(json!({"type": "list_products"})),
        req(json!({"type": "list_projects", "product_id": "p"})),
        req(json!({"type": "list_proposals", "run_id": "e"})),
        req(json!({"type": "list_revisions", "product_id": "p"})),
        req(json!({"type": "list_runs", "execution_id": "e"})),
        req(json!({"type": "list_task_field_audit", "id": "t"})),
        req(json!({"type": "list_tasks", "product_id": "p", "project_id": null})),
        req(json!({"type": "resolve_project_design_doc", "project_id": "p"})),
        req(json!({"type": "submit_proposal", "run_id": "e", "kind": "wait", "payload": {}})),
    ]
}

/// Requests available to workers but not progression, including diagnostic reads.
fn worker_only_fixtures() -> Vec<FrontendRequest> {
    vec![
        FrontendRequest::ListRouteDecisions {
            filter: Default::default(),
        },
        FrontendRequest::GetExecutionRouteDecisions {
            execution_id: "e".into(),
        },
        FrontendRequest::GetRouterState,
        // Not a write: the engine reads the live log of the worker's own PR
        // with its Buildkite access, which progression does not get.
        FrontendRequest::ReadCiJobLog {
            run_id: Some("e".into()),
            pr: "1".into(),
            job: None,
        },
        FrontendRequest::CancelCapture {
            run_id: "e".into(),
            request_id: "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee".into(),
        },
        FrontendRequest::CaptureStatus {
            run_id: "e".into(),
            request_id: "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee".into(),
        },
        FrontendRequest::CaptureSubmit {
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
        },
        FrontendRequest::CaptureUploadSourceChunk {
            run_id: "e".into(),
            request_id: "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee".into(),
            upload_id: "up".into(),
            offset: 0,
            data_base64: String::new(),
            manifest_json: None,
            eof: true,
        },
        FrontendRequest::CaptureWatch {
            run_id: "e".into(),
            request_id: "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee".into(),
            cursor: 0,
            timeout_ms: 1_000,
        },
        FrontendRequest::DownloadCaptureResultChunk {
            run_id: "e".into(),
            request_id: "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee".into(),
            artifact: "board.png".into(),
            offset: 0,
            max_bytes: 256 * 1024,
        },
        FrontendRequest::SubmitAttachment {
            run_id: "e".into(),
            path: "/tmp/x.png".into(),
            caption: None,
        },
        FrontendRequest::ClassifyCiRemediation {
            queue_ci_evidence: None,
            attempt_id: "ci_1".into(),
            triage_class: "tractable".into(),
        },
        FrontendRequest::CommentsPostAnswer {
            run_id: "e".into(),
            body: "answer".into(),
            proposed_edit: None,
        },
        FrontendRequest::CommentsRecordGuideOutcome {
            run_id: "e".into(),
            comment_id: "c".into(),
            disposition: boss_protocol::GuideCommentDisposition::NoChange,
            body: "done".into(),
            request_regeneration: false,
        },
        FrontendRequest::CreateAutomationTask {
            automation_id: "auto_1".into(),
            name: "Fix".into(),
            description: None,
            target_files: vec![],
            target_symbols: vec![],
        },
        FrontendRequest::MarkCiRemediationFailed {
            queue_ci_evidence: None,
            attempt_id: "ci_1".into(),
            reason: "x".into(),
        },
        FrontendRequest::MarkCiRemediationNoop {
            attempt_id: "ci_1".into(),
            observed_sha: None,
            reason: None,
        },
        FrontendRequest::MarkCiRemediationRetriggered {
            attempt_id: "ci_1".into(),
            new_id: "b".into(),
        },
        FrontendRequest::MarkCiRemediationSucceededViaRebase {
            attempt_id: "ci_1".into(),
        },
        FrontendRequest::MarkConflictResolutionFailed {
            attempt_id: "cr_1".into(),
            reason: "x".into(),
            evidence: None,
        },
        FrontendRequest::RecordProducerSideConflict {
            execution_id: "e".into(),
            head_branch: "h".into(),
            base_branch: "main".into(),
            conflicted_files: vec![],
            deterministic_resolvers: Default::default(),
        },
        FrontendRequest::SetProjectDesignDoc {
            input: boss_protocol::SetProjectDesignDocInput {
                project_id: "p".into(),
                unset: false,
                design_doc_branch: None,
                design_doc_path: Some("d.md".into()),
                design_doc_repo_remote_url: None,
            },
        },
        FrontendRequest::SetTaskDocPointer {
            input: boss_protocol::SetTaskDocPointerInput {
                task_id: "t".into(),
                unset: false,
                doc_branch: None,
                doc_path: Some("d.md".into()),
                doc_repo_remote_url: None,
            },
        },
    ]
}

/// Representative denials from every other class, denied to both tiers.
fn denied_for_both_fixtures() -> Vec<FrontendRequest> {
    vec![
        req(json!({"type": "delete_work_item", "id": "t"})),
        req(json!({"type": "get_dispatch_state"})),
        req(json!({"type": "set_dispatch_paused", "paused": true})),
        FrontendRequest::AnswerOperatorQuestion {
            suppress_start: false,
            id: "oq".into(),
            answer: boss_protocol::OperatorAnswer::YesNo { value: true },
        },
        req(json!({"type": "dismiss_operator_question", "id": "oq"})),
        req(json!({"type": "shutdown", "token": "t"})),
        req(json!({"type": "list_hosts"})),
        req(json!({"type": "list_ideas", "product_id": "p"})),
    ]
}

#[test]
fn sanctioned_writes_are_allowed_to_workers_and_denied_to_progression() {
    for request in worker_only_fixtures() {
        let verb = variant_name(&request);
        assert!(verb_decision(RpcTier::Worker, &request).is_allowed(), "{verb} / Worker");
        assert!(
            !verb_decision(RpcTier::Progression, &request).is_allowed(),
            "{verb} / Progression"
        );
    }
}

#[test]
fn progression_allow_set_is_exactly_the_pinned_table() {
    let fixtures = progression_allowed_fixtures();
    let fixture_verbs: BTreeSet<String> = fixtures.iter().map(variant_name).collect();
    assert_eq!(
        fixture_verbs.len(),
        fixtures.len(),
        "progression fixtures must not duplicate a verb"
    );
    for request in &fixtures {
        let verb = variant_name(request);
        assert!(
            verb_decision(RpcTier::Progression, request).is_allowed(),
            "{verb} / Progression"
        );
        // Everything progression may call is a verb the worker tier allows
        // too, so the table can never smuggle in a verb workers lack.
        assert!(verb_decision(RpcTier::Worker, request).is_allowed(), "{verb} / Worker");
    }
}

/// Candidate JSON values tried, in order, for a field the synthesiser has to
/// invent: whichever one the field's type accepts wins.
fn candidate(index: usize) -> Option<serde_json::Value> {
    [json!("x"), json!(0), json!(false), json!([]), json!({})]
        .get(index)
        .cloned()
}

fn upper_camel_to_snake(name: &str) -> String {
    let mut out = String::new();
    for (i, c) in name.chars().enumerate() {
        if c.is_uppercase() {
            if i > 0 {
                out.push('_');
            }
            out.extend(c.to_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

fn object_at<'a>(
    root: &'a mut serde_json::Value,
    path: &[String],
) -> &'a mut serde_json::Map<String, serde_json::Value> {
    let mut node = root;
    for key in path {
        node = node.get_mut(key).expect("path exists");
    }
    node.as_object_mut().expect("path names an object")
}

/// The first backticked token after `expected`, for `unknown variant` errors.
fn first_expected_variant(message: &str) -> Option<String> {
    let rest = &message[message.find("expected")?..];
    Some(rest.split('`').nth(1)?.to_owned())
}

/// Builds a minimal valid request for `variant` from nothing but the serde
/// errors: each missing field is filled with the first candidate its type
/// accepts, descending into nested structs it had to open as `{}`. This keeps
/// the matrix one-row-per-variant without a hand-written payload for each of
/// the request vocabulary's ~220 variants.
/// Starting JSON for a variant: its wire tag, plus a value for each field whose
/// type is a tagged enum the synthesiser cannot guess.
fn seed(variant: &str) -> serde_json::Value {
    let tag = upper_camel_to_snake(variant);
    match variant {
        "AnswerOperatorQuestion" => json!({"type": tag, "answer": {"kind": "yes_no", "value": true}}),
        "GatekeeperBossBug" => json!({"type": tag, "action": {"action": "search"}}),
        "ResolveGatekeeperEvent" => json!({"type": tag, "resolution": {"outcome": "answer"}}),
        "RepairMisfiledItem" => json!({"type": tag, "event_id": "gk", "item_id": "i", "reason": "misfiled"}),
        "TriageFollowupProposal" => json!({"type": tag, "action": {"action": "reject", "reason": "duplicate"}}),
        // `input` is flattened into the request, so its fields sit at the root.
        "CreateAutomation" => json!({
            "type": tag, "product_id": "p", "name": "n", "standing_instruction": "s",
            "trigger": {"kind": "schedule", "cron": "0 0 * * *", "timezone": "UTC"},
        }),
        "EngineResponse" => json!({"type": tag, "response": {"kind": "focus_worker_pane", "result": {"Ok": {}}}}),
        "CoordinatorChat" => json!({"type": tag, "op": "fetch", "after_seq": 0}),
        "CoordinatorThreads" => json!({"type": tag, "op": "list"}),
        "ResearchWorkspace" => json!({"type": tag, "op": "release", "lease_id": "x"}),
        // `[String; 2]` is not among the synthesizer candidates (`[]` is the
        // only array), so a valid pair has to be seeded.
        "SetReviewDrivers" => json!({"type": tag, "drivers": {"drivers": ["claude", "codex"]}}),
        _ => json!({ "type": tag }),
    }
}

fn synthesize(variant: &str) -> Result<FrontendRequest, String> {
    let mut value = seed(variant);
    // Objects the synthesiser can add fields to, innermost last: the root, then
    // each `{}` it opens itself.
    let mut objects: Vec<Vec<String>> = vec![vec![]];
    // The field filled last: where it lives, its name, and the candidate used.
    let mut last: Option<(Vec<String>, String, usize)> = None;
    for _ in 0..400 {
        let error = match serde_json::from_value::<FrontendRequest>(value.clone()) {
            Ok(request) => return Ok(request),
            Err(error) => error.to_string(),
        };
        if let Some(rest) = error.strip_prefix("missing field `") {
            let field = rest.split('`').next().expect("field name").to_owned();
            let path = objects
                .iter()
                .rev()
                .find(|path| !object_at(&mut value, path).contains_key(&field))
                .ok_or_else(|| format!("{variant}: cannot place missing field {field}: {error}"))?
                .clone();
            object_at(&mut value, &path).insert(field.clone(), candidate(0).expect("first candidate"));
            last = Some((path, field, 0));
            continue;
        }
        let (path, field, index) = last
            .clone()
            .ok_or_else(|| format!("{variant}: cannot synthesise a request: {error}"))?;
        let next = if error.starts_with("unknown variant") {
            first_expected_variant(&error).map(serde_json::Value::from)
        } else {
            candidate(index + 1)
        };
        let next = next.ok_or_else(|| format!("{variant}: no candidate fits field {field}: {error}"))?;
        if next == json!({}) {
            let mut inner = path.clone();
            inner.push(field.clone());
            objects.push(inner);
        }
        object_at(&mut value, &path).insert(field.clone(), next);
        last = Some((path, field, index + 1));
    }
    Err(format!("{variant}: synthesis did not converge"))
}

/// Every verb the exhaustive request-contract match names. The match has no
/// wildcard arm, so it lists the whole `FrontendRequest` vocabulary: a new
/// variant fails to compile until classified, and then shows up here.
fn classified_verbs() -> BTreeSet<String> {
    let source = include_str!(env!("BOSS_REQUEST_CONTRACT_RS"));
    let mut names: BTreeSet<_> = boss_protocol::rpc::REQUEST_NAMES
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
    for rest in source.split("R::").skip(1) {
        if let Some(name) = rest
            .split(|c: char| !c.is_alphanumeric())
            .next()
            .filter(|name| name.chars().next().is_some_and(char::is_uppercase))
        {
            names.insert(name.to_owned());
        }
    }
    names
}

/// Independent denial expectations: literal command strings deliberately avoid
/// the contract's redirect enum and command mapping. An empty UpdateWorkItem
/// patch is synthesized by the matrix; payload-specific redirects are pinned
/// separately in tests.rs.
fn taxonomy_denial_fixtures() -> Vec<(&'static str, WorkerTierDenialReason, Option<&'static str>)> {
    use WorkerTierDenialReason::MutatingTaxonomy;
    vec![
        ("CreateTask", MutatingTaxonomy, Some("boss propose followup-task")),
        ("CreateChore", MutatingTaxonomy, Some("boss propose followup-task")),
        (
            "CreateInvestigation",
            MutatingTaxonomy,
            Some("boss propose followup-task"),
        ),
        ("CreateManyTasks", MutatingTaxonomy, Some("boss propose followup-task")),
        ("CreateManyChores", MutatingTaxonomy, Some("boss propose followup-task")),
        ("CreateAttention", MutatingTaxonomy, Some("boss propose attention")),
        ("CreateAttentionItem", MutatingTaxonomy, Some("boss propose attention")),
        (
            "AcceptDeferredScopeAttention",
            MutatingTaxonomy,
            Some("boss propose deferred-scope"),
        ),
        (
            "CreateTaskFromDeferredScopeAttention",
            MutatingTaxonomy,
            Some("boss propose deferred-scope"),
        ),
        (
            "RecordEffortEscalation",
            MutatingTaxonomy,
            Some("boss propose effort-escalation"),
        ),
        (
            "UpdateWorkItem",
            MutatingTaxonomy,
            Some("boss propose (pr-created, effort-escalation, blocked, ...)"),
        ),
        ("AcceptCandidate", MutatingTaxonomy, None),
        ("ActionAttentionGroup", MutatingTaxonomy, None),
        ("AddDependency", MutatingTaxonomy, None),
        ("AnswerAttention", MutatingTaxonomy, None),
        ("CreateProduct", MutatingTaxonomy, None),
        ("CreateProject", MutatingTaxonomy, None),
        ("CreateRevision", MutatingTaxonomy, None),
        ("DeleteWorkItem", MutatingTaxonomy, None),
        ("DismissAttention", MutatingTaxonomy, None),
        ("LinkWorkItemExternalRef", MutatingTaxonomy, None),
        ("ListCriticalPriorityRequests", MutatingTaxonomy, None),
        ("MoveWorkItemOnBoard", MutatingTaxonomy, None),
        ("ParkWorkItem", MutatingTaxonomy, None),
        ("RejectCandidate", MutatingTaxonomy, None),
        ("RemoveDependency", MutatingTaxonomy, None),
        ("ReorderProjectTasks", MutatingTaxonomy, None),
        ("RequestCriticalPriority", MutatingTaxonomy, None),
        ("ResolveCriticalPriorityRequest", MutatingTaxonomy, None),
        ("RestoreCandidate", MutatingTaxonomy, None),
        ("RestoreWorkItem", MutatingTaxonomy, None),
        ("SetProductDefaultDriver", MutatingTaxonomy, None),
        ("SetProductDefaultModel", MutatingTaxonomy, None),
        ("SetProductEditorialRules", MutatingTaxonomy, None),
        ("SetProductExternalTracker", MutatingTaxonomy, None),
        ("SetProductMergeMechanism", MutatingTaxonomy, None),
        ("UnlinkWorkItemExternalRef", MutatingTaxonomy, None),
    ]
}

/// Verbs that require the human even for coordinator sessions (`RpcTier::Coordinator`).
/// Flag and allocation setters are `InteractiveConditional` instead: the
/// engine's connection gate decides them from the peer class and permission
/// switch, so the pure coordinator policy allows them.
fn coordinator_human_only_fixtures() -> Vec<FrontendRequest> {
    vec![
        req(json!({"type": "accept_candidate", "id": "cand_1"})),
        req(json!({"type": "reject_candidate", "id": "cand_1"})),
        req(json!({"type": "restore_candidate", "id": "cand_1"})),
        req(json!({"type": "feature_flag_cleanup", "name": "ci_fix_standard_tier"})),
        req(json!({"type": "fix_non_blocking_review_findings", "work_item_id": "task_1", "verdict_id": "rv_1"})),
        req(json!({"type": "follow_up_non_blocking_review_findings", "work_item_id": "task_1", "verdict_id": "rv_1"})),
        req(json!({"type": "set_bedrock_monthly_budget", "limit_usd": 200})),
        req(json!({"type": "set_open_router_weekly_budget", "limit_usd": 10})),
        req(json!({"type": "set_experiment_state", "name": "ci_fix_standard_tier", "state": "all"})),
        req(json!({
            "type": "set_driver_pacing_override",
            "driver": "claude",
        })),
    ]
}

#[test]
fn every_frontend_request_variant_has_an_explicit_decision_for_both_tiers() {
    let classified = classified_verbs();
    assert!(
        classified.len() > 200,
        "vocabulary scan found only {}",
        classified.len()
    );

    // Expected decisions, spelled out per tier from independently authored
    // fixtures. Workers are allowed exactly the progression fixtures plus the
    // worker-only fixtures; progression is allowed exactly the fixtures.
    // Everything else is denied to both: deny is the default.
    let progression_allowed: BTreeSet<String> = progression_allowed_fixtures().iter().map(variant_name).collect();
    let sanctioned: BTreeSet<String> = worker_only_fixtures().iter().map(variant_name).collect();
    let worker_allowed: BTreeSet<String> = progression_allowed.union(&sanctioned).cloned().collect();
    let human_only_fixtures = coordinator_human_only_fixtures();
    let coordinator_human_only: BTreeSet<String> = human_only_fixtures.iter().map(variant_name).collect();
    assert_eq!(
        coordinator_human_only.len(),
        human_only_fixtures.len(),
        "human-only fixtures must not duplicate a verb"
    );
    for verb in worker_allowed.iter().chain(coordinator_human_only.iter()) {
        assert!(
            classified.contains(verb),
            "{verb} is not a classified FrontendRequest verb"
        );
    }

    let denials = taxonomy_denial_fixtures();
    let denial_verbs: BTreeSet<_> = denials.iter().map(|(verb, _, _)| *verb).collect();
    assert_eq!(denial_verbs.len(), denials.len(), "duplicate denial fixture");
    for verb in &denial_verbs {
        assert!(classified.contains(*verb), "unknown denial fixture: {verb}");
    }
    let mut fixtures = BTreeSet::new();
    let mut unsynthesised = Vec::new();
    for verb in &classified {
        let request = match synthesize(verb) {
            Ok(request) => request,
            Err(error) => {
                unsynthesised.push(error);
                continue;
            }
        };
        assert_eq!(&variant_name(&request), verb, "fixture is for a different verb");
        let worker = verb_decision(RpcTier::Worker, &request);
        let progression = verb_decision(RpcTier::Progression, &request);
        assert_eq!(worker.is_allowed(), worker_allowed.contains(verb), "{verb} / Worker");
        assert_eq!(
            progression.is_allowed(),
            progression_allowed.contains(verb),
            "{verb} / Progression"
        );
        if let Some((_, reason, use_instead)) = denials.iter().find(|(name, _, _)| *name == verb) {
            let denial = worker.denial().expect("taxonomy verb must be denied");
            assert_eq!(&denial.reason, reason, "{verb} / Worker reason");
            assert_eq!(denial.use_instead.as_deref(), *use_instead, "{verb} / Worker redirect");
        } else if let Some(denial) = worker.denial() {
            assert_ne!(
                denial.reason,
                WorkerTierDenialReason::MutatingTaxonomy,
                "{verb} missing taxonomy fixture"
            );
            assert_eq!(denial.use_instead, None, "{verb} unexpected redirect");
        }
        if !progression.is_allowed() {
            let denial = progression.denial().expect("denied");
            assert_eq!(denial.reason, WorkerTierDenialReason::ProgressionScope, "{verb}");
        }
        for tier in [RpcTier::User, RpcTier::AppOrBoss] {
            assert!(verb_decision(tier, &request).is_allowed(), "{verb} / {tier:?}");
        }
        assert!(
            verb_decision(RpcTier::BossOnly, &request).is_allowed(),
            "{verb} / BossOnly privilege gate is unrestricted in verb_decision"
        );
        let coordinator = verb_decision(RpcTier::Coordinator, &request);
        assert_eq!(
            !coordinator.is_allowed(),
            coordinator_human_only.contains(verb),
            "{verb} / Coordinator"
        );
        if let Some(denial) = coordinator.denial() {
            assert_eq!(denial.reason, WorkerTierDenialReason::HumanOnly, "{verb} / Coordinator");
            assert_eq!(
                denial.message, "This action requires the human; coordinator sessions cannot authorize it.",
                "{verb} / Coordinator message"
            );
            assert_eq!(denial.use_instead, None, "{verb} / Coordinator redirect");
        }
        fixtures.insert(verb.clone());
    }
    assert!(unsynthesised.is_empty(), "{}", unsynthesised.join("\n"));
    // One fixture per classified verb, no more and no fewer.
    assert_eq!(fixtures, classified);
}

#[test]
fn other_classes_are_denied_to_both_agent_tiers() {
    for request in denied_for_both_fixtures() {
        let verb = variant_name(&request);
        for tier in [RpcTier::Worker, RpcTier::Progression] {
            assert!(!verb_decision(tier, &request).is_allowed(), "{verb} / {tier:?}");
        }
    }
}

#[test]
fn trusted_tiers_allow_everything_except_human_only_on_coordinator() {
    for tier in [RpcTier::User, RpcTier::AppOrBoss, RpcTier::BossOnly] {
        for request in denied_for_both_fixtures()
            .into_iter()
            .chain(coordinator_human_only_fixtures())
        {
            assert!(verb_decision(tier, &request).is_allowed());
        }
    }
    for request in denied_for_both_fixtures() {
        assert!(verb_decision(RpcTier::Coordinator, &request).is_allowed());
    }
    for request in coordinator_human_only_fixtures() {
        let denial = verb_decision(RpcTier::Coordinator, &request)
            .denial()
            .cloned()
            .expect("coordinator must be denied human-only verb");
        assert_eq!(denial.reason, WorkerTierDenialReason::HumanOnly);
    }
}

#[test]
fn progression_denials_carry_no_worker_guidance() {
    let request = req(json!({"type": "update_work_item", "id": "t", "patch": {}}));
    let verb_denial = verb_decision(RpcTier::Progression, &request).denial().cloned().unwrap();
    assert_eq!(verb_denial.verb, "UpdateWorkItem");
    assert_eq!(verb_denial.reason, WorkerTierDenialReason::ProgressionScope);
    assert_eq!(verb_denial.use_instead, None);
    for denial in [
        verb_denial,
        proposal_kind_decision(RpcTier::Progression, ProposalKind::Wait)
            .denial()
            .cloned()
            .unwrap(),
    ] {
        assert_eq!(denial.reason, WorkerTierDenialReason::ProgressionScope);
        assert!(denial.message.contains("progression sessions"), "{}", denial.message);
        assert!(!denial.message.contains("boss propose blocked"), "{}", denial.message);
        assert!(!denial.message.contains("worker sessions"), "{}", denial.message);
        assert!(!denial.message.contains("coordinator"), "{}", denial.message);
    }
}

#[test]
fn proposal_kinds_split_into_worker_only_shared_and_progression_verbs() {
    // The classification is explicit per kind, so a new kind cannot silently
    // inherit either agent tier's access.
    let shared = [
        ProposalKind::FollowupTask,
        ProposalKind::RunDone,
        ProposalKind::EffortEscalation,
    ];
    for &kind in ProposalKind::ALL {
        let progression = proposal_kind_decision(RpcTier::Progression, kind).is_allowed();
        let worker = proposal_kind_decision(RpcTier::Worker, kind).is_allowed();
        if shared.contains(&kind) {
            assert!(progression && worker, "{kind} is a shared kind");
        } else if kind.is_progression_verb() {
            assert!(progression && !worker, "{kind} is a progression-only verb");
        } else {
            assert!(!progression && worker, "{kind} is a worker-only kind");
        }
    }
    assert_eq!(ProposalKind::PROGRESSION_VERBS.len(), 9);
    for &kind in ProposalKind::PROGRESSION_VERBS {
        let denial = proposal_kind_decision(RpcTier::Worker, kind).denial().cloned().unwrap();
        assert_eq!(denial.verb, format!("SubmitProposal:{kind}"));
        assert_eq!(denial.reason, WorkerTierDenialReason::MutatingTaxonomy);
    }
    // The worker-only kinds named by the design stay closed to progression.
    for kind in [
        ProposalKind::PrCreated,
        ProposalKind::ReviewGuide,
        ProposalKind::ReviewReport,
        ProposalKind::ReviewVerdict,
        ProposalKind::FindingDisposition,
        ProposalKind::FindingDecision,
        ProposalKind::MergeIntentReview,
    ] {
        assert!(
            !proposal_kind_decision(RpcTier::Progression, kind).is_allowed(),
            "{kind}"
        );
    }
}
