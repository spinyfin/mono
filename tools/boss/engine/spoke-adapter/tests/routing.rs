//! Retry safety, ownership and routing against a real stream: the lease and stop
//! commands reuse their stored form, every destination refuses an execution
//! another host holds, operations the spoke has no wire form for reach the
//! legacy transport, and recovery queries cross the wire as typed operations.
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use boss_engine_recovery::execution_bookmark::{ExecutionBookmark, HostRecoveryRequest, PreservedScope, PreservedTip};
use boss_engine_structured_output::StructuredOutputKind;
use boss_execution_contracts::{CollectOutcome, ControlOutcome, Occupancy};
use boss_protocol_spoke::v1::{Command, PaneLife, ResultCode, WorkspaceKind as Kind, command};
use boss_work_db::HostTransport;
use serde_json::json;

use crate::support::*;
use crate::{PATH, lease, short, spawn, standard, workspace_kind, workspace_slack};

fn lease_commands(commands: &[Command]) -> Vec<Command> {
    commands
        .iter()
        .filter(|c| workspace_kind(c) == Some(Kind::Lease))
        .cloned()
        .collect()
}

#[tokio::test]
async fn a_lease_retry_resends_the_stored_command_before_and_after_it_settles() {
    while_frozen(async {
        let fx = Fixture::with(short(400)).await;
        fx.ready(HOST);
        let adapter = fx.adapter(HOST, "exec_1").await.unwrap();
        // The spoke takes the lease and says nothing.
        let peer = fx
            .spoke(
                Box::new(|c| (workspace_kind(c) != Some(Kind::Lease)).then(|| standard(c)).flatten()),
                None,
                0,
            )
            .await;

        let first = expire_after_stored(
            "unanswered lease stored",
            || !lease_commands(&peer.commands()).is_empty(),
            Duration::from_millis(400),
            adapter.lease_workspace("repo", "task", None, false, &[]),
        )
        .await
        .unwrap_err();
        assert!(format!("{first:#}").contains("uncertain"), "{first:#}");

        // Wall time passes, so a freshly built command would carry a later expiry
        // and be refused as a different request under the same id.
        wall_park(Duration::from_millis(30)).await;
        let retrying = {
            let adapter = Arc::clone(&adapter);
            tokio::spawn(async move { adapter.lease_workspace("repo", "task", None, false, &[]).await })
        };
        let stored = peer.wait_for_command(1).await.remove(0);
        peer.answer_late(&stored, ok(&stored, Some(workspace(&stored, lease_json()))))
            .await;
        let granted = retrying.await.unwrap().expect("the late result completes the retry");
        assert_eq!(granted.lease_id, "lease-1");

        // After settlement the same request is answered from the stored result and
        // nothing new leaves the hub.
        wall_park(Duration::from_millis(30)).await;
        let again = adapter.lease_workspace("repo", "task", None, false, &[]).await.unwrap();
        assert_eq!(again.lease_id, "lease-1");
        let sent = lease_commands(&peer.commands());
        assert_eq!(sent.len(), 1, "one lease command in total: {sent:?}");
        let wire = fx.db.host_command_wire(HOST, &stored.command_id).unwrap().unwrap();
        assert_eq!(
            prost::Message::decode(wire.as_slice()).map(|c: Command| c.not_after_unix_ms),
            Ok(stored.not_after_unix_ms),
            "the original expiry survives every retry"
        );
    })
    .await;
}

#[tokio::test]
async fn repeating_a_stop_reuses_durable_state() {
    while_frozen(async {
        let fx = Fixture::with(workspace_slack(400)).await;
        fx.ready(HOST);
        let adapter = fx.adapter(HOST, "exec_1").await.unwrap();
        let peer = fx
            .spoke(
                Box::new(|c| match &c.body {
                    Some(command::Body::Stop(_)) => None,
                    _ => standard(c),
                }),
                None,
                0,
            )
            .await;
        lease(&adapter).await;
        spawn(&adapter).await.unwrap();

        // The first stop is accepted and never answered in time (`command_deadline`
        // + `grace` = 5s + 2s).
        let grace = Duration::from_secs(2);
        let first_stop = expire_after_stored(
            "unanswered stop stored",
            || {
                peer.commands()
                    .iter()
                    .any(|c| matches!(c.body, Some(command::Body::Stop(_))))
            },
            Duration::from_secs(7),
            adapter.stop_worker("exec_1", grace),
        )
        .await
        .unwrap();
        assert!(matches!(first_stop, ControlOutcome::Uncertain(_)));
        let retrying = {
            let adapter = Arc::clone(&adapter);
            tokio::spawn(async move { adapter.stop_worker("exec_1", grace).await })
        };
        let stop = peer
            .wait_for_command(3)
            .await
            .into_iter()
            .find(|c| matches!(c.body, Some(command::Body::Stop(_))))
            .expect("the spoke saw the stop");
        peer.answer_late(&stop, ok(&stop, Some(pane(PaneLife::Exited)))).await;
        assert!(matches!(retrying.await.unwrap().unwrap(), ControlOutcome::Delivered(_)));

        // A repeat after success is answered from the stored result.
        assert!(matches!(
            adapter.stop_worker("exec_1", grace).await.unwrap(),
            ControlOutcome::Delivered(_)
        ));
        let stops = peer
            .commands()
            .iter()
            .filter(|c| matches!(c.body, Some(command::Body::Stop(_))))
            .count();
        assert_eq!(stops, 1, "every attempt reused the one stored stop");
    })
    .await;
}

#[tokio::test]
async fn a_refused_stop_is_asked_again_as_a_new_request() {
    let fx = Fixture::new().await;
    fx.ready(HOST);
    let adapter = fx.adapter(HOST, "exec_1").await.unwrap();
    let mut refusals = 1;
    let peer = fx
        .spoke(
            Box::new(move |c| match &c.body {
                Some(command::Body::Stop(_)) if refusals > 0 => {
                    refusals -= 1;
                    Some(refused(c, boss_protocol_spoke::v1::ResultCode::Rejected, "not yet"))
                }
                Some(command::Body::Stop(_)) => Some(ok(c, Some(pane(PaneLife::Exited)))),
                _ => standard(c),
            }),
            None,
            0,
        )
        .await;
    lease(&adapter).await;
    spawn(&adapter).await.unwrap();
    let grace = Duration::from_secs(1);
    assert!(matches!(
        adapter.stop_worker("exec_1", grace).await.unwrap(),
        ControlOutcome::Rejected { .. }
    ));
    assert!(matches!(
        adapter.stop_worker("exec_1", grace).await.unwrap(),
        ControlOutcome::Delivered(_)
    ));
    let ids: Vec<_> = peer
        .commands()
        .into_iter()
        .filter(|c| matches!(c.body, Some(command::Body::Stop(_))))
        .map(|c| c.command_id)
        .collect();
    assert_eq!(ids.len(), 2);
    assert_ne!(ids[0], ids[1]);
}

