// First-CI watcher behaviour: publication hook, superseded heads, restart re-arm and the kill switch.

use super::*;

/// A probe whose only answer is the checks GitHub recorded for one commit.
struct CommitChecksProbe {
    sha: &'static str,
    checks: CiChecks,
}

#[async_trait]
impl MergeProbe for CommitChecksProbe {
    async fn probe(&self, _url: &str) -> anyhow::Result<PrLifecycleProbe> {
        Err(anyhow::anyhow!("only the commit lookup is scripted"))
    }

    async fn probe_commit_ci(&self, _pr_url: &str, sha: &str) -> anyhow::Result<Option<CiChecks>> {
        Ok((sha == self.sha).then(|| self.checks.clone()))
    }
}

async fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(5);
    while !done() {
        assert!(tokio::time::Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(tokio::time::Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn a_first_head_superseded_before_any_observation_still_records_its_failure() {
    let failed = CiChecks {
        checks: vec![ci_leaf(
            "build",
            CheckRole::Ci,
            LeafVerdict::Fail {
                conclusion: "FAILURE".into(),
            },
            true,
        )],
        completeness: CiCompleteness::Complete,
        required_status: OpenPrCiStatus::Failing { failures: Vec::new() },
    };
    let probe = Arc::new(CommitChecksProbe {
        sha: CHECKS_HEAD,
        checks: failed,
    });
    let fx = PrFixture::new_with_probe(Some(probe));
    open_family_ledger(&fx);
    let state = &fx.server_state;
    let interest = state.ci_observations.subscribe(&fx.pr_url);

    state.ci_observations.announce_head(&fx.pr_url, CHECKS_HEAD);
    pr_status::record_first_head_publication(state, &fx.execution_id, CHECKS_HEAD, Some(&fx.pr_url));
    // The worker pushes a fix before the engine has seen any result for the
    // first head.
    state.ci_observations.announce_head(&fx.pr_url, CHECKS_HEAD_NEW);
    pr_status::record_first_head_publication(state, &fx.execution_id, CHECKS_HEAD_NEW, Some(&fx.pr_url));

    wait_for("the first head's failure to be recorded", || {
        family_ledger(&fx).1.is_some()
    })
    .await;
    assert_eq!(
        family_ledger(&fx),
        (Some(CHECKS_HEAD.to_owned()), Some("fail".to_owned()))
    );

    // The fix then passes: the recorded first result stands.
    publish_for(
        state,
        &fx.pr_url,
        settled_probe(
            &fx.pr_url,
            CHECKS_HEAD_NEW,
            OpenPrCiStatus::Clean,
            vec![ci_leaf("build", CheckRole::Ci, LeafVerdict::Pass, true)],
        ),
    );
    assert_eq!(family_ledger(&fx).1.as_deref(), Some("fail"));
    drop(interest);
}

#[tokio::test]
async fn a_restart_rearms_the_watch_for_a_first_head_with_no_result() {
    let fx = PrFixture::new();
    open_family_ledger(&fx);
    let state = &fx.server_state;
    fx.server_state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE pr_family_outcomes SET first_head = ?2 WHERE work_item_id = ?1",
            rusqlite::params![fx.task_id, CHECKS_HEAD],
        )
        .unwrap();
    assert!(state.ci_observations.interested_urls().is_empty());

    pr_status::rearm_first_ci_watch(state);
    wait_for("the re-armed watcher to subscribe", || {
        state.ci_observations.interested_urls().contains(&fx.pr_url)
    })
    .await;
    publish_for(
        state,
        &fx.pr_url,
        failing_with_check_still_running(&fx.pr_url, CHECKS_HEAD),
    );
    wait_for("the re-armed watcher to record the failure", || {
        family_ledger(&fx).1.is_some()
    })
    .await;
    assert_eq!(
        family_ledger(&fx),
        (Some(CHECKS_HEAD.to_owned()), Some("fail".to_owned()))
    );
}

#[tokio::test]
async fn turning_the_watch_flag_off_stops_a_running_watcher() {
    let fx = PrFixture::new();
    open_family_ledger(&fx);
    let state = &fx.server_state;
    state.work_db.pin_family_first_head(&fx.task_id, CHECKS_HEAD).unwrap();
    let watcher = tokio::spawn({
        let state = state.clone();
        let (task_id, pr_url) = (fx.task_id.clone(), fx.pr_url.clone());
        async move {
            pr_status::watch_first_ci(
                &state,
                &task_id,
                &pr_url,
                CHECKS_HEAD,
                std::time::Duration::from_millis(20),
            )
            .await
        }
    });
    wait_for("the watcher to subscribe", || {
        state.ci_observations.interested_urls().contains(&fx.pr_url)
    })
    .await;

    state
        .feature_flags
        .set(boss_feature_flags::FAMILY_FIRST_CI_WATCH_FLAG, false)
        .unwrap();
    tokio::time::timeout(tokio::time::Duration::from_secs(5), watcher)
        .await
        .expect("the watcher must notice the flag within its recheck interval")
        .unwrap();
    assert!(
        !state.ci_observations.interested_urls().contains(&fx.pr_url),
        "the watcher must release its CI interest"
    );
}

/// The command a worker's `cube pr create` / `cube pr update` ran, as the hook
/// reports it once it has finished.
fn cube_pr_event(
    execution_id: &str,
    command: &str,
    output: &str,
) -> boss_engine_runtime::events_socket::IncomingHookEvent {
    boss_engine_runtime::events_socket::IncomingHookEvent::for_test(
        boss_protocol::WorkerEvent::PostToolUse {
            session_id: "sess".into(),
            tool_name: "Bash".into(),
            tool_input: json!({ "command": command }),
            tool_response: json!({ "stdout": output, "stderr": "" }),
        },
        Some(execution_id.to_owned()),
        None,
    )
}

/// A fixture whose bound PR is in the repository its execution works on, so
/// the hook accepts the PR URL it prints.
fn publishing_fixture() -> (PrFixture, String) {
    let fx = PrFixture::new();
    let url = "https://github.com/spinyfin/mono/pull/901".to_owned();
    fx.server_state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET repo_remote_url = 'git@github.com:spinyfin/mono.git' WHERE id = ?1",
            rusqlite::params![fx.execution_id],
        )
        .unwrap();
    open_family_ledger(&fx);
    // The hook dispatcher only fans a worker's events out for a registered slot.
    fx.server_state.worker_registry.register_run_slot(&fx.execution_id, 1);
    fx.server_state
        .feature_flags
        .set("work_item_history_plain_timeline", false)
        .unwrap();
    (fx, url)
}

#[tokio::test]
async fn a_cube_pr_create_event_pins_the_first_head_and_starts_the_watch() {
    let (fx, url) = publishing_fixture();
    let state = &fx.server_state;
    let event = cube_pr_event(
        &fx.execution_id,
        "cube pr create --branch b --title t --body-file f",
        &format!("{url}\nhead {CHECKS_HEAD}\n"),
    );

    dispatch_live_worker_state(state, &event).await;

    assert_eq!(family_ledger(&fx), (Some(CHECKS_HEAD.to_owned()), None));
    wait_for("the publication to subscribe the PR's CI interest", || {
        state.ci_observations.interested_urls().contains(&url)
    })
    .await;
}

#[tokio::test]
async fn a_publication_that_pushed_nothing_pins_nothing() {
    let outputs = |url: &str| {
        [
            format!("{url}\nhead {CHECKS_HEAD}\nnothing pushed\n"),
            format!(r#"{{"action":"already_exists","url":"{url}","number":901,"head":"{CHECKS_HEAD}"}}"#),
        ]
    };
    for output in outputs("https://github.com/spinyfin/mono/pull/901") {
        let (fx, url) = publishing_fixture();
        let state = &fx.server_state;
        let event = cube_pr_event(
            &fx.execution_id,
            "cube pr create --branch b --title t --body-file f",
            &output,
        );

        dispatch_live_worker_state(state, &event).await;
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        assert_eq!(family_ledger(&fx), (None, None), "output: {output}");
        assert!(
            !state.ci_observations.interested_urls().contains(&url),
            "output: {output}"
        );
    }
}
