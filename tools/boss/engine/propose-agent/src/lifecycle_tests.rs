//! [`execute_propose_run`] against a fake PID registry and fake `claude`
//! programs.

use std::sync::mpsc;

use super::*;

type OnRegister = Box<dyn Fn(&str) + Send + Sync>;

#[derive(Clone, Default)]
struct FakePids {
    live: Arc<Mutex<HashMap<String, Vec<libc::pid_t>>>>,
    registered: Arc<Mutex<Vec<String>>>,
    on_register: Arc<Mutex<Option<OnRegister>>>,
}

impl FakePids {
    fn on_register(&self, hook: impl Fn(&str) + Send + Sync + 'static) {
        *self.on_register.lock().unwrap() = Some(Box::new(hook));
    }

    fn assert_registered_then_forgotten(&self, run_id: &str) {
        assert_eq!(*self.registered.lock().unwrap(), [run_id.to_owned()]);
        assert!(self.live.lock().unwrap().is_empty(), "PIDs left registered");
    }
}

impl RunPidRegistry for FakePids {
    fn register_pid(&self, pid: libc::pid_t, run_id: &str) {
        self.live
            .lock()
            .unwrap()
            .entry(run_id.to_owned())
            .or_default()
            .push(pid);
        self.registered.lock().unwrap().push(run_id.to_owned());
        if let Some(hook) = self.on_register.lock().unwrap().as_ref() {
            hook(run_id);
        }
    }

    fn forget_run_pids(&self, run_id: &str) {
        self.live.lock().unwrap().remove(run_id);
    }
}

const ASSISTANT_LINE: &str = r#"{"type":"assistant","message":{"id":"msg_1","model":"claude-sonnet-5-5","usage":{"input_tokens":75,"output_tokens":12,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}}"#;

struct Harness {
    dir: tempfile::TempDir,
    runs: ProposeRunRegistry,
    pids: FakePids,
}

impl Harness {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
            runs: ProposeRunRegistry::new(),
            pids: FakePids::default(),
        }
    }

    fn ticket(&self) -> ProposeRunTicket<String> {
        self.runs
            .register(ProposalKind::FindingDecision, "task_owner", |raw| Ok(raw.to_owned()))
    }

    /// A request for a `claude` that prints [`ASSISTANT_LINE`] and then runs `tail`.
    fn request(&self, tail: &str, deadline: Duration) -> ProposeAgentRequest {
        let claude = self.dir.path().join("fake-claude");
        fs::write(
            &claude,
            format!("#!/bin/sh\nprintf '%s\\n' '{ASSISTANT_LINE}'\n{tail}\n"),
        )
        .unwrap();
        fs::set_permissions(&claude, fs::Permissions::from_mode(0o755)).unwrap();
        ProposeAgentRequest::builder()
            .claude_program(claude)
            .boss_binary(self.dir.path().join("fake-boss"))
            .socket_path(self.dir.path().join("engine.sock"))
            .run_id("replaced-by-the-ticket")
            .allowed_subcommand("finding-decision")
            .system_prompt("sys")
            .user_prompt("usr")
            .input_json(json!({}))
            .deadline(deadline)
            .build()
    }

    /// Submit a proposal as soon as the child is registered.
    fn submit_on_register(&self) {
        let runs = self.runs.clone();
        self.pids.on_register(move |run_id| {
            runs.submit(run_id, ProposalKind::FindingDecision, "answer")
                .unwrap()
                .unwrap();
        });
    }
}

fn assert_recovered(calls: &[ObservedModelCall]) {
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].call_id, "msg_1");
    assert_eq!(calls[0].usage.as_ref().unwrap().input_tokens, 75);
}

#[tokio::test]
async fn an_accepted_proposal_is_returned_and_the_pid_forgotten() {
    let harness = Harness::new();
    harness.submit_on_register();
    let ticket = harness.ticket();
    let run_id = ticket.run_id().to_owned();

    let run = execute_propose_run(
        &harness.pids,
        ticket,
        harness.request("exit 0", Duration::from_secs(30)),
    )
    .await;

    assert_eq!(run.accepted.unwrap(), "answer");
    assert_recovered(&run.calls);
    harness.pids.assert_registered_then_forgotten(&run_id);
    assert_eq!(harness.runs.allowed_kind(&run_id), None);
}

