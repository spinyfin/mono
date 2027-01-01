use super::*;
use crate::{
    CoordinatorChatOperation, CreateChoreInput, CreateInvestigationInput, CreateProjectInput, CreateTaskInput,
    ProposalKind, WorkItemPatch,
};

#[test]
fn candidate_owner_decisions_refuse_agent_tiers_and_reject_unknown_reasons() {
    for request in [
        FrontendRequest::AcceptCandidate {
            id: "cand_one".into(),
            no_project: false,
            project_id: None,
        },
        FrontendRequest::RejectCandidate {
            id: "cand_one".into(),
            reason: None,
        },
        FrontendRequest::RestoreCandidate { id: "cand_one".into() },
    ] {
        let contract = request_contract(&request);
        assert_eq!(contract.worker, WorkerAccess::Taxonomy);
        assert_eq!(contract.coordinator, CoordinatorAccess::HumanOnly);
        assert_eq!(contract.progression, ProgressionAccess::Deny);
    }
    let rejected: Result<FrontendRequest, _> = serde_json::from_value(serde_json::json!({
        "type": "reject_candidate", "id": "cand_one", "reason": "not_a_reason"
    }));
    assert!(rejected.is_err());
    let request: FrontendRequest = serde_json::from_value(serde_json::json!({
        "type": "reject_candidate", "id": "cand_one"
    }))
    .unwrap();
    assert!(matches!(request, FrontendRequest::RejectCandidate { reason: None, .. }));
}

fn placeholder_outcome(decision: impl Into<String>) -> crate::GatekeeperOutcome {
    crate::GatekeeperOutcome {
        situation: "A worker requested help.".into(),
        decision: decision.into(),
        reason: "The recorded evidence supports this resolution.".into(),
        actions: vec!["Applied the resolution.".into()],
    }
}

#[test]
fn gatekeeper_requests_are_coordinator_only_and_writes_are_not_replayed() {
    let reads = [
        FrontendRequest::GetGatekeeperDigest {
            product_id: None,
            work_item_id: None,
            limit: None,
        },
        FrontendRequest::GetGatekeeperEvent {
            event_id: "gk_one".into(),
        },
        FrontendRequest::GetGatekeeperPrFile {
            event_id: "gk_one".into(),
            page: None,
            path: None,
        },
    ];
    let writes = [
        FrontendRequest::WriteGatekeeperNotes {
            input: crate::WriteGatekeeperNotesInput {
                event_id: "gk_one".into(),
                spawn_token: "secret".into(),
                body: "notes".into(),
                session: false,
            },
        },
        FrontendRequest::ResolveGatekeeperEvent {
            event_id: "gk_one".into(),
            outcome: placeholder_outcome("repair"),
            resolution: crate::GatekeeperResolution::ReBrief {
                description: "updated".into(),
            },
        },
        FrontendRequest::AddGatekeeperHumanGate {
            event_id: "gk_one".into(),
            work_item_id: "task_one".into(),
            name: "Sign the vendor contract".into(),
            brief: "A person signs it.".into(),
        },
        FrontendRequest::TriageFollowupProposal {
            event_id: "gk_one".into(),
            member_id: "atn_one".into(),
            action: crate::GatekeeperFollowupAction::Reject {
                reason: "already done".into(),
            },
        },
    ];
    for request in reads.iter().chain(writes.iter()) {
        assert_eq!(
            worker_progression(request),
            (WorkerAccess::Coordinator, ProgressionAccess::Deny)
        );
    }
    for request in reads {
        assert_eq!(
            replay_admission(&request),
            (ReplayContract::Always, AdmissionLane::Bulk)
        );
    }
    for request in writes {
        assert_eq!(
            replay_admission(&request),
            (ReplayContract::Never, AdmissionLane::Ordered)
        );
    }
}

#[test]
fn gatekeeper_note_wire_fields_stay_flat_and_default_to_event_scope() {
    for session in [None, Some(false), Some(true)] {
        let mut wire = serde_json::json!({
            "type": "write_gatekeeper_notes",
            "event_id": "gk_one",
            "spawn_token": "secret",
            "body": "notes",
        });
        if let Some(session) = session {
            wire["session"] = session.into();
        }
        let request: FrontendRequest = serde_json::from_value(wire.clone()).unwrap();
        let FrontendRequest::WriteGatekeeperNotes { input } = &request else {
            panic!("expected note request");
        };
        assert_eq!(input.session, session.unwrap_or(false));
        wire["session"] = session.unwrap_or(false).into();
        assert_eq!(serde_json::to_value(request).unwrap(), wire);
    }
}

fn replay_admission(request: &FrontendRequest) -> (ReplayContract, AdmissionLane) {
    let contract = request_contract(request);
    (contract.replay, contract.admission)
}

fn worker_progression(request: &FrontendRequest) -> (WorkerAccess, ProgressionAccess) {
    let contract = request_contract(request);
    (contract.worker, contract.progression)
}

#[test]
fn cross_item_execution_diagnostics_are_replayable_coordinator_reads() {
    let request = FrontendRequest::QueryExecutions {
        query: crate::ExecutionQuery::default(),
    };
    assert_eq!(
        replay_admission(&request),
        (ReplayContract::Always, AdmissionLane::Bulk)
    );
    assert_eq!(
        worker_progression(&request),
        (WorkerAccess::Coordinator, ProgressionAccess::Deny)
    );
    let wire = serde_json::to_value(&request).unwrap();
    assert_eq!(wire["type"], "query_executions");
    let restored: FrontendRequest = serde_json::from_value(wire).unwrap();
    assert!(matches!(restored, FrontendRequest::QueryExecutions { .. }));
}

fn task(force: bool) -> FrontendRequest {
    crate::rpc::CreateTask {
        input: CreateTaskInput::builder()
            .product_id("prod_1")
            .project_id("proj_1")
            .name("a task")
            .force_duplicate(force)
            .build(),
    }
    .into()
}

fn chore(force: bool) -> FrontendRequest {
    crate::rpc::CreateChore {
        input: CreateChoreInput::builder()
            .product_id("prod_1")
            .name("a chore")
            .force_duplicate(force)
            .build(),
    }
    .into()
}

fn investigation(force: bool) -> FrontendRequest {
    crate::rpc::CreateInvestigation {
        input: CreateInvestigationInput::builder()
            .product_id("prod_1")
            .name("an investigation")
            .force_duplicate(force)
            .build(),
    }
    .into()
}

