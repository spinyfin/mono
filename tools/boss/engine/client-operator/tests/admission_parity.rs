//! All controls preserve request admission, peer identity, and replay contracts.
use super::*;
use boss_feature_flags::CLIENT_OPERATOR_API_FLAG;
use boss_protocol::{ReplayContract, request_contract};
use boss_protocol_client_convert as convert;
use boss_protocol_client_operator::v1 as proto;

#[tokio::test]
async fn controls_preserve_coordinator_refusals_and_never_admit_workers_or_devices() {
    for worker in [false, true] {
        let class = if worker {
            LocalPeerClass::Worker
        } else {
            LocalPeerClass::Coordinator
        };
        let (fixture, mut clients) = Fixture::start(class, None).await;
        let token = fixture.paired_token();
        let admitted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let background = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = admitted.clone();
        let bg = background.clone();
        *clients.hooks.admit_denial.lock().unwrap() = Some(Box::new(move |request| {
            seen.lock().unwrap().push(serde_json::to_value(request).unwrap());
            let denied = request_contract(request).coordinator == CoordinatorAccess::HumanOnly
                || (bg.load(std::sync::atomic::Ordering::SeqCst) && !boss_protocol::rpc::background_read(request));
            denied.then(|| "coordinator request refused".to_owned())
        }));
        let descriptor = FileDescriptorSet::decode(boss_protocol_client_operator::DESCRIPTOR_SET_BYTES).unwrap();
        for enabled in [true, false] {
            fixture.flags.set(CLIENT_OPERATOR_API_FLAG, enabled).unwrap();
            for background_caller in [false, true] {
                background.store(background_caller, std::sync::atomic::Ordering::SeqCst);
                for remote in [false, true] {
                    let auth = remote.then_some(token.as_str());
                    macro_rules! check {
                        ($local:ident, $remote:ident, $service:literal, $name:literal, $method:ident, $from:ident, $body:expr) => {{
                            let body = $body;
                            let expected: FrontendRequest = convert::$from(body.clone()).unwrap().into();
                            let contract = request_contract(&expected);
                            let method = descriptor
                                .file
                                .iter()
                                .flat_map(|f| &f.service)
                                .find(|s| s.name() == $service)
                                .unwrap()
                                .method
                                .iter()
                                .find(|m| m.name() == $name)
                                .unwrap();
                            let replay = method
                                .options
                                .as_ref()
                                .map(|o| o.idempotency_level())
                                .unwrap_or_default();
                            assert_eq!(
                                matches!(
                                    replay,
                                    prost_types::method_options::IdempotencyLevel::Idempotent
                                        | prost_types::method_options::IdempotencyLevel::NoSideEffects
                                ),
                                contract.replay == ReplayContract::Always,
                                "{}",
                                $name
                            );
                            let stub = if remote {
                                &mut clients.$remote
                            } else {
                                &mut clients.$local
                            };
                            admitted.lock().unwrap().clear();
                            let result = stub.$method(req(body, auth)).await;
                            if worker || remote {
                                assert_eq!(
                                    result.unwrap_err().code(),
                                    Code::PermissionDenied,
                                    "{}",
                                    $name
                                );
                                assert!(admitted.lock().unwrap().is_empty());
                            } else if !enabled {
                                assert_eq!(
                                    result
                                        .unwrap_err()
                                        .metadata()
                                        .get(DISABLED_FLAG_TRAILER)
                                        .unwrap(),
                                    CLIENT_OPERATOR_API_FLAG,
                                    "{}",
                                    $name
                                );
                                assert!(admitted.lock().unwrap().is_empty());
                            } else {
                                let denied = contract.coordinator == CoordinatorAccess::HumanOnly
                                    || (background_caller && !boss_protocol::rpc::background_read(&expected));
                                if denied {
                                    let status = result.unwrap_err();
                                    assert_eq!(status.code(), Code::PermissionDenied, "{}", $name);
                                    assert_eq!(status.message(), "coordinator request refused");
                                } else {
                                    result.unwrap();
                                }
                                assert_eq!(
                                    *admitted.lock().unwrap(),
                                    vec![serde_json::to_value(expected).unwrap()],
                                    "{}",
                                    $name
                                );
                            }
                        }};
                    }
                    check!(
                        runs,
                        runs_remote,
                        "RunsService",
                        "ListWorkExecutions",
                        list_work_executions,
                        list_work_executions_from_proto,
                        proto::ListWorkExecutionsRequest {
                            work_item_id: Some("task_control".into()),
                            include_revision_chain: false,
                        }
                    );
                    check!(
                        runs,
                        runs_remote,
                        "RunsService",
                        "RequestExecution",
                        request_execution,
                        request_execution_from_proto,
                        proto::RequestExecutionRequest {
                            work_item_id: "task_control".into(),
                            allow_dirty: true,
                            force: true,
                            allow_overflow: true,
                            bypass_dispatch_pause: true,
                            entry_point: Some(proto::DispatchAdmissionEntryPoint::Cli as i32),
                            observed_pause_since_epoch_s: Some(123),
                            explicit_start: true,
                            preferred_workspace_id: Some("value".into()),
                            priority: Some(123),
                            requested_host_id: Some("value".into())
                        }
                    );
                    check!(
                        runs,
                        runs_remote,
                        "RunsService",
                        "CancelExecution",
                        cancel_execution,
                        cancel_execution_from_proto,
                        proto::CancelExecutionRequest {
                            execution_id: "exec_control".into(),
                            reason: Some("value".into()),
                            queued_only: true
                        }
                    );
                    check!(
                        runs,
                        runs_remote,
                        "RunsService",
                        "ClearPredecessor",
                        clear_predecessor,
                        clear_predecessor_from_proto,
                        proto::ClearPredecessorRequest {
                            work_item_id: "task_control".into(),
                            discard_predecessor_work: true
                        }
                    );
                    check!(
                        runs,
                        runs_remote,
                        "RunsService",
                        "StopRun",
                        stop_run,
                        stop_run_from_proto,
                        proto::StopRunRequest {
                            run_id: "exec_control".into()
                        }
                    );
                    check!(
                        runs,
                        runs_remote,
                        "RunsService",
                        "HoldRun",
                        hold_run,
                        hold_run_from_proto,
                        proto::HoldRunRequest {
                            run_id: "exec_control".into(),
                            reason: Some("value".into())
                        }
                    );
                    check!(
                        runs,
                        runs_remote,
                        "RunsService",
                        "ReleaseHoldRun",
                        release_hold_run,
                        release_hold_run_from_proto,
                        proto::ReleaseHoldRunRequest {
                            run_id: "exec_control".into()
                        }
                    );
                    check!(
                        runs,
                        runs_remote,
                        "RunsService",
                        "ReapRun",
                        reap_run,
                        reap_run_from_proto,
                        proto::ReapRunRequest {
                            run_id: "exec_control".into()
                        }
                    );
                    check!(
                        runs,
                        runs_remote,
                        "RunsService",
                        "ProbeRun",
                        probe_run,
                        probe_run_from_proto,
                        proto::ProbeRunRequest {
                            run_id: "exec_control".into(),
                            text: "value".into(),
                            urgent: true,
                            interrupt: Some(true)
                        }
                    );
                    check!(
                        runs,
                        runs_remote,
                        "RunsService",
                        "FocusWorkerPane",
                        focus_worker_pane,
                        focus_worker_pane_from_proto,
                        proto::FocusWorkerPaneRequest {
                            run_id: "exec_control".into()
                        }
                    );
                    check!(
                        runs,
                        runs_remote,
                        "RunsService",
                        "SendWorkerInput",
                        send_worker_input,
                        send_worker_input_from_proto,
                        proto::SendWorkerInputRequest {
                            run_id: "exec_control".into(),
                            text: "value".into()
                        }
                    );
                    check!(
                        runs,
                        runs_remote,
                        "RunsService",
                        "InterruptWorker",
                        interrupt_worker,
                        interrupt_worker_from_proto,
                        proto::InterruptWorkerRequest {
                            run_id: "exec_control".into()
                        }
                    );
                    check!(
                        runs,
                        runs_remote,
                        "RunsService",
                        "RetirePane",
                        retire_pane,
                        retire_pane_from_proto,
                        proto::RetirePaneRequest { slot_id: 7 }
                    );
                    check!(
                        local,
                        remote,
                        "WorkCatalogService",
                        "RevealWorkItem",
                        reveal_work_item,
                        reveal_work_item_from_proto,
                        proto::RevealWorkItemRequest { id: "value".into() }
                    );
                    check!(
                        local,
                        remote,
                        "WorkCatalogService",
                        "OpenDocument",
                        open_document,
                        open_document_from_proto,
                        proto::OpenDocumentRequest {
                            path: "/tmp/notes.md".into()
                        }
                    );
                }
            }
        }
        fixture.server.shutdown().await;
    }
}