#[tokio::test]
async fn a_resolved_assignment_admits_no_new_work_but_stays_open_to_recovery() {
    while_frozen(async {
        let fx = Fixture::new().await;
        fx.ready(HOST);
        let adapter = fx.adapter(HOST, "exec_1").await.unwrap();
        let peer = fx.spoke(Box::new(standard), None, 0).await;
        lease(&adapter).await;
        adapter.release_workspace("lease-1").await.unwrap();
        let held = fx.db.spoke_assignment_for_execution("exec_1").unwrap().unwrap();
        assert!(held.resolved);

        let run = boss_protocol_spoke::v1::Run {
            execution_id: held.execution_id.clone(),
            run_id: held.run_id.clone(),
            assignment_generation: held.assignment_generation,
            spawn_token: held.spawn_token.clone(),
        };
        let command_for = |id: &str, body: command::Body| Command {
            command_id: id.into(),
            run: Some(run.clone()),
            not_after_unix_ms: 4_102_444_800_000,
            body: Some(body),
            ..Default::default()
        };
        // Lease and spawn are fenced in the database, in the append transaction,
        // so a resolution that lands after the adapter's own check still wins.
        let new_lease = command_for(
            "late-lease",
            command::Body::Workspace(boss_protocol_spoke::v1::WorkspaceOp {
                kind: Kind::Lease.into(),
                repo_id: "repo".into(),
                ..Default::default()
            }),
        );
        let spawn_again = command_for("late-spawn", command::Body::Spawn(Default::default()));
        for refused in [new_lease, spawn_again] {
            let id = refused.command_id.clone();
            assert!(
                fx.manager
                    .command(
                        HOST,
                        boss_spoke_stream::store::CommandAdmission::Start,
                        refused,
                        Duration::from_millis(300)
                    )
                    .await
                    .is_err()
            );
            assert!(fx.db.host_command_wire(HOST, &id).unwrap().is_none(), "{id} was stored");
        }
        // Recovery still reaches the resolved attempt.
        let diff = command_for(
            "recovery-diff",
            command::Body::Workspace(boss_protocol_spoke::v1::WorkspaceOp {
                kind: Kind::ForgetPreserved.into(),
                repo_id: "repo".into(),
                ..Default::default()
            }),
        );
        let _ = expire_after_stored(
            "recovery command stored",
            || fx.db.host_command_wire(HOST, "recovery-diff").unwrap().is_some(),
            Duration::from_millis(300),
            fx.manager.command(
                HOST,
                boss_spoke_stream::store::CommandAdmission::Recovery,
                diff,
                Duration::from_millis(300),
            ),
        )
        .await;
        assert!(fx.db.host_command_wire(HOST, "recovery-diff").unwrap().is_some());
        assert!(peer.commands().iter().all(|c| c.command_id != "late-lease"));
    })
    .await;
}

#[tokio::test]
async fn every_destination_refuses_an_execution_another_host_holds() {
    let fx = Fixture::new().await;
    fx.serve_legacy();
    fx.ready(HOST);
    fx.adapter(HOST, "exec_1").await.unwrap();
    fx.db.bind_spoke_repo("exec_1", 1, "repo").unwrap();
    fx.db.bind_spoke_lease("exec_1", 1, "worker", "lease-1", PATH).unwrap();

    // `legacy_ssh` is a host with no transport row; `pending` and `ready` are
    // enrolled hosts; `local` is the hub's own machine.
    fx.db
        .set_host_transport("pending", HostTransport::SpokePending)
        .unwrap();
    fx.ready("ready");
    for destination in ["local", "ssh-host", "pending", "ready"] {
        let refused = fx
            .adapter(destination, "exec_1")
            .await
            .err()
            .unwrap_or_else(|| panic!("{destination} accepted an execution {HOST} holds"));
        assert!(
            format!("{refused:#}").contains(&format!("still assigned to host {HOST}")),
            "{destination}: {refused:#}"
        );
    }
    assert!(fx.legacy_calls().is_empty());
    // The holder itself still gets its run back, and a resolution frees the rest.
    assert_eq!(fx.adapter(HOST, "exec_1").await.unwrap().host_id(), HOST);
    fx.db.resolve_spoke_assignment("exec_1", 1, "operator_fenced").unwrap();
    for destination in ["local", "ssh-host", "pending", "ready"] {
        assert_eq!(fx.adapter(destination, "exec_1").await.unwrap().host_id(), destination);
        // A legacy destination's claim stays until it is released, which is what
        // lets the next one take the execution.
        fx.db.release_legacy_destination("exec_1", destination).unwrap();
    }
}