/// The live lane's membership is an audit: each handler reads only local
/// process state, local SQL, or the local cube socket. Changing it requires
/// changing this list as well as the list in `request_contract`.
fn audited_live_requests() -> Vec<FrontendRequest> {
    use FrontendRequest as R;
    vec![
        R::GetEngineHealth,
        R::GetEnginePoolConfig,
        R::GetEngineVersion,
        R::ListHostedPaneStatuses,
        R::ListTmuxWorkerStatuses,
        R::ListWorkerLiveStates,
        R::MetricsListLive,
        R::MetricsShowLive { name: "n".into() },
        R::ProbeStatus { probe_id: "p".into() },
        R::WorkerPoolSummary,
        R::WorkspacePoolSummary,
    ]
}

#[test]
fn live_lane_is_exactly_the_audited_local_only_set() {
    let audited: std::collections::BTreeSet<_> = audited_live_requests()
        .iter()
        .map(|request| format!("{request:?}").split([' ', '{']).next().unwrap().to_owned())
        .collect();
    let classified: std::collections::BTreeSet<_> = live_variants().map(|name| name.to_string()).collect();
    assert_eq!(classified, audited);
    for request in audited_live_requests() {
        assert_eq!(
            replay_admission(&request),
            (ReplayContract::Always, AdmissionLane::Live),
            "{request:?}"
        );
    }
    // Non-audited reads and writes must not land on Live. Covering bulk,
    // ordered, and payload-dependent arms catches a stray Live assignment
    // outside the `live_read` arms.
    for request in [
        FrontendRequest::TrunkStatus,
        FrontendRequest::GitHubAuthStatus,
        FrontendRequest::ListCoordinatorGuidance { product_id: None },
        FrontendRequest::ListProducts,
        FrontendRequest::GetSettings,
        FrontendRequest::GetPrStatus {
            run_id: "run".into(),
            refresh: false,
        },
        FrontendRequest::GetPrStatus {
            run_id: "run".into(),
            refresh: true,
        },
        FrontendRequest::GetPrChecks {
            run_id: "run".into(),
            wait: false,
            timeout_secs: None,
            pushed_head: None,
        },
        FrontendRequest::GetPrChecks {
            run_id: "run".into(),
            wait: true,
            timeout_secs: Some(60),
            pushed_head: None,
        },
        FrontendRequest::GetCoordinatorHandoff { redeliver: false },
        FrontendRequest::SetDispatchPaused {
            paused: true,
            reason: None,
            scope: None,
        },
        FrontendRequest::Shutdown { token: "t".into() },
        task(false),
    ] {
        assert_ne!(request_contract(&request).admission, AdmissionLane::Live, "{request:?}");
    }
}

#[test]
fn reads_are_replayable_and_use_the_bulk_lane() {
    for request in [
        FrontendRequest::ListProducts,
        FrontendRequest::TrunkStatus,
        FrontendRequest::GitHubAuthStatus,
        FrontendRequest::ListOperatorQuestions { id: "task".into() },
        FrontendRequest::ListProposals {
            run_id: "run".into(),
            kind: None,
            state: None,
        },
    ] {
        assert_eq!(
            replay_admission(&request),
            (ReplayContract::Always, AdmissionLane::Bulk),
            "{request:?}"
        );
    }
}

#[test]
fn setters_and_keyed_writes_are_replayable_but_ordered() {
    let proposal = FrontendRequest::SubmitProposal {
        run_id: "exec_1".into(),
        kind: ProposalKind::RunDone,
        payload: serde_json::json!({}),
        idempotency_key: None,
    };
    let setter = FrontendRequest::SetDispatchPaused {
        paused: true,
        reason: None,
        scope: None,
    };
    for request in [proposal, setter] {
        assert_eq!(
            replay_admission(&request),
            (ReplayContract::Always, AdmissionLane::Ordered),
            "{request:?}"
        );
    }
}

#[test]
fn handoff_redelivery_is_not_replayable() {
    let handoff = |redeliver| FrontendRequest::GetCoordinatorHandoff { redeliver };
    assert_eq!(
        replay_admission(&handoff(false)),
        (ReplayContract::Always, AdmissionLane::Bulk)
    );
    assert_eq!(
        replay_admission(&handoff(true)),
        (ReplayContract::Never, AdmissionLane::Bulk)
    );
    assert_eq!(
        replay_admission(&FrontendRequest::VerifyCoordinatorResetRequest {
            authorization: false,
            request_id: "id".into(),
        }),
        (ReplayContract::Always, AdmissionLane::Bulk)
    );
    assert_eq!(
        worker_progression(&FrontendRequest::VerifyCoordinatorResetRequest {
            authorization: false,
            request_id: "id".into(),
        }),
        (WorkerAccess::Coordinator, ProgressionAccess::Deny)
    );
    for redeliver in [false, true] {
        assert_eq!(
            worker_progression(&handoff(redeliver)),
            (WorkerAccess::Coordinator, ProgressionAccess::Deny),
            "redeliver={redeliver}"
        );
    }
}

#[test]
fn coordinator_chat_fetch_is_a_read_and_mutating_ops_are_not_replayable() {
    for operation in [
        CoordinatorChatOperation::ListThreads {
            product_id: None,
            include_closed: false,
            search: None,
        },
        CoordinatorChatOperation::Fetch { after_seq: 0 },
        CoordinatorChatOperation::FetchHistory {
            thread_id: None,
            before_cursor: None,
            product_id: None,
            limit: 50,
        },
    ] {
        let fetch = FrontendRequest::CoordinatorChat { operation };
        assert_eq!(replay_admission(&fetch), (ReplayContract::Always, AdmissionLane::Bulk));
        assert_eq!(
            worker_progression(&fetch),
            (WorkerAccess::Coordinator, ProgressionAccess::Deny)
        );
    }
    for operation in [
        CoordinatorChatOperation::Send {
            active_thread_id: None,
            queue_only: false,
            text: "hi".into(),
            client_message_id: "c1".into(),
            attachments: vec![],
        },
        CoordinatorChatOperation::CloseThread {
            thread_id: "thr_a".into(),
        },
        CoordinatorChatOperation::ReopenThread {
            thread_id: "thr_a".into(),
        },
        CoordinatorChatOperation::MarkThreadSeen {
            thread_id: None,
            seen_ts_ms: 10,
        },
        CoordinatorChatOperation::Cancel,
        CoordinatorChatOperation::AnswerPermission {
            request_id: "0".into(),
            option_id: "allow-once".into(),
        },
    ] {
        let request = FrontendRequest::CoordinatorChat { operation };
        assert_eq!(
            replay_admission(&request),
            (ReplayContract::Never, AdmissionLane::Ordered),
            "{request:?}"
        );
        assert_eq!(
            worker_progression(&request),
            (WorkerAccess::Coordinator, ProgressionAccess::Deny),
            "{request:?}"
        );
    }
}