#[tokio::test]
async fn a_run_without_a_proposal_fails_and_the_pid_is_forgotten() {
    let harness = Harness::new();
    let ticket = harness.ticket();
    let run_id = ticket.run_id().to_owned();

    let run = execute_propose_run(
        &harness.pids,
        ticket,
        harness.request("exit 3", Duration::from_secs(30)),
    )
    .await;

    let error = run.accepted.unwrap_err().to_string();
    assert!(error.contains("without an accepted proposal"), "{error}");
    assert_recovered(&run.calls);
    harness.pids.assert_registered_then_forgotten(&run_id);
}

#[tokio::test]
async fn a_timed_out_run_keeps_its_usage_and_the_pid_is_forgotten() {
    let harness = Harness::new();
    let ticket = harness.ticket();
    let run_id = ticket.run_id().to_owned();

    let run = execute_propose_run(
        &harness.pids,
        ticket,
        harness.request("sleep 60", Duration::from_secs(2)),
    )
    .await;

    let error = run.accepted.unwrap_err().to_string();
    assert!(error.contains("timed out"), "{error}");
    assert_recovered(&run.calls);
    harness.pids.assert_registered_then_forgotten(&run_id);
}

#[tokio::test]
async fn an_accepted_proposal_wins_over_a_timeout() {
    let harness = Harness::new();
    harness.submit_on_register();
    let ticket = harness.ticket();
    let run_id = ticket.run_id().to_owned();

    let run = execute_propose_run(
        &harness.pids,
        ticket,
        harness.request("sleep 60", Duration::from_secs(2)),
    )
    .await;

    assert_eq!(run.accepted.unwrap(), "answer");
    assert_recovered(&run.calls);
    harness.pids.assert_registered_then_forgotten(&run_id);
}

/// The runner stalls past the deadline and teardown margin, so it never returns
/// a report and the calls can only come from the captured stdout.
#[tokio::test]
async fn a_cancelled_runner_still_yields_the_captured_calls() {
    let harness = Harness::new();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let (release, stalled) = mpsc::channel::<()>();
    let stalled = Mutex::new(stalled);
    let output = Arc::clone(&captured);
    harness.pids.on_register(move |_| {
        // The stalled runner is not reading the child yet, so stand in for it.
        output.lock().unwrap().extend_from_slice(ASSISTANT_LINE.as_bytes());
        let _ = stalled.lock().unwrap().recv();
    });
    let ticket = harness.ticket();
    let run_id = ticket.run_id().to_owned();
    let mut request = harness.request("sleep 60", Duration::from_millis(100));
    request.partial_stdout = Some(captured);

    let run = execute_propose_run(&harness.pids, ticket, request).await;
    drop(release);

    let error = run.accepted.unwrap_err().to_string();
    assert!(error.contains("teardown margin"), "{error}");
    assert_recovered(&run.calls);
    harness.pids.assert_registered_then_forgotten(&run_id);
}

#[test]
fn reported_usage_carries_the_cache_split_only_when_known() {
    let call = |split_known| ObservedModelCall {
        call_id: "msg_1".to_owned(),
        resolved_model: Some("claude-sonnet-5-5".to_owned()),
        usage: Some(
            MessageUsage::builder()
                .input_tokens(1)
                .output_tokens(2)
                .cache_read_tokens(3)
                .cache_creation_tokens(9)
                .cache_creation_5m_tokens(4)
                .cache_creation_1h_tokens(5)
                .cache_creation_ttl_split_known(split_known)
                .build(),
        ),
    };

    let known = call(true).to_reported_usage();
    assert_eq!(known.cache_creation_5m_tokens, Some(4));
    assert_eq!(known.cache_creation_1h_tokens, Some(5));

    let unknown = call(false).to_reported_usage();
    assert_eq!(unknown.cache_creation_tokens, Some(9));
    assert_eq!(unknown.cache_creation_5m_tokens, None);
    assert_eq!(unknown.cache_creation_1h_tokens, None);
}