#[tokio::test]
async fn operations_without_a_wire_form_follow_the_run_that_owns_them() {
    while_frozen(async {
        let fx = Fixture::with(short(500)).await;
        fx.serve_legacy();
        fx.ready(HOST);
        let adapter = fx.adapter(HOST, "exec_1").await.unwrap();
        let unbound = fx.provider_adapter(HOST).await;
        fx.legacy_run(HOST, "exec_other", "/home/u/.claude/projects/-elsewhere/run.jsonl");
        let peer = fx
            .spoke(
                Box::new(|c| match &c.body {
                    Some(command::Body::Adopt(_)) => Some(ok(c, Some(pane(PaneLife::Alive)))),
                    _ => standard(c),
                }),
                None,
                0,
            )
            .await;
        lease(&adapter).await;
        spawn(&adapter).await.unwrap();

        // Anything no spoke assignment names is the legacy transport's to answer.
        assert_eq!(unbound.probe_remote_worker_alive(777).await.unwrap(), Some(true));
        assert_eq!(
            unbound.probe_initial_input_alive("elsewhere", "run-9").await.unwrap(),
            Some(false)
        );
        unbound.cleanup_initial_input("elsewhere", "run-9").await.unwrap();
        assert!(unbound.reattach_events_forward("exec_other", "sock").await.unwrap());
        assert_eq!(
            unbound.read_worker_log_tail("/other/ws", 10).await.unwrap().as_deref(),
            Some("legacy log")
        );
        assert_eq!(
            unbound.probe_workspace_occupancy(Path::new("/other/ws")).await.unwrap(),
            Occupancy::Occupied
        );
        assert_eq!(
            unbound
                .read_transcript_tail_bytes("/home/u/.claude/projects/-elsewhere/run.jsonl", 10)
                .await
                .unwrap()
                .as_deref(),
            Some("legacy transcript")
        );
        let kind = StructuredOutputKind::PrUrl;
        assert!(matches!(
            unbound
                .collect_structured_output("exec_other", kind, Path::new("/tmp/out"))
                .await
                .unwrap(),
            CollectOutcome::Collected
        ));
        let other = ExecutionBookmark::builder()
            .execution_id("exec_other")
            .repo_path("/legacy/repo".into())
            .host_id(HOST)
            .build();
        let tip = PreservedTip {
            change_id: "k".repeat(32),
            commit_id: "a".repeat(40),
            count: 1,
        };
        assert!(unbound.preserved_work_unpublished(&other, &tip).await.unwrap());
        unbound
            .forget_preserved_references(&other, PreservedScope::Tip)
            .await
            .unwrap();
        assert_eq!(
            fx.legacy_calls(),
            [
                "probe_remote_worker_alive:777",
                "probe_initial_input_alive:run-9",
                "cleanup_initial_input:run-9",
                "reattach_events_forward:exec_other",
                "read_worker_log_tail",
                "probe_workspace_occupancy",
                "read_transcript_tail_bytes",
                "collect_structured_output:exec_other",
                "preserved_work_unpublished:exec_other",
                "forget_preserved_references:exec_other",
            ]
        );

        // The spoke's own run is never sent down the legacy path.
        let before = fx.legacy_calls().len();
        assert_eq!(unbound.probe_remote_worker_alive(4242).await.unwrap(), Some(true));
        assert!(!unbound.reattach_events_forward("exec_1", "sock").await.unwrap());
        assert_eq!(
            unbound.probe_workspace_occupancy(Path::new(PATH)).await.unwrap(),
            Occupancy::Unknown
        );
        assert!(unbound.read_worker_log_tail(PATH, 10).await.unwrap().is_none());
        // A transcript under the spoke run's workspace, in either the plain or the
        // encoded form the driver names its state directories by, is never read
        // over the legacy transport.
        for owned in [
            format!("{PATH}/transcript.jsonl"),
            "/home/u/.claude/projects/-hosts-workspaces-worker/run.jsonl".to_owned(),
            // Layouts that name no workspace path at all: per-run homes, the durable
            // run-based store, an encoding that rewrites characters, and a path that
            // merely shares a prefix with a workspace.
            "/state/executions/exec_1-g1/transcripts/codex/sessions/rollout.jsonl".to_owned(),
            "/state/grok/runs/exec_1-g1/home/sessions/s.jsonl".to_owned(),
            "/home/u/.claude/projects/-hosts-workspaces-wor_ker/run.jsonl".to_owned(),
            "/hosts/workspaces/worker-10/transcript.jsonl".to_owned(),
        ] {
            assert!(unbound.read_transcript_tail_bytes(&owned, 10).await.is_err(), "{owned}");
        }
        assert!(matches!(
            unbound
                .collect_structured_output("exec_1", kind, Path::new("/tmp/out"))
                .await
                .unwrap(),
            CollectOutcome::NotAvailable
        ));
        assert_eq!(unbound.probe_initial_input_alive(PATH, "exec_1").await.unwrap(), None);
        unbound.cleanup_initial_input(PATH, "exec_1").await.unwrap();
        assert_eq!(
            fx.legacy_calls().len(),
            before,
            "a spoke run reached the legacy transport"
        );
        assert!(
            peer.commands()
                .iter()
                .any(|c| matches!(c.body, Some(command::Body::Adopt(_)))),
            "the spoke run's liveness was read from its session"
        );
    })
    .await;
}