#[test]
fn coordinator_threads_reads_are_bulk_replayable_and_writes_are_ordered_unreplayable() {
    for operation in [
        CoordinatorThreadsOperation::List {
            product_id: None,
            all_products: false,
            include_closed: false,
            search: None,
        },
        CoordinatorThreadsOperation::Show {
            selector: "thr_a".into(),
            limit: None,
        },
    ] {
        let request = FrontendRequest::CoordinatorThreads { operation };
        assert_eq!(
            replay_admission(&request),
            (ReplayContract::Always, AdmissionLane::Bulk),
            "{request:?}"
        );
        assert_eq!(
            worker_progression(&request),
            (WorkerAccess::Coordinator, ProgressionAccess::Deny),
            "{request:?}"
        );
        assert_eq!(request_contract(&request).coordinator, CoordinatorAccess::Allow);
    }
    for operation in [
        CoordinatorThreadsOperation::Tag {
            thread_id: Some("thr_a".into()),
            new_title: None,
            product_id: None,
            turn: Some("current".into()),
            link: None,
        },
        CoordinatorThreadsOperation::Untag {
            thread_id: "thr_a".into(),
            turn: Some("current".into()),
            link: None,
        },
        CoordinatorThreadsOperation::Rename {
            thread_id: "thr_a".into(),
            title: "Renamed".into(),
            status_line: None,
        },
        CoordinatorThreadsOperation::Close {
            thread_id: "thr_a".into(),
        },
        CoordinatorThreadsOperation::Reopen {
            thread_id: "thr_a".into(),
        },
    ] {
        let request = FrontendRequest::CoordinatorThreads { operation };
        assert_eq!(
            replay_admission(&request),
            (ReplayContract::Never, AdmissionLane::Ordered),
            "{request:?}"
        );
        assert_eq!(
            worker_progression(&request),
            (WorkerAccess::Coordinator, ProgressionAccess::Deny),
            "{request:?}"
        );
        assert_eq!(request_contract(&request).coordinator, CoordinatorAccess::Allow);
    }
}

#[test]
fn pr_status_refresh_leaves_the_bulk_lane_but_stays_replayable() {
    let status = |refresh| FrontendRequest::GetPrStatus {
        run_id: "run".into(),
        refresh,
    };
    assert_eq!(
        replay_admission(&status(false)),
        (ReplayContract::Always, AdmissionLane::Bulk)
    );
    assert_eq!(
        replay_admission(&status(true)),
        (ReplayContract::Always, AdmissionLane::Ordered)
    );
    for refresh in [false, true] {
        assert_eq!(
            worker_progression(&status(refresh)),
            (WorkerAccess::Allow, ProgressionAccess::Allow),
            "refresh={refresh}"
        );
    }
}

#[test]
fn pr_checks_wait_leaves_the_bulk_lane_but_stays_replayable() {
    let checks = |wait, timeout_secs| FrontendRequest::GetPrChecks {
        run_id: "run".into(),
        wait,
        timeout_secs,
        pushed_head: None,
    };
    assert_eq!(
        replay_admission(&checks(false, None)),
        (ReplayContract::Always, AdmissionLane::Bulk)
    );
    assert_eq!(
        replay_admission(&checks(true, None)),
        (ReplayContract::Always, AdmissionLane::Ordered)
    );
    assert_eq!(
        replay_admission(&checks(false, Some(30))),
        (ReplayContract::Always, AdmissionLane::Ordered)
    );
    for wait in [false, true] {
        assert_eq!(
            worker_progression(&checks(wait, None)),
            (WorkerAccess::Allow, ProgressionAccess::Allow),
            "wait={wait}"
        );
    }
}

#[test]
fn guarded_creates_depend_on_force_duplicate() {
    for build in [task, chore, investigation] {
        assert_eq!(
            replay_admission(&build(false)),
            (ReplayContract::DuplicateGuarded, AdmissionLane::Ordered)
        );
        assert_eq!(
            replay_admission(&build(true)),
            (ReplayContract::Never, AdmissionLane::Ordered)
        );
        for force in [false, true] {
            assert_eq!(
                worker_progression(&build(force)),
                (
                    WorkerAccess::Redirect(WorkerRedirect::FollowupTask),
                    ProgressionAccess::Deny
                ),
            );
        }
    }
}

#[test]
fn unguarded_writes_are_never_replayed_and_stay_ordered() {
    let project = FrontendRequest::CreateProject {
        input: CreateProjectInput::builder().product_id("prod_1").name("p").build(),
    };
    for request in [project, FrontendRequest::Shutdown { token: "t".into() }] {
        assert_eq!(
            replay_admission(&request),
            (ReplayContract::Never, AdmissionLane::Ordered),
            "{request:?}"
        );
    }
}

#[test]
fn non_read_lane_requests_that_are_not_writes_keep_their_lane() {
    // Read-shaped requests that run on the ordered lane or are bulk but not
    // replayable: classified by what they do, not by their name.
    assert_eq!(
        replay_admission(&FrontendRequest::ListCriticalPriorityRequests),
        (ReplayContract::Always, AdmissionLane::Ordered)
    );
    assert_eq!(
        replay_admission(&FrontendRequest::EvaluateDispatchAdmission {
            work_item_id: "p".into()
        }),
        (ReplayContract::Never, AdmissionLane::Bulk)
    );
}

#[test]
fn worker_allow_does_not_imply_progression_allow() {
    assert_eq!(
        worker_progression(&FrontendRequest::ListProducts),
        (WorkerAccess::Allow, ProgressionAccess::Allow)
    );
    assert_eq!(
        worker_progression(&FrontendRequest::GetEngineVersion),
        (WorkerAccess::Allow, ProgressionAccess::Allow)
    );
    assert_eq!(
        worker_progression(&FrontendRequest::GetEngineHealth),
        (WorkerAccess::Runtime, ProgressionAccess::Deny)
    );
    assert_eq!(
        worker_progression(&FrontendRequest::CreateAutomationTask {
            automation_id: "auto_1".into(),
            name: "Fix".into(),
            description: None,
            target_files: vec![],
            target_symbols: vec![],
        }),
        (WorkerAccess::Allow, ProgressionAccess::Deny)
    );
}

#[test]
fn update_work_item_redirect_follows_the_patch() {
    let request = |patch: WorkItemPatch| -> FrontendRequest {
        crate::rpc::UpdateWorkItem {
            id: "task_1".into(),
            patch: Box::new(patch),
        }
        .into()
    };
    assert_eq!(
        request_contract(&request(WorkItemPatch::default())).worker,
        WorkerAccess::Redirect(WorkerRedirect::General)
    );
    assert_eq!(
        request_contract(&request(WorkItemPatch {
            pr_url: Some("https://example/pr/1".into()),
            ..WorkItemPatch::default()
        }))
        .worker,
        WorkerAccess::Redirect(WorkerRedirect::PrCreated)
    );
    assert_eq!(
        request_contract(&request(WorkItemPatch {
            effort_level: Some("large".into()),
            ..WorkItemPatch::default()
        }))
        .worker,
        WorkerAccess::Redirect(WorkerRedirect::EffortEscalation)
    );
    assert_eq!(
        worker_progression(&request(WorkItemPatch::default())),
        (WorkerAccess::Redirect(WorkerRedirect::General), ProgressionAccess::Deny)
    );
}

#[test]
fn liveness_recheck_is_replayable_but_ordered_and_runtime_only() {
    let request = FrontendRequest::RecheckWorkerLiveness { run_id: "run".into() };
    assert_eq!(
        replay_admission(&request),
        (ReplayContract::Always, AdmissionLane::Ordered)
    );
    assert_eq!(
        worker_progression(&request),
        (WorkerAccess::Runtime, ProgressionAccess::Deny)
    );
}

#[test]
fn execution_launch_prompt_is_a_runtime_only_bulk_read() {
    let request = FrontendRequest::GetExecutionLaunchPrompt {
        execution_id: "exec_1".into(),
        launch_id: None,
    };
    assert_eq!(
        replay_admission(&request),
        (ReplayContract::Always, AdmissionLane::Bulk)
    );
    assert_eq!(
        worker_progression(&request),
        (WorkerAccess::Runtime, ProgressionAccess::Deny)
    );
}

#[test]
fn proposal_actions_are_ordered_replayable_and_denied_to_agents() {
    for request in [
        FrontendRequest::CommentsApproveEdit {
            entry_id: "answer".into(),
            instruction: Some("Edited instruction".into()),
        },
        FrontendRequest::CommentsDismissEdit {
            entry_id: "answer".into(),
        },
    ] {
        assert_eq!(
            worker_progression(&request),
            (WorkerAccess::Coordinator, ProgressionAccess::Deny)
        );
        assert_eq!(
            replay_admission(&request),
            (ReplayContract::Always, AdmissionLane::Ordered)
        );
        let encoded = serde_json::to_value(&request).unwrap();
        let decoded: FrontendRequest = serde_json::from_value(encoded.clone()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), encoded);
    }
}

fn capture_submit() -> FrontendRequest {
    FrontendRequest::CaptureSubmit {
        run_id: "exec_1".into(),
        request_id: "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee".into(),
        repository: "spinyfin/mono".into(),
        commit_sha: "a".repeat(40),
        source: crate::CaptureSourceKind::Remote,
        plan_json: "{}".into(),
        selected_states: vec![],
        required_render_profile: None,
        wait_timeout_ms: 60_000,
        build_timeout_ms: None,
        capture_timeout_ms: None,
        output_dir: ".boss-captures/after".into(),
        local_after_unavailable: None,
        tree_digest: None,
        upload_id: None,
    }
}

#[test]
fn capture_requests_are_worker_only_with_documented_replay() {
    for request in [
        capture_submit(),
        FrontendRequest::CaptureWatch {
            run_id: "exec_1".into(),
            request_id: "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee".into(),
            cursor: 0,
            timeout_ms: 1_000,
        },
        FrontendRequest::CancelCapture {
            run_id: "exec_1".into(),
            request_id: "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee".into(),
        },
        FrontendRequest::CaptureUploadSourceChunk {
            run_id: "exec_1".into(),
            request_id: "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee".into(),
            upload_id: "up_1".into(),
            offset: 0,
            data_base64: String::new(),
            manifest_json: None,
            eof: true,
        },
    ] {
        assert_eq!(
            worker_progression(&request),
            (WorkerAccess::Allow, ProgressionAccess::Deny)
        );
        assert_eq!(
            replay_admission(&request),
            (ReplayContract::Always, AdmissionLane::Ordered)
        );
    }
    for request in [
        FrontendRequest::CaptureStatus {
            run_id: "exec_1".into(),
            request_id: "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee".into(),
        },
        FrontendRequest::DownloadCaptureResultChunk {
            run_id: "exec_1".into(),
            request_id: "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee".into(),
            artifact: "board.png".into(),
            offset: 0,
            max_bytes: 256 * 1024,
        },
    ] {
        assert_eq!(
            worker_progression(&request),
            (WorkerAccess::Allow, ProgressionAccess::Deny)
        );
        assert_eq!(
            replay_admission(&request),
            (ReplayContract::Always, AdmissionLane::Bulk)
        );
    }
}

// Compare the per-variant contract snapshot, including payload branches,
// ignoring arm order, whitespace and comments. Adding a request or changing
// its contract requires updating CONTRACT_SNAPSHOT.
#[test]
fn per_variant_contract_matches_snapshot() {
    fn compact(source: &str) -> String {
        source
            .lines()
            .map(|line| line.split("//").next().unwrap())
            .flat_map(str::chars)
            .filter(|c| !c.is_whitespace() && *c != ',')
            .collect()
    }
    let source = include_str!("request_contract.rs");
    let table = source.split("    crate::rpc::rpc_contract! { request;").nth(1).unwrap();
    let table = table.split("\n    }\n}").next().unwrap();
    let rows: Vec<_> = table.split("\n        R::").skip(1).collect();
    let names: Vec<_> = rows
        .iter()
        .map(|row| row.split([' ', '{', '(']).next().unwrap())
        .collect();
    assert!(!names.is_empty());
    for pair in names.windows(2) {
        assert!(pair[0] < pair[1], "contract arms must be unique and sorted: {pair:?}");
    }
    let mut actual: Vec<_> = rows
        .iter()
        .map(|row| compact(row.trim().trim_end_matches(',')))
        .collect();
    // The generated arms come from the declarations rather than a second
    // hand-maintained request inventory. Keep the original contract snapshot.
    actual.extend(
        crate::rpc::CONTRACT_ROWS
            .iter()
            .map(|row| compact(row).strip_prefix("R::").unwrap().to_owned()),
    );
    let mut expected = CONTRACT_SNAPSHOT
        .split("\nR::")
        .skip(1)
        .map(|row| compact(row.trim().trim_end_matches(',')))
        .collect::<Vec<_>>();
    actual.sort();
    expected.sort();
    assert_eq!(actual.len(), expected.len(), "request variant inventory changed");
    for (actual, expected) in actual.iter().zip(&expected) {
        assert_eq!(actual, expected, "per-variant replay/admission/access contract changed");
    }
}