#[tokio::test]
async fn preserved_work_check_and_cleanup_cross_the_wire_as_typed_operations() {
    let fx = Fixture::new().await;
    fx.ready(HOST);
    let adapter = fx.adapter(HOST, "exec_1").await.unwrap();
    let peer = fx
        .spoke(
            Box::new(|c| {
                let value = match workspace_kind(c)? {
                    Kind::CheckPreservedUnpublished => workspace(c, json!(true)),
                    Kind::ForgetPreserved => workspace(c, json!(["preserved/exec_1"])),
                    _ => return standard(c),
                };
                Some(ok(c, Some(value)))
            }),
            None,
            0,
        )
        .await;
    lease(&adapter).await;
    adapter.release_workspace("lease-1").await.unwrap();
    let record = ExecutionBookmark::builder()
        .execution_id("exec_1")
        .repo_path("/hosts/workspaces/worker".into())
        .host_id(HOST)
        .build();
    let tip = PreservedTip {
        change_id: "k".repeat(32),
        commit_id: "a".repeat(40),
        count: 2,
    };
    assert!(adapter.preserved_work_unpublished(&record, &tip).await.unwrap());
    let forgotten = adapter
        .forget_preserved_references(&record, PreservedScope::TipAndArchives)
        .await
        .unwrap();
    assert_eq!(forgotten, ["preserved/exec_1"]);

    let sent = peer.commands();
    let op_of = |kind: Kind| {
        sent.iter()
            .find_map(|c| match &c.body {
                Some(command::Body::Workspace(op)) if op.kind == kind as i32 => Some(op.clone()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no {kind:?} command was sent"))
    };
    // Both are store operations, valid after the lease is gone.
    let check = op_of(Kind::CheckPreservedUnpublished);
    assert!(check.workspace_id.is_empty() && check.lease_id.is_empty());
    let request: HostRecoveryRequest = serde_json::from_slice(&check.request_json).unwrap();
    assert_eq!(request.recorded, Some(tip));
    let cleanup = op_of(Kind::ForgetPreserved);
    assert!(cleanup.workspace_id.is_empty() && cleanup.lease_id.is_empty());
    let request: HostRecoveryRequest = serde_json::from_slice(&cleanup.request_json).unwrap();
    assert_eq!(request.scope, PreservedScope::TipAndArchives);
}

#[tokio::test]
async fn host_scoped_requests_follow_the_spoke_while_it_holds_runs() {
    let fx = Fixture::new().await;
    fx.serve_legacy();
    fx.ready(HOST);
    let unbound = fx.provider_adapter(HOST).await;
    let peer = fx
        .spoke(
            Box::new(|c| match workspace_kind(c) {
                Some(Kind::EnsureRepo) => Some(ok(c, Some(command_result_repo(c, "repo-spoke")))),
                _ => standard(c),
            }),
            None,
            0,
        )
        .await;
    assert_eq!(unbound.ensure_repo("origin").await.unwrap().repo_id, "repo-spoke");

    // The transport falls back to pending while a run still holds a lease on the
    // spoke: its workspaces exist only there, so host-scoped access stays put.
    let adapter = fx.adapter(HOST, "exec_1").await.unwrap();
    lease(&adapter).await;
    fx.db.set_host_transport(HOST, HostTransport::SpokePending).unwrap();
    assert_eq!(unbound.ensure_repo("origin").await.unwrap().repo_id, "repo-spoke");
    assert!(fx.legacy_calls().is_empty());

    // Once nothing is held, a host not taking spoke work is answered by SSH.
    adapter.release_workspace("lease-1").await.unwrap();
    assert!(unbound.ensure_repo("origin").await.is_err());
    assert_eq!(fx.legacy_calls(), ["ensure_repo"]);
    let ensures = peer
        .commands()
        .iter()
        .filter(|c| workspace_kind(c) == Some(Kind::EnsureRepo))
        .count();
    assert_eq!(ensures, 2);
}

fn command_result_repo(c: &Command, repo: &str) -> boss_protocol_spoke::v1::command_result::Value {
    let boss_protocol_spoke::v1::command_result::Value::Workspace(mut result) = workspace(c, json!({})) else {
        unreachable!()
    };
    result.repo_id = repo.into();
    boss_protocol_spoke::v1::command_result::Value::Workspace(result)
}

/// Answers a lease with the given refusals in order, then grants it.
fn lease_refusals(refusals: Vec<ResultCode>) -> Script {
    let mut refusals = refusals.into_iter();
    Box::new(move |c| {
        if workspace_kind(c) == Some(Kind::Lease)
            && let Some(code) = refusals.next()
        {
            return Some(refused(c, code, "command expired"));
        }
        standard(c)
    })
}

#[tokio::test]
async fn a_refused_or_uncertain_lease_is_asked_again_as_a_new_attempt() {
    let fx = Fixture::new().await;
    fx.ready(HOST);
    let adapter = fx.adapter(HOST, "exec_1").await.unwrap();
    let peer = fx
        .spoke(
            lease_refusals(vec![ResultCode::Rejected, ResultCode::OutcomeUncertain]),
            None,
            0,
        )
        .await;
    let first = adapter
        .lease_workspace("repo", "task", None, false, &[])
        .await
        .unwrap_err();
    assert!(format!("{first:#}").contains("command expired"), "{first:#}");
    let second = adapter
        .lease_workspace("repo", "task", None, false, &[])
        .await
        .unwrap_err();
    assert!(format!("{second:#}").contains("uncertain"), "{second:#}");
    // The run is not stranded: the next attempt reaches the host and succeeds.
    assert_eq!(
        adapter
            .lease_workspace("repo", "task", None, false, &[])
            .await
            .unwrap()
            .lease_id,
        "lease-1"
    );
    let ids: Vec<_> = lease_commands(&peer.commands())
        .into_iter()
        .map(|c| c.command_id)
        .collect();
    assert_eq!(ids.len(), 3);
    assert!(ids[0] != ids[1] && ids[1] != ids[2] && ids[0] != ids[2], "{ids:?}");
    // A repeat after the lease was granted is answered from the stored result.
    adapter.lease_workspace("repo", "task", None, false, &[]).await.unwrap();
    assert_eq!(lease_commands(&peer.commands()).len(), 3);
}

#[tokio::test]
async fn retrying_a_stored_stop_without_a_stream_stays_uncertain() {
    while_frozen(async {
        let fx = Fixture::with(short(400)).await;
        fx.ready(HOST);
        let adapter = fx.adapter(HOST, "exec_1").await.unwrap();
        let peer = fx
            .spoke(
                Box::new(|c| match &c.body {
                    Some(command::Body::Stop(_)) => None,
                    _ => standard(c),
                }),
                None,
                0,
            )
            .await;
        lease(&adapter).await;
        spawn(&adapter).await.unwrap();

        // The stop is stored and goes unanswered; then the stream drops.
        let grace = Duration::from_millis(100);
        let first_stop = expire_after_stored(
            "unanswered stop stored",
            || {
                peer.commands()
                    .iter()
                    .any(|c| matches!(c.body, Some(command::Body::Stop(_))))
            },
            Duration::from_millis(500),
            adapter.stop_worker("exec_1", grace),
        )
        .await
        .unwrap();
        assert!(matches!(first_stop, ControlOutcome::Uncertain(_)));
        peer.disconnect();
        until_async("the disconnected stream to close", || async {
            fx.manager.host_supports(HOST, "workspace/1").await.is_none()
        })
        .await;
        // The earlier connection may have run it, so "never submitted" would be false.
        assert!(matches!(
            adapter.stop_worker("exec_1", grace).await.unwrap(),
            ControlOutcome::Uncertain(_)
        ));
    })
    .await;
}

#[tokio::test]
async fn retrying_a_stored_lease_without_a_stream_stays_uncertain() {
    while_frozen(async {
        let fx = Fixture::with(short(400)).await;
        fx.ready(HOST);
        let adapter = fx.adapter(HOST, "exec_1").await.unwrap();
        let peer = fx
            .spoke(
                Box::new(|c| (workspace_kind(c) != Some(Kind::Lease)).then(|| standard(c)).flatten()),
                None,
                0,
            )
            .await;
        let first = expire_after_stored(
            "unanswered lease stored",
            || !lease_commands(&peer.commands()).is_empty(),
            Duration::from_millis(400),
            adapter.lease_workspace("repo", "task", None, false, &[]),
        )
        .await
        .unwrap_err();
        assert!(format!("{first:#}").contains("uncertain"), "{first:#}");
        peer.disconnect();
        until_async("the disconnected stream to close", || async {
            fx.manager.host_supports(HOST, "workspace/1").await.is_none()
        })
        .await;
        let retry = format!(
            "{:#}",
            adapter
                .lease_workspace("repo", "task", None, false, &[])
                .await
                .unwrap_err()
        );
        assert!(
            retry.contains("uncertain") && !retry.contains("nothing was sent"),
            "{retry}"
        );
    })
    .await;
}

#[tokio::test]
async fn a_stop_that_settled_uncertain_is_asked_again() {
    let fx = Fixture::new().await;
    fx.ready(HOST);
    let adapter = fx.adapter(HOST, "exec_1").await.unwrap();
    let mut uncertain = true;
    let peer = fx
        .spoke(
            Box::new(move |c| match &c.body {
                Some(command::Body::Stop(_)) if std::mem::take(&mut uncertain) => {
                    Some(refused(c, ResultCode::OutcomeUncertain, "daemon restarted mid-stop"))
                }
                Some(command::Body::Stop(_)) => Some(ok(c, Some(pane(PaneLife::Exited)))),
                _ => standard(c),
            }),
            None,
            0,
        )
        .await;
    lease(&adapter).await;
    spawn(&adapter).await.unwrap();
    let grace = Duration::from_secs(1);
    assert!(matches!(
        adapter.stop_worker("exec_1", grace).await.unwrap(),
        ControlOutcome::Uncertain(_)
    ));
    assert!(matches!(
        adapter.stop_worker("exec_1", grace).await.unwrap(),
        ControlOutcome::Delivered(_)
    ));
    let stops = peer
        .commands()
        .iter()
        .filter(|c| matches!(c.body, Some(command::Body::Stop(_))))
        .count();
    assert_eq!(stops, 2);
}

#[tokio::test]
async fn process_cleanup_on_a_spoke_succeeds_only_when_the_host_confirms_the_stop() {
    let fx = Fixture::new().await;
    fx.ready(HOST);
    let adapter = fx.adapter(HOST, "exec_1").await.unwrap();
    let mut answers = vec![
        Some((ResultCode::Rejected, "worker not running")),
        Some((ResultCode::OutcomeUncertain, "daemon restarted mid-stop")),
        None,
    ]
    .into_iter();
    let _peer = fx
        .spoke(
            Box::new(move |c| match &c.body {
                Some(command::Body::Stop(_)) => match answers.next().flatten() {
                    Some((code, reason)) => Some(refused(c, code, reason)),
                    None => Some(ok(c, Some(pane(PaneLife::Exited)))),
                },
                _ => standard(c),
            }),
            None,
            0,
        )
        .await;
    lease(&adapter).await;
    spawn(&adapter).await.unwrap();
    let workspace = Path::new(PATH);
    let rejected = adapter
        .cleanup_execution_processes("exec_1", workspace)
        .await
        .unwrap_err();
    assert!(format!("{rejected:#}").contains("could not confirm"), "{rejected:#}");
    let uncertain = adapter
        .cleanup_execution_processes("exec_1", workspace)
        .await
        .unwrap_err();
    assert!(format!("{uncertain:#}").contains("Uncertain"), "{uncertain:#}");
    assert_eq!(
        adapter.cleanup_execution_processes("exec_1", workspace).await.unwrap(),
        boss_execution_contracts::Occupancy::Empty
    );
}

#[tokio::test]
async fn a_spoke_reporting_only_unowned_occupants_yields_the_typed_report() {
    let fx = Fixture::new().await;
    fx.ready(HOST);
    let adapter = fx.adapter(HOST, "exec_1").await.unwrap();
    let mut answers = vec![
        "unowned workspace occupants [4242, 4243]",
        "workspace occupants [4242] (owners {\"exec_9\": [4242]}); unreadable processes []",
    ]
    .into_iter();
    let _peer = fx
        .spoke(
            Box::new(move |c| match &c.body {
                Some(command::Body::Stop(_)) => Some(refused(c, ResultCode::Rejected, answers.next().unwrap())),
                _ => standard(c),
            }),
            None,
            0,
        )
        .await;
    lease(&adapter).await;
    spawn(&adapter).await.unwrap();
    let workspace = Path::new(PATH);
    let stray = adapter
        .cleanup_execution_processes("exec_1", workspace)
        .await
        .unwrap_err();
    assert_eq!(
        stray.downcast_ref::<boss_execution_contracts::UnownedOccupants>(),
        Some(&boss_execution_contracts::UnownedOccupants {
            occupants: vec![4242, 4243]
        })
    );
    let owned = adapter
        .cleanup_execution_processes("exec_1", workspace)
        .await
        .unwrap_err();
    assert!(
        owned
            .downcast_ref::<boss_execution_contracts::UnownedOccupants>()
            .is_none(),
        "an owned occupant must keep the lease: {owned:#}"
    );
}

#[tokio::test]
async fn a_replacement_stop_is_reused_until_it_settles() {
    while_frozen(async {
        let fx = Fixture::with(short(400)).await;
        fx.ready(HOST);
        let adapter = fx.adapter(HOST, "exec_1").await.unwrap();
        let mut stops = 0;
        let peer = fx
            .spoke(
                Box::new(move |c| match &c.body {
                    Some(command::Body::Stop(_)) => {
                        stops += 1;
                        // The first is refused; the replacement is never answered in time.
                        (stops == 1).then(|| refused(c, ResultCode::Rejected, "not yet"))
                    }
                    _ => standard(c),
                }),
                None,
                0,
            )
            .await;
        lease(&adapter).await;
        spawn(&adapter).await.unwrap();
        let grace = Duration::from_millis(100);
        assert!(matches!(
            adapter.stop_worker("exec_1", grace).await.unwrap(),
            ControlOutcome::Rejected { .. }
        ));
        let second_stop = expire_after_stored(
            "replacement stop stored",
            || {
                peer.commands()
                    .iter()
                    .filter(|c| matches!(c.body, Some(command::Body::Stop(_))))
                    .count()
                    >= 2
            },
            Duration::from_millis(500),
            adapter.stop_worker("exec_1", grace),
        )
        .await
        .unwrap();
        assert!(matches!(second_stop, ControlOutcome::Uncertain(_)));

        // The third call retries the replacement under its own id and its late
        // result completes it; nothing new is sent.
        let retrying = {
            let adapter = Arc::clone(&adapter);
            tokio::spawn(async move { adapter.stop_worker("exec_1", grace).await })
        };
        let replacement = peer
            .commands()
            .into_iter()
            .filter(|c| matches!(c.body, Some(command::Body::Stop(_))))
            .nth(1)
            .expect("the replacement stop reached the spoke");
        peer.answer_late(&replacement, ok(&replacement, Some(pane(PaneLife::Exited))))
            .await;
        assert!(matches!(retrying.await.unwrap().unwrap(), ControlOutcome::Delivered(_)));
        // A fourth call is answered by the replacement's stored result.
        assert!(matches!(
            adapter.stop_worker("exec_1", grace).await.unwrap(),
            ControlOutcome::Delivered(_)
        ));
        let ids: Vec<_> = peer
            .commands()
            .into_iter()
            .filter(|c| matches!(c.body, Some(command::Body::Stop(_))))
            .map(|c| c.command_id)
            .collect();
        assert_eq!(ids.len(), 2, "{ids:?}");
    })
    .await;
}

#[tokio::test]
async fn moving_to_a_legacy_destination_fences_the_old_reservation() {
    let fx = Fixture::new().await;
    fx.serve_legacy();
    fx.ready(HOST);
    fx.db
        .set_host_transport("pending", HostTransport::SpokePending)
        .unwrap();
    for (n, destination) in ["local", "ssh-host", "pending"].into_iter().enumerate() {
        let exec = format!("exec_{n}");
        // Nothing has started on the spoke host yet, so the move is allowed...
        let old = fx.adapter(HOST, &exec).await.unwrap();
        fx.adapter(destination, &exec).await.unwrap();
        // ...and the old reservation can no longer admit anything.
        // Retired as never started, so nothing routes to it any more.
        assert!(
            fx.db.spoke_assignment_for_execution(&exec).unwrap().is_none(),
            "{destination}"
        );
        assert!(old.lease_workspace("repo", "task", None, false, &[]).await.is_err());
        assert!(
            old.spawn_worker("w", &execution(&exec), &work_item(), Path::new(PATH), None)
                .await
                .is_err()
        );
        assert!(fx.db.host_command_after(HOST, 0).unwrap().is_none(), "{destination}");
    }
}

#[tokio::test]
async fn a_fresh_adapter_for_the_old_host_is_refused_after_a_legacy_handoff() {
    let fx = Fixture::new().await;
    fx.serve_legacy();
    fx.ready(HOST);
    let _old = fx.adapter(HOST, "exec_1").await.unwrap();
    fx.adapter("ssh-host", "exec_1").await.unwrap();
    // Before the destination's lease is recorded the claim alone holds the
    // execution, and again after it is.
    for leased in [false, true] {
        if leased {
            fx.legacy_execution("ssh-host", "exec_1", "ssh-lease");
        }
        let refused = fx
            .adapter(HOST, "exec_1")
            .await
            .err()
            .unwrap_or_else(|| panic!("leased={leased}: a second owner was admitted"));
        assert!(
            format!("{refused:#}").contains("claimed by legacy destination ssh-host"),
            "leased={leased}: {refused:#}"
        );
        assert!(fx.db.spoke_assignment_for_execution("exec_1").unwrap().is_none());
    }
    // Nothing reached the old host, and the claimant keeps getting its adapter.
    assert!(fx.db.host_command_after(HOST, 0).unwrap().is_none());
    assert_eq!(fx.adapter("ssh-host", "exec_1").await.unwrap().host_id(), "ssh-host");
}

#[tokio::test]
async fn a_lease_held_on_another_host_is_never_routed_to_this_one() {
    let fx = Fixture::new().await;
    fx.serve_legacy();
    fx.ready(HOST);
    fx.legacy_execution("ssh-host", "exec_ssh", "ssh-lease");
    let refused = fx.adapter(HOST, "exec_ssh").await.err().expect("another host's lease");
    assert!(
        format!("{refused:#}").contains("claimed by legacy destination ssh-host"),
        "{refused:#}"
    );
    assert!(fx.db.spoke_assignment_for_execution("exec_ssh").unwrap().is_none());
    assert!(fx.legacy_calls().is_empty(), "no SSH run was started on the spoke host");
    // The host that holds the lease is the one that gets the legacy adapter.
    assert_eq!(fx.adapter("ssh-host", "exec_ssh").await.unwrap().host_id(), "ssh-host");
}

#[tokio::test]
async fn an_unused_reservation_is_retired_when_its_host_moves_off_the_spoke() {
    for transport in [HostTransport::LegacySsh, HostTransport::SpokePending] {
        let fx = Fixture::new().await;
        fx.serve_legacy();
        fx.ready(HOST);
        let old = fx.adapter(HOST, "exec_1").await.unwrap();
        fx.db.set_host_transport(HOST, transport).unwrap();
        // The execution never started, so it gets the legacy adapter instead of
        // a spoke adapter whose commands admission now denies.
        let adapter = fx.adapter(HOST, "exec_1").await.unwrap();
        assert!(adapter.lease_workspace("repo", "task", None, false, &[]).await.is_err());
        assert_eq!(fx.legacy_calls(), ["lease_workspace"], "{transport:?}");
        assert!(fx.db.spoke_assignment_for_execution("exec_1").unwrap().is_none());
        assert!(old.lease_workspace("repo", "task", None, false, &[]).await.is_err());
        assert!(fx.db.host_command_after(HOST, 0).unwrap().is_none());
        // A fresh adapter for the host (it has spoke history) must not route the
        // execution's other operations to the retired reservation.
        let fresh = fx.provider_adapter(HOST).await;
        assert!(fresh.reattach_events_forward("exec_1", "sock").await.unwrap());
        assert!(
            fx.legacy_calls().contains(&"reattach_events_forward:exec_1".to_owned()),
            "{transport:?}: {:?}",
            fx.legacy_calls()
        );
    }
}

#[tokio::test]
async fn a_pending_host_claim_yields_to_the_spoke_once_the_host_is_ready() {
    let fx = Fixture::new().await;
    fx.serve_legacy();
    fx.db.set_host_transport("pend", HostTransport::SpokePending).unwrap();
    // Nothing started over the legacy transport, so the claim made while the
    // spoke was pending must not keep the execution on SSH.
    fx.adapter("pend", "exec_p").await.unwrap();
    assert!(fx.db.spoke_assignment_for_execution("exec_p").unwrap().is_none());
    fx.ready("pend");
    fx.adapter("pend", "exec_p").await.unwrap();
    assert!(fx.db.spoke_assignment_for_execution("exec_p").unwrap().is_some());
}

#[tokio::test]
async fn a_spoke_owned_transcript_is_never_reported_as_engine_local() {
    let fx = Fixture::new().await;
    fx.serve_legacy();
    fx.ready(HOST);
    fx.adapter(HOST, "exec_1").await.unwrap();
    let unbound = fx.provider_adapter(HOST).await;
    // `Ok(None)` would send the caller to open this host-side path on the hub.
    let read = unbound.read_transcript_tail_bytes("/host/only/spoke.jsonl", 100).await;
    assert!(read.is_err(), "{read:?}");
    assert!(fx.legacy_calls().is_empty(), "{:?}", fx.legacy_calls());
}

#[tokio::test]
async fn recovery_on_the_old_spoke_host_crosses_the_stream_after_a_legacy_handoff() {
    let fx = Fixture::new().await;
    fx.serve_legacy();
    fx.ready(HOST);
    let adapter = fx.adapter(HOST, "exec_1").await.unwrap();
    let peer = fx
        .spoke(
            Box::new(|c| match workspace_kind(c) {
                Some(Kind::ForgetPreserved) => Some(ok(c, Some(workspace(c, json!(["preserved/exec_1"]))))),
                _ => standard(c),
            }),
            None,
            0,
        )
        .await;
    lease(&adapter).await;
    adapter.release_workspace("lease-1").await.unwrap();
    // A legacy destination on another host now holds the execution.
    fx.adapter("ssh-host", "exec_1").await.unwrap();
    assert_eq!(
        fx.db.legacy_destination_host("exec_1").unwrap().as_deref(),
        Some("ssh-host")
    );

    let fresh = fx.provider_adapter(HOST).await;
    let record = ExecutionBookmark::builder()
        .execution_id("exec_1")
        .repo_path("/spoke/repo".into())
        .host_id(HOST)
        .build();
    assert_eq!(
        fresh
            .forget_preserved_references(&record, PreservedScope::Tip)
            .await
            .unwrap(),
        ["preserved/exec_1"]
    );
    assert!(
        peer.commands()
            .iter()
            .any(|c| workspace_kind(c) == Some(Kind::ForgetPreserved))
    );
    // New work is still fenced.
    assert!(adapter.lease_workspace("repo", "task", None, false, &[]).await.is_err());
}

#[tokio::test]
async fn overlapping_stable_requests_share_one_command_and_never_report_not_sent() {
    while_frozen(async {
        let fx = Fixture::with(short(2000)).await;
        fx.ready(HOST);
        let adapter = fx.adapter(HOST, "exec_1").await.unwrap();
        let peer = fx
            .spoke(
                Box::new(|c| match &c.body {
                    // The stop is held back so both calls are in flight together.
                    Some(command::Body::Stop(_)) => None,
                    _ => standard(c),
                }),
                None,
                0,
            )
            .await;
        lease(&adapter).await;
        spawn(&adapter).await.unwrap();
        let grace = Duration::from_millis(100);
        let calls: Vec<_> = (0..2)
            .map(|_| {
                let adapter = Arc::clone(&adapter);
                tokio::spawn(async move { adapter.stop_worker("exec_1", grace).await })
            })
            .collect();
        // The first call has stored and sent its stop, and the second is positively
        // waiting on it at the keyed serialization boundary: only then is the stop
        // answered, so the overlap is certain rather than assumed.
        until("both stop calls reach the serialization boundary", || {
            peer.commands()
                .iter()
                .any(|c| matches!(c.body, Some(command::Body::Stop(_))))
                && fx.provider.stable_callers() >= 2
        })
        .await;
        let stops: Vec<_> = peer
            .commands()
            .into_iter()
            .filter(|c| matches!(c.body, Some(command::Body::Stop(_))))
            .collect();
        assert_eq!(stops.len(), 1, "{stops:?}");
        peer.answer_late(&stops[0], ok(&stops[0], Some(pane(PaneLife::Exited))))
            .await;
        for call in calls {
            let outcome = call.await.unwrap().unwrap();
            assert!(matches!(outcome, ControlOutcome::Delivered(_)), "{outcome:?}");
        }
    })
    .await;
}

#[tokio::test]
async fn a_ready_host_still_lists_the_leases_of_legacy_runs() {
    let fx = Fixture::new().await;
    fx.serve_legacy();
    fx.ready(HOST);
    let unbound = fx.provider_adapter(HOST).await;
    let _peer = fx
        .spoke(
            Box::new(|c| match workspace_kind(c) {
                Some(Kind::ListWorkspaces) => Some(ok(c, Some(workspace(c, json!([]))))),
                _ => standard(c),
            }),
            None,
            0,
        )
        .await;
    // No legacy run holds a lease: only the spoke is asked.
    assert!(unbound.list_workspaces().await.unwrap().is_empty());
    assert!(fx.legacy_calls().is_empty());

    // An SSH run still holds one, so it must stay visible to the callers that
    // read an unlisted lease as already released.
    fx.legacy_execution(HOST, "exec_ssh", "ssh-lease");
    let listed = unbound.list_workspaces().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].lease_id.as_deref(), Some("ssh-lease"));
    assert_eq!(fx.legacy_calls(), ["list_workspaces"]);
}

#[tokio::test]
async fn an_execution_that_started_over_ssh_is_not_given_a_spoke_assignment() {
    let fx = Fixture::new().await;
    fx.serve_legacy();
    fx.ready(HOST);
    fx.legacy_execution(HOST, "exec_ssh", "ssh-lease");
    let adapter = fx.adapter(HOST, "exec_ssh").await.unwrap();
    assert_eq!(adapter.host_id(), HOST);
    assert!(fx.db.spoke_assignment_for_execution("exec_ssh").unwrap().is_none());
    // A fresh execution on the same host still gets the spoke.
    fx.adapter(HOST, "exec_new").await.unwrap();
    assert!(fx.db.spoke_assignment_for_execution("exec_new").unwrap().is_some());
}

#[tokio::test]
async fn recovery_for_a_resolved_spoke_run_crosses_the_stream_after_the_host_returns_to_ssh() {
    let fx = Fixture::new().await;
    fx.serve_legacy();
    fx.ready(HOST);
    let adapter = fx.adapter(HOST, "exec_1").await.unwrap();
    let peer = fx
        .spoke(
            Box::new(|c| match workspace_kind(c) {
                Some(Kind::ForgetPreserved) => Some(ok(c, Some(workspace(c, json!(["preserved/exec_1"]))))),
                _ => standard(c),
            }),
            None,
            0,
        )
        .await;
    lease(&adapter).await;
    adapter.release_workspace("lease-1").await.unwrap();
    fx.db.set_host_transport(HOST, HostTransport::LegacySsh).unwrap();

    let fresh = fx.provider_adapter(HOST).await;
    let record = ExecutionBookmark::builder()
        .execution_id("exec_1")
        .repo_path("/spoke/repo".into())
        .host_id(HOST)
        .build();
    assert_eq!(
        fresh
            .forget_preserved_references(&record, PreservedScope::Tip)
            .await
            .unwrap(),
        ["preserved/exec_1"]
    );
    assert!(
        peer.commands()
            .iter()
            .any(|c| workspace_kind(c) == Some(Kind::ForgetPreserved))
    );
    assert!(fx.legacy_calls().is_empty(), "{:?}", fx.legacy_calls());
}

#[tokio::test]
async fn structured_positioning_refusal_survives_the_spoke_transport() {
    let fx = Fixture::new().await;
    fx.ready(HOST);
    let adapter = fx.adapter(HOST, "exec_1").await.unwrap();
    let peer = fx
        .spoke(
            Box::new(|c| {
                if workspace_kind(c) == Some(Kind::GotoPr) {
                    let error = boss_host_execution::cube::CubeCliError {
                        host: HOST.into(),
                        exit_code: Some(2),
                        stdout: String::new(),
                        stderr: json!({"error_kind":"workspace_positioning_refused",
                    "retryable":false,"error":"preserve abc123 before positioning def456"})
                        .to_string(),
                    };
                    let mut result = refused(c, ResultCode::Rejected, "positioning refused");
                    result.value = Some(workspace(c, serde_json::to_value(error).unwrap()));
                    Some(result)
                } else {
                    standard(c)
                }
            }),
            None,
            0,
        )
        .await;
    lease(&adapter).await;
    let error = adapter.goto_workspace(Path::new(PATH), 42).await.unwrap_err();
    let typed = error.downcast_ref::<boss_host_execution::cube::CubeCliError>().unwrap();
    assert!(typed.positioning_refused());
    assert_eq!(typed.host, HOST);
    assert!(typed.detail().contains("abc123"));
    peer.disconnect();
}

#[tokio::test]
async fn spoke_ready_host_cleans_the_legacy_store_and_gcs_through_the_provider() {
    let fx = Fixture::new().await;
    fx.ready(HOST);
    fx.serve_legacy();
    let adapter = fx.provider_adapter(HOST).await;
    adapter.cleanup_legacy_store(Path::new("/ssh/repo"), &[]).await.unwrap();
    adapter.gc_cube_repo("repo").await.unwrap();
    let calls = fx.legacy_calls();
    assert!(calls.iter().any(|call| call == "cleanup_legacy_store"), "{calls:?}");
    assert!(calls.iter().any(|call| call == "gc_cube_repo:repo"), "{calls:?}");
}

fn run_of(fx: &Fixture) -> boss_protocol_spoke::v1::Run {
    let assignment = fx.db.spoke_assignment_for_execution("exec_1").unwrap().unwrap();
    boss_protocol_spoke::v1::Run {
        execution_id: assignment.execution_id,
        run_id: assignment.run_id,
        assignment_generation: assignment.assignment_generation,
        spawn_token: assignment.spawn_token,
    }
}

fn artifact(
    kind: boss_protocol_spoke::v1::ArtifactKind,
    whole: &[u8],
    output_kind: &str,
) -> boss_protocol_spoke::v1::ArtifactChunk {
    use sha2::{Digest, Sha256};
    let digest: String = Sha256::digest(whole).iter().map(|b| format!("{b:02x}")).collect();
    boss_protocol_spoke::v1::ArtifactChunk {
        artifact_id: format!("{}:{digest}", kind as i32),
        kind: kind as i32,
        offset: 0,
        data: whole.to_vec(),
        sha256: Sha256::digest(whole).to_vec(),
        eof: true,
        total_bytes: whole.len() as u64,
        metadata_json: format!(r#"{{"output_kind":"{output_kind}"}}"#).into_bytes(),
    }
}

#[tokio::test]
async fn a_spoke_runs_transcript_log_and_structured_output_are_answered_from_hub_custody() {
    use boss_protocol_spoke::v1::ArtifactKind;
    use boss_spoke_custody::{Custody, Source};
    use sha2::{Digest, Sha256};

    // Custody routing needs a healthy lease; it does not exercise command timeouts.
    let fx = Fixture::new().await;
    fx.serve_legacy();
    fx.ready(HOST);
    let adapter = fx.adapter(HOST, "exec_1").await.unwrap();
    let unbound = fx.provider_adapter(HOST).await;
    let _peer = fx.spoke(Box::new(standard), None, 0).await;
    lease(&adapter).await;

    let dir = tempfile::tempdir().unwrap();
    let custody = Arc::new(Custody::new((*fx.db).clone(), dir.path().join("custody")));
    let run = run_of(&fx);
    let source = |sequence| Source {
        host_id: HOST,
        run: &run,
        sequence,
    };
    let destination = dir.path().join("out").join("exec_1.pr-url.json");
    let kind = StructuredOutputKind::PrUrl;
    let before = fx.legacy_calls().len();

    // Before custody is installed nothing is claimed.
    assert!(unbound.read_worker_log_tail(PATH, 10).await.unwrap().is_none());
    assert!(matches!(
        unbound
            .collect_structured_output("exec_1", kind, &destination)
            .await
            .unwrap(),
        CollectOutcome::NotAvailable
    ));
    fx.provider.install_custody(custody.clone());

    // The transcript: read by the path the run records, which custody owns.
    let data = b"{\"line\":1}\n{\"line\":2}\n";
    custody
        .apply_transcript(
            &source(1),
            &boss_protocol_spoke::v1::TranscriptDelta {
                generation: "0-1".into(),
                offset: 0,
                data: data.to_vec(),
                sha256: Sha256::digest(data).to_vec(),
                eof: false,
            },
        )
        .unwrap();
    let (held, _) = custody.latest_transcript("exec_1").unwrap().unwrap();
    let path = held.path.to_string_lossy().into_owned();
    assert_eq!(
        unbound.read_transcript_tail_bytes(&path, 11).await.unwrap().as_deref(),
        Some("{\"line\":2}\n")
    );
    // A path on the host, or one under the custody root custody did not write,
    // is still not opened on the hub.
    assert!(
        unbound
            .read_transcript_tail_bytes("/host/only/spoke.jsonl", 10)
            .await
            .is_err()
    );
    let stray = held.path.with_file_name("stray.jsonl");
    std::fs::write(&stray, b"not recorded").unwrap();
    assert!(
        unbound
            .read_transcript_tail_bytes(&stray.to_string_lossy(), 10)
            .await
            .is_err()
    );

    // The worker log is an artifact the spoke may have sent.
    assert!(unbound.read_worker_log_tail(PATH, 10).await.unwrap().is_none());
    custody
        .apply_artifact(&source(2), &artifact(ArtifactKind::WorkerLog, b"boot ok\nready\n", ""))
        .unwrap();
    assert_eq!(
        unbound.read_worker_log_tail(PATH, 6).await.unwrap().as_deref(),
        Some("ready\n")
    );

    // Structured output: absent, then bad, then good, each as the right outcome.
    assert!(matches!(
        unbound
            .collect_structured_output("exec_1", kind, &destination)
            .await
            .unwrap(),
        CollectOutcome::NotAvailable
    ));
    custody
        .apply_artifact(&source(3), &artifact(ArtifactKind::PrUrl, br#"{"pr_url":" "}"#, ""))
        .unwrap();
    assert!(
        matches!(
            unbound.collect_structured_output("exec_1", kind, &destination).await.unwrap(),
            CollectOutcome::Failed(reason) if reason.contains("no URL")
        ),
        "an output that is positively bad is not 'not available'"
    );
    assert!(!destination.exists());
    custody
        .apply_artifact(
            &source(4),
            &artifact(
                ArtifactKind::PrUrl,
                br#"{"pr_url":"https://github.com/o/r/pull/1"}"#,
                "",
            ),
        )
        .unwrap();
    assert!(matches!(
        unbound
            .collect_structured_output("exec_1", kind, &destination)
            .await
            .unwrap(),
        CollectOutcome::Collected
    ));
    assert_eq!(
        std::fs::read_to_string(&destination).unwrap(),
        r#"{"pr_url":"https://github.com/o/r/pull/1"}"#
    );
    assert_eq!(
        fx.legacy_calls().len(),
        before,
        "a spoke run reached the legacy transport"
    );
}