const CONTRACT_SNAPSHOT: &str = r#"
R::AbandonCiRemediation { .. } => ordered_replayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::AbandonConflictResolution { .. } => ordered_replayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::AcceptCandidate { .. } => ordered_replayable_human_only(WorkerAccess::Taxonomy, ProgressionAccess::Deny),
R::AcceptDeferredScopeAttention { .. } => ordered_unreplayable(
            WorkerAccess::Redirect(WorkerRedirect::DeferredScope),
            ProgressionAccess::Deny,
        ),
R::ActionAttentionGroup { .. } => ordered_unreplayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny),
R::AddDependency { .. } => ordered_replayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny),
R::AddGatekeeperHumanGate { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::AddHost { .. } => ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::AddHostTag { .. } => ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::AnswerAttention { .. } => ordered_unreplayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny),
R::AnswerOperatorQuestion { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::AuditProductEffort { .. } => bulk_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::CancelCapture { .. } => ordered_replayable(WorkerAccess::Allow, ProgressionAccess::Deny),
R::CancelExecution { .. } => ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::CaptureStatus { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Deny),
R::CaptureSubmit { .. } => ordered_replayable(WorkerAccess::Allow, ProgressionAccess::Deny),
R::CaptureUploadSourceChunk { .. } => ordered_replayable(WorkerAccess::Allow, ProgressionAccess::Deny),
R::CaptureWatch { .. } => ordered_replayable(WorkerAccess::Allow, ProgressionAccess::Deny),
R::ClassifyCiRemediation { .. } => ordered_unreplayable(WorkerAccess::Allow, ProgressionAccess::Deny),
R::ClearPredecessor { .. } => ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::CommentsApproveEdit { .. } => ordered_replayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::CommentsBannerState { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
R::CommentsCreate { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::CommentsDismiss { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::CommentsDismissEdit { .. } => ordered_replayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::CommentsGet { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
R::CommentsList { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
R::CommentsPostAnswer { .. } => ordered_unreplayable(WorkerAccess::Allow, ProgressionAccess::Deny),
R::CommentsPostFollowup { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::CommentsRecordGuideOutcome { .. } => ordered_unreplayable(WorkerAccess::Allow, ProgressionAccess::Deny),
R::CommentsResolve { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::CommentsReviseDoc { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::CommentsSetIntent { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::CommentsSetStatus { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::CommentsUpdateAnchor { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::CoordinatorChat { operation } => match operation {
            CoordinatorChatOperation::Fetch { .. } | CoordinatorChatOperation::FetchHistory { .. } | CoordinatorChatOperation::ListThreads { .. } => {
                bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny)
            }
            CoordinatorChatOperation::Send { .. }
            | CoordinatorChatOperation::Cancel
            | CoordinatorChatOperation::SetCleared { .. }
            | CoordinatorChatOperation::WithdrawMessage { .. }
            | CoordinatorChatOperation::AnswerPermission { .. }
            | CoordinatorChatOperation::CloseThread { .. }
            | CoordinatorChatOperation::ReopenThread { .. }
            | CoordinatorChatOperation::MarkThreadSeen { .. } => {
                ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny)
            }
        },
R::CoordinatorThreads { operation } => match operation {
            CoordinatorThreadsOperation::List { .. } | CoordinatorThreadsOperation::Show { .. } => {
                bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny)
            }
            CoordinatorThreadsOperation::Tag { .. }
            | CoordinatorThreadsOperation::Untag { .. }
            | CoordinatorThreadsOperation::Rename { .. }
            | CoordinatorThreadsOperation::Close { .. }
            | CoordinatorThreadsOperation::Reopen { .. } => {
                ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny)
            }
        },
R::CreateAttention { .. } => ordered_unreplayable(
            WorkerAccess::Redirect(WorkerRedirect::Attention),
            ProgressionAccess::Deny,
        ),
R::CreateAttentionItem { .. } => ordered_unreplayable(
            WorkerAccess::Redirect(WorkerRedirect::Attention),
            ProgressionAccess::Deny,
        ),
R::CreateAutomation { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::CreateAutomationTask { .. } => ordered_unreplayable(WorkerAccess::Allow, ProgressionAccess::Deny),
R::CreateChore { input } => guarded_create(
            input.force_duplicate,
            WorkerAccess::Redirect(WorkerRedirect::FollowupTask),
            ProgressionAccess::Deny,
        ),
R::CreateDecision { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::CreateExecution { .. } => ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::CreateIdea { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::CreateInvestigation { input } => guarded_create(
            input.force_duplicate,
            WorkerAccess::Redirect(WorkerRedirect::FollowupTask),
            ProgressionAccess::Deny,
        ),
R::CreateManyChores { .. } => ordered_unreplayable(
            WorkerAccess::Redirect(WorkerRedirect::FollowupTask),
            ProgressionAccess::Deny,
        ),
R::CreateManyTasks { .. } => ordered_unreplayable(
            WorkerAccess::Redirect(WorkerRedirect::FollowupTask),
            ProgressionAccess::Deny,
        ),
R::CreateProduct { .. } => ordered_unreplayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny),
R::CreateProject { .. } => ordered_unreplayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny),
R::CreateRevision { .. } => ordered_unreplayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny),
R::CreateRun { .. } => ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::CreateTask { input } => guarded_create(
            input.force_duplicate,
            WorkerAccess::Redirect(WorkerRedirect::FollowupTask),
            ProgressionAccess::Deny,
        ),
R::CreateTaskFromDeferredScopeAttention { .. } => ordered_unreplayable(
            WorkerAccess::Redirect(WorkerRedirect::DeferredScope),
            ProgressionAccess::Deny,
        ),
R::DebugLiveStatusPipeline => bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::DeleteAutomation { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::DeleteIdea { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::DeleteWorkItem { .. } => ordered_unreplayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny),
R::DisableAutomation { .. } => ordered_replayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::DismissAttention { .. } => ordered_unreplayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny),
R::DismissOperatorQuestion { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::DownloadCaptureResultChunk { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Deny),
R::EnableAutomation { .. } => ordered_replayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::EngineResponse { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::EvaluateDispatchAdmission { .. } => bulk_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::EvaluateEditorialRules { .. } => bulk_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::ExecutionTranscript { .. } => bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::FeatureFlagCleanup { .. } => ordered_unreplayable_human_only(WorkerAccess::Runtime, ProgressionAccess::Deny)
R::FindWorkItemsByPr { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
R::FixNonBlockingReviewFindings { .. } => {
            ordered_unreplayable_human_only(WorkerAccess::Coordinator, ProgressionAccess::Deny)
        }
R::FocusWorkerPane { .. } => ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::FollowUpNonBlockingReviewFindings { .. } => {
            ordered_unreplayable_human_only(WorkerAccess::Coordinator, ProgressionAccess::Deny)
        }
R::GatekeeperBossBug { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::GenerateReviewGuide { .. } => ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::GetActivityFeed { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::GetAttentionGroup { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
R::GetAttentionItem { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
R::GetAttentionReport { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::GetAutomation { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::GetAutomationOpenTaskCount { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::GetAutomationState => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::GetCiBudget { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::GetCiRemediation { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::GetCodexSolPercentage => bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::GetConditions => bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::GetConflictHotspots { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::GetConflictResolution { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::GetConflictRules { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
R::GetCoordinatorConversation(_) => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::GetCoordinatorHandoff { redeliver } => RequestContract::new(
            if *redeliver {
                ReplayContract::Never
            } else {
                ReplayContract::Always
            },
            AdmissionLane::Bulk,
            WorkerAccess::Coordinator,
            ProgressionAccess::Deny,
            CoordinatorAccess::Allow,
        ),
R::GetCostWindowReport { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::GetDecision { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
R::GetDispatchConcurrency => bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::GetDispatchFocus => bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::GetDoneHistory { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
R::GetDispatchState => bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::GetDriverQuotaUsage { .. } => bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::GetDriverTrafficSplit => bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::GetEngineHealth => live_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::GetEnginePoolConfig => live_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::GetEngineVersion => live_read(WorkerAccess::Allow, ProgressionAccess::Allow),
R::GetExecution { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
R::GetExecutionLaunchPrompt { .. } => bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::GetExecutionRouteDecisions { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Deny),
R::GetExperimentOutcomes { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::GetFindingDispositionReport { filter } => {
            if filter.work_item_id.is_some() {
                bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow)
            } else {
                bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny)
            }
        }
R::GetGatekeeperDigest { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::GetGatekeeperEvent { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::GetGatekeeperPrFile { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::GetHost { .. } => bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::GetIdea { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::GetMergeClickHistory { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
R::GetNonBlockingReviewFindings { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::GetOffsiteBackup => bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::GetPrBody { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
R::GetPrChecks {
            wait, timeout_secs, ..
        } => RequestContract::new(
            ReplayContract::Always,
            if *wait || timeout_secs.is_some() {
                AdmissionLane::Ordered
            } else {
                AdmissionLane::Bulk
            },
            WorkerAccess::Allow,
            ProgressionAccess::Allow,
            CoordinatorAccess::Allow,
        ),
R::GetPrDiff { .. } => {
    bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny)
},
R::GetPrFileContents { .. } => {
    bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny)
},
R::GetPrStatus { refresh, .. } => RequestContract::new(
            ReplayContract::Always,
            if *refresh {
                AdmissionLane::Ordered
            } else {
                AdmissionLane::Bulk
            },
            WorkerAccess::Allow,
            ProgressionAccess::Allow,
            CoordinatorAccess::Allow,
        ),
R::GetProductDesignDoc { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
R::GetQuotaCalibration { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::GetReviewDrivers => bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::GetReviewGuideContent { .. } => bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::GetReviewGuideSummary { .. } => bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::GetReviewYieldReport(_) => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::GetRouterState => bulk_read(WorkerAccess::Allow, ProgressionAccess::Deny),
R::GetRun { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
R::GetRunHistory(_) => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::GetSelectedProduct => bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::GetSettings => bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::GetSolComparisonReport { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::GetStuckReport { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::GetTaskRuntime { .. } => bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::GetTokenUsageRows(_) => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::GetTokenUsageSeries(_) => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::GetTokenUsageStageBreakdown(_) => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::GetTopCostConsumers { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::GetWorkItem { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
R::GetWorkItemByShortId { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
R::GetWorkItemCostReport { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::GetWorkItemHistory { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::GetWorkRepositoryUrls { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
R::GetWorkRuntimePatch { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
R::GetWorkTree { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
R::GetWorkerContext { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
R::GitHubAuthCancel => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::GitHubAuthDisconnect => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::GitHubAuthStart => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::GitHubAuthStatus => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::GraduateIdea { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::GrantCiFixAttempt(_) => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::HoldRun { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::InterruptWorkerPane { .. } => ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::KickPrReconcilers => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::LinkWorkItemExternalRef { .. } => ordered_unreplayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny),
R::ListAnswerAgentRuns { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
R::ListAttachments { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
R::ListAttachmentsForWorkItem { .. } => bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::ListAttentionGroups { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
R::ListAttentionItems { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
R::ListAttentionItemsForWorkItem { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
R::ListAttentionMerges { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::ListAutomationDedupSuppressions { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::ListAutomationRuns { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::ListAutomationTasks { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::ListAutomations { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::ListCandidates { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::ListChores { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
R::ListCiRemediations { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::ListConflictResolutions { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::ListCoordinatorGuidance { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::ListCriticalPriorityRequests => ordered_replayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny),
R::ListDecisions { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
R::ListDeferredScopeAttentions { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
R::ListDependencies { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
R::ListDependenciesDetailed { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
R::ListEditorialActions { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::ListEngineAttempts { .. } => bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::ListExecutions { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
R::ListFeatureFlags => bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::ListHostedPaneStatuses => live_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::ListHosts => bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::ListIdeas { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::ListLiveStatusDisabledSlots => bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::ListOperatorQuestions { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
R::ListPlannerRuns { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::ListProductDesignDocs { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
R::ListProducts => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
R::ListProjects { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
R::ListProposals { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
R::ListRevisions { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
R::ListRouteDecisions { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Deny),
R::ListRuns { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
R::ListTaskFieldAudit { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
R::ListTasks { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Allow),
R::ListTmuxWorkerStatuses => live_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::ListWorkerLiveStates => live_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::MarkCiRemediationFailed { .. } => ordered_unreplayable(WorkerAccess::Allow, ProgressionAccess::Deny),
R::MarkCiRemediationNoop { .. } => ordered_unreplayable(WorkerAccess::Allow, ProgressionAccess::Deny),
R::MarkCiRemediationRetriggered { .. } => ordered_unreplayable(WorkerAccess::Allow, ProgressionAccess::Deny),
R::MarkCiRemediationSucceededViaRebase { .. } => {
            ordered_replayable(WorkerAccess::Allow, ProgressionAccess::Deny)
        }
R::MarkConflictResolutionFailed { .. } => ordered_unreplayable(WorkerAccess::Allow, ProgressionAccess::Deny),
R::MergeWhenReady { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::MetricsListLive => live_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::MetricsReset { .. } => ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::MetricsShowLive { .. } => live_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::MoveWorkItemOnBoard { .. } => ordered_unreplayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny),
R::OpenDocument { .. } => ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::OpenLiveWorkspaceTerminal { .. } => ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::OpenReviewTerminal { .. } => ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::ParkWorkItem { .. } => ordered_unreplayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny),
R::PlanProject { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::PreviewDriverTrafficLevel { .. } => bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::ProbeRun { .. } => ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::ProbeStatus { .. } => live_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::QueryExecutions { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::ReadCiJobLog { .. } => bulk_read(WorkerAccess::Allow, ProgressionAccess::Deny),
R::ReapRun { .. } => ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::RecheckPrChecks { .. } | R::RecheckWorkerLiveness { .. } => {
    ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny)
}
R::RecordEffortEscalation { .. } => ordered_unreplayable(
            WorkerAccess::Redirect(WorkerRedirect::EffortEscalation),
            ProgressionAccess::Deny,
        ),
R::RecordProducerSideConflict { .. } => ordered_unreplayable(WorkerAccess::Allow, ProgressionAccess::Deny),
R::RecreateCoordinator { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::RegisterAppSession => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::RegisterCapabilities { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::RejectCandidate { .. } => ordered_unreplayable_human_only(WorkerAccess::Taxonomy, ProgressionAccess::Deny),
R::ReleaseHoldRun { .. } => ordered_replayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::ReleaseProject { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::ReleaseReviewTerminal { .. } => ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::RemoveDependency { .. } => ordered_unreplayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny),
R::RemoveHost { .. } => ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::RemoveHostTag { .. } => ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::ReorderProjectTasks { .. } => ordered_unreplayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny),
R::RepairMisfiledItem { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::ReportCoordinatorDraftState { .. } => {
            ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny)
        }
R::ReportSelectedProduct { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::RequestCriticalPriority { .. } => ordered_unreplayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny),
R::RequestExecution { .. } => ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::RequestWorkerPaneAttach { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::ResearchWorkspace { .. } => ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::ResolveCriticalPriorityRequest { .. } => {
            ordered_unreplayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny)
        }
R::ResolveExecutionLabels { .. } => bulk_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::ResolveGatekeeperEvent { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::ResolveProjectDesignDoc { .. } => bulk_unreplayable(WorkerAccess::Allow, ProgressionAccess::Allow),
R::RestoreCandidate { .. } => ordered_unreplayable_human_only(WorkerAccess::Taxonomy, ProgressionAccess::Deny),
R::RestoreWorkItem { .. } => ordered_replayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny),
R::RetirePane { .. } => ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::RetryCiJob { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::RetryCiRemediation { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::RetryConflictResolution { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::RetryReviewGuide { .. } => ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::RevealWorkItem { .. } => ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::RevokeDecision { .. } => ordered_replayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::RunAutomation { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::SendInputToWorker { .. } => ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::SetAutomationPaused { .. } => ordered_replayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::SetBedrockMaxWorkers { .. } => ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny)
    .with_coordinator(CoordinatorAccess::InteractiveConditional),
R::SetBedrockMonthlyBudget { .. } => {
    ordered_replayable_human_only(WorkerAccess::Runtime, ProgressionAccess::Deny)
}
R::SetCiBudget { .. } => ordered_replayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::SetCodexSolPercentage { .. } => ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny)
    .with_coordinator(CoordinatorAccess::InteractiveConditional),
R::SetCoordinatorHandoff { .. } => ordered_replayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::SetDispatchConcurrency { .. } => ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::SetDispatchPaused { .. } => ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::SetDriverPacingOverride { .. } => {
    ordered_replayable_human_only(WorkerAccess::Runtime, ProgressionAccess::Deny)
}
R::SetDriverTrafficLevel { .. } => ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny)
    .with_coordinator(CoordinatorAccess::InteractiveConditional),
R::SetDriverTrafficSplit { .. } => ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny)
    .with_coordinator(CoordinatorAccess::InteractiveConditional),
R::SetExperimentState { .. } => ordered_replayable_human_only(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::SetFeatureFlag { .. } => ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny).with_coordinator(CoordinatorAccess::InteractiveConditional),
R::SetHostEnabled { .. } => ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::SetLiveStatusEnabled { .. } => ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::SetOffsiteBackup { .. } => ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::SetOpenRouterErgoMaxWorkers { .. } => ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny)
    .with_coordinator(CoordinatorAccess::InteractiveConditional),
R::SetOpenRouterMaxWorkers { .. } => ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny)
    .with_coordinator(CoordinatorAccess::InteractiveConditional),
R::SetOpenRouterWeeklyBudget { .. } => {
    ordered_replayable_human_only(WorkerAccess::Runtime, ProgressionAccess::Deny)
}
R::SetProductDefaultDriver { .. } => ordered_replayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny),
R::SetProductDefaultModel { .. } => ordered_replayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny),
R::SetProductEditorialRules { .. } => ordered_replayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny),
R::SetProductExternalTracker { .. } => ordered_replayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny),
R::SetProductMergeMechanism { .. } => ordered_replayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny),
R::SetProjectDesignDoc { .. } => ordered_replayable(WorkerAccess::Allow, ProgressionAccess::Deny),
R::SetReviewDrivers { .. } => ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::SetSetting { .. } => ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::SetTaskDocPointer { .. } => ordered_replayable(WorkerAccess::Allow, ProgressionAccess::Deny),
R::Shutdown { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::SpawnCapabilityRestored => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::StartProjectPostmortem { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::StopRun { .. } => ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::SubmitAttachment { .. } => ordered_replayable(WorkerAccess::Allow, ProgressionAccess::Deny),
R::SubmitProposal { .. } => ordered_replayable(WorkerAccess::Allow, ProgressionAccess::Allow),
R::Subscribe { .. } => ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::SupersedeDecision { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::SyncProductExternalTracker { .. } => {
            ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny)
        }
R::TailRunTranscript { .. } => bulk_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::TriageFollowupProposal { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::TriggerPrReview { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::TrunkSetToken { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::TrunkStatus => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::UnlinkWorkItemExternalRef { .. } => ordered_unreplayable(WorkerAccess::Taxonomy, ProgressionAccess::Deny),
R::UnpopulateProject { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::UnsetFeatureFlag { .. } => ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny).with_coordinator(CoordinatorAccess::InteractiveConditional),
R::Unsubscribe { .. } => ordered_unreplayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::UpdateAutomation { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::UpdateDispatchFocus { .. } => ordered_replayable(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::UpdateIdea { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::UpdateWorkItem { patch, .. } => RequestContract::new(
            ReplayContract::Never,
            AdmissionLane::Ordered,
            update_work_item_worker_access(patch),
            ProgressionAccess::Deny,
            CoordinatorAccess::Allow,
        ),
R::VerifyCoordinatorResetRequest { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::WorkerConversation { .. } => bulk_read(WorkerAccess::Coordinator, ProgressionAccess::Deny),
R::WorkerPoolSummary => live_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::WorkspacePoolSummary => live_read(WorkerAccess::Runtime, ProgressionAccess::Deny),
R::WriteGatekeeperNotes { .. } => ordered_unreplayable(WorkerAccess::Coordinator, ProgressionAccess::Deny),
"#;

#[test]
fn conditional_coordinator_policy_covers_flag_and_allocation_mutations() {
    for request in [
        FrontendRequest::SetFeatureFlag {
            name: "background_coordinator".into(),
            enabled: true,
            source: None,
        },
        FrontendRequest::UnsetFeatureFlag {
            name: "background_coordinator".into(),
            source: None,
        },
        FrontendRequest::SetDriverTrafficSplit {
            split: crate::DriverTrafficSplit {
                claude: 25,
                codex: 25,
                grok: 25,
                agy: 25,
                agy_3p: 0,
                kiro: 0,
                bedrock: 0,
                openrouter: 0,
                openrouter_ergo: 0,
            },
        },
        FrontendRequest::SetDriverTrafficLevel {
            driver: "grok".into(),
            level: crate::DriverTrafficLevel::ALot,
        },
        FrontendRequest::SetCodexSolPercentage { percentage: 50 },
        FrontendRequest::SetBedrockMaxWorkers { max_workers: 2 },
        FrontendRequest::SetOpenRouterMaxWorkers { max_workers: 2 },
        FrontendRequest::SetOpenRouterErgoMaxWorkers { max_workers: 2 },
    ] {
        let contract = request_contract(&request);
        assert_eq!(
            contract.coordinator,
            CoordinatorAccess::InteractiveConditional,
            "{request:?}"
        );
        assert_eq!(contract.worker, WorkerAccess::Runtime, "{request:?}");
        assert_eq!(contract.progression, ProgressionAccess::Deny, "{request:?}");
    }
    assert_eq!(
        request_contract(&FrontendRequest::ListFeatureFlags).coordinator,
        CoordinatorAccess::Allow
    );
    assert_eq!(
        request_contract(&FrontendRequest::GetDriverTrafficSplit).coordinator,
        CoordinatorAccess::Allow
    );
    assert_eq!(
        request_contract(&FrontendRequest::PreviewDriverTrafficLevel {
            driver: "grok".into(),
            level: crate::DriverTrafficLevel::ALot,
        })
        .coordinator,
        CoordinatorAccess::Allow
    );
}
#[test]
fn coordinator_access_classifies_flag_and_allocation_rpcs() {
    use crate::CoordinatorAccess;

    for request in [
        FrontendRequest::SetFeatureFlag {
            name: "blocking_waits".into(),
            enabled: true,
            source: None,
        },
        FrontendRequest::UnsetFeatureFlag {
            name: "blocking_waits".into(),
            source: None,
        },
        FrontendRequest::SetDriverTrafficSplit {
            split: crate::DriverTrafficSplit::default(),
        },
        FrontendRequest::SetDriverTrafficLevel {
            driver: "grok".into(),
            level: crate::DriverTrafficLevel::ALot,
        },
        FrontendRequest::SetCodexSolPercentage { percentage: 50 },
        FrontendRequest::SetBedrockMaxWorkers { max_workers: 2 },
        FrontendRequest::SetOpenRouterMaxWorkers { max_workers: 2 },
        FrontendRequest::SetOpenRouterErgoMaxWorkers { max_workers: 2 },
    ] {
        assert_eq!(
            request_contract(&request).coordinator,
            CoordinatorAccess::InteractiveConditional,
            "{request:?}"
        );
    }
    assert_eq!(
        request_contract(&FrontendRequest::ListFeatureFlags).coordinator,
        CoordinatorAccess::Allow
    );
    assert_eq!(
        request_contract(&FrontendRequest::SetExperimentState {
            name: "blocking_waits".into(),
            state: "off".into(),
        })
        .coordinator,
        CoordinatorAccess::HumanOnly
    );
    assert_eq!(
        request_contract(&FrontendRequest::SetBedrockMonthlyBudget { limit_usd: 200 }).coordinator,
        CoordinatorAccess::HumanOnly
    );
    assert_eq!(
        request_contract(&FrontendRequest::SetOpenRouterWeeklyBudget { limit_usd: 10 }).coordinator,
        CoordinatorAccess::HumanOnly
    );
}

#[test]
fn attention_report_is_a_replayable_bulk_coordinator_read() {
    for since_epoch_s in [None, Some(1_790_000_000)] {
        let request = FrontendRequest::GetAttentionReport { since_epoch_s };
        let contract = request_contract(&request);
        assert_eq!(contract.replay, ReplayContract::Always);
        assert_eq!(contract.admission, AdmissionLane::Bulk);
        assert_eq!(contract.worker, WorkerAccess::Coordinator);
        assert_eq!(contract.progression, ProgressionAccess::Deny);
        assert_eq!(contract.coordinator, CoordinatorAccess::Allow);
        let wire = serde_json::to_value(&request).unwrap();
        assert_eq!(wire["type"], "get_attention_report");
        let restored: FrontendRequest = serde_json::from_value(wire).unwrap();
        assert!(matches!(
            restored,
            FrontendRequest::GetAttentionReport { since_epoch_s: s } if s == since_epoch_s
        ));
    }
}

#[test]
fn merge_click_history_is_available_to_restricted_workers() {
    let request = FrontendRequest::GetMergeClickHistory {
        filter: crate::MergeClickHistoryFilter::builder()
            .pr("spinyfin/mono#5153")
            .build(),
    };
    assert_eq!(
        worker_progression(&request),
        (WorkerAccess::Allow, ProgressionAccess::Allow)
    );
    assert_eq!(
        replay_admission(&request),
        (ReplayContract::Always, AdmissionLane::Bulk)
    );
}
