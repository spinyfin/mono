use super::*;

#[tokio::test]
async fn restarted_unfinished_launches_keep_reconciling_every_reply_shape() {
    // The clock stays held for the whole test and the fixture's liveness pulse
    // cannot fire, so only the explicit advances below expire a command.
    while_frozen(async {
        for shape in ["unknown", "indeterminate", "late_ok", "unconfirmed_stop"] {
            let fx = Fixture::with(short(300)).await;
            let env = env(&fx, 1).await;
            let execution = triage(&fx, &env, shape);
            if shape == "unconfirmed_stop" {
                fx.signals.0.store(false, Ordering::SeqCst);
            }
            let peer = fx
                .spoke(
                    Box::new(move |c| match &c.body {
                        Some(command::Body::Spawn(_)) => match shape {
                            "unknown" => Some(refused(c, ResultCode::Unknown, "unknown spawn")),
                            "indeterminate" => Some(ok(c, Some(pane(PaneLife::Indeterminate)))),
                            "late_ok" => None,
                            _ => answer(c),
                        },
                        Some(command::Body::Adopt(_)) => {
                            Some(refused(c, ResultCode::OutcomeUncertain, "cannot observe"))
                        }
                        Some(command::Body::Stop(_)) => None,
                        _ => answer(c),
                    }),
                    None,
                    0,
                )
                .await;
            env.coordinator.kick();
            until("the spawn to be stored", || {
                peer.commands()
                    .iter()
                    .any(|c| matches!(c.body, Some(command::Body::Spawn(_))))
            })
            .await;
            if shape == "unknown" || shape == "indeterminate" {
                until("attention to open", || attention_open(&fx, &execution.id)).await;
            } else if shape == "unconfirmed_stop" {
                // Finish the answered spawn before allowing the intentionally
                // missing prompt/Stop evidence to consume its deadlines.
                until("the answered spawn's pane pid", || {
                    fx.db.open_spoke_assignment_for_pane_pid(HOST, 4242).unwrap().is_some()
                })
                .await;
            }
            // Only the unanswered `late_ok` spawn and the unconfirmed stop still
            // owe a deadline; advance virtual time just for those.
            until_elapsed("the unanswered command to park with attention", || {
                attention_open(&fx, &execution.id)
            })
            .await;
            until_async("the parked driver to release its pool slot", || async {
                env.pool.busy_count().await == 0
            })
            .await;
            let (next, pool) = restarted_with_pool(&fx, &env.coordinator, 1).await;
            if shape == "late_ok" {
                until("the spawn to be stored again", || {
                    peer.commands()
                        .iter()
                        .any(|c| matches!(c.body, Some(command::Body::Spawn(_))))
                })
                .await;
                let spawn = peer
                    .commands()
                    .into_iter()
                    .find(|c| matches!(c.body, Some(command::Body::Spawn(_))))
                    .unwrap();
                peer.answer_late(&spawn, answer(&spawn).unwrap()).await;
                until("the late spawn answer to be recorded", || {
                    fx.db.host_command_result(HOST, &spawn.command_id).unwrap().is_some()
                })
                .await;
            }
            assert!(fx.db.spoke_assignment_needs_recovery(&execution.id).unwrap());
            let prompt_checks = fx.signals.1.load(Ordering::SeqCst);
            let stops = fx.stop_submissions.load(Ordering::SeqCst);
            // Complete adapter construction and driver installation without burning
            // the sweep-item timeout while blocking database work is pending.
            next.reconcile_ended_in_doubt_spokes().await;
            if shape == "unconfirmed_stop" {
                until("the resumed driver to check the prompt", || {
                    fx.signals.1.load(Ordering::SeqCst) > prompt_checks
                })
                .await;
                assert_eq!(pool.busy_count().await, 1, "the resumed driver owns a slot");
                // The resumed driver has reached prompt confirmation. Expire
                // that missing evidence, then observe its unanswered Stop retry
                // before expiring the Stop deadline. The sweep is already over.
                // Cross each 300 ms deadline by a timer tick (50 ms), rather
                // than stopping exactly on Tokio's rounded timer boundary.
                tokio::time::advance(Duration::from_millis(350)).await;
                until("the resumed driver to resubmit Stop", || {
                    fx.stop_submissions.load(Ordering::SeqCst) > stops
                })
                .await;
                tokio::time::advance(Duration::from_millis(350)).await;
                until_async("the resumed driver to release its pool slot", || async {
                    pool.busy_count().await == 0
                })
                .await;
            }
            if shape == "late_ok" {
                until("the late-answered launch to settle", || {
                    fx.db.prompt_acceptance_recorded(&execution.id).unwrap() && !attention_open(&fx, &execution.id)
                })
                .await;
                assert!(!fx.db.active_run_ids_for_execution(&execution.id).unwrap().is_empty());
                assert!(!fx.db.spoke_assignment_needs_recovery(&execution.id).unwrap());
            } else {
                // The sweep starts a driver asynchronously. Its reclaimed slot
                // is released only after that driver parks the uncertain launch.
                until_async("the resumed driver to release its pool slot", || async {
                    pool.busy_count().await == 0
                })
                .await;
                assert!(attention_open(&fx, &execution.id), "{shape}");
                assert!(fx.db.spoke_assignment_needs_recovery(&execution.id).unwrap(), "{shape}");
            }
            assert_never_failed(&fx, &execution.id);
            next.abort_driving_runs();
        }
    })
    .await;
}

#[tokio::test]
async fn terminal_release_in_flight_is_retried_without_a_stop() {
    while_frozen(async {
        let fx = Fixture::with(short(300)).await;
        let env = env(&fx, 1).await;
        let execution = triage(&fx, &env, "release in flight");
        let peer = fx
            .spoke(
                Box::new(|c| {
                    if matches!(&c.body, Some(command::Body::Workspace(op))
                        if op.kind == i32::from(WorkspaceKind::Release))
                    {
                        None
                    } else if matches!(c.body, Some(command::Body::Adopt(_))) {
                        Some(ok(c, Some(pane(PaneLife::Alive))))
                    } else {
                        answer(c)
                    }
                }),
                None,
                0,
            )
            .await;
        env.coordinator.kick();
        until("launch confirmed", || {
            fx.db.open_spoke_assignment_for_pane_pid(HOST, 4242).unwrap().is_some()
                && fx.db.prompt_acceptance_recorded(&execution.id).unwrap()
        })
        .await;
        assert!(!fx.db.active_run_ids_for_execution(&execution.id).unwrap().is_empty());
        fx.db
            .connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET status = ?1 WHERE id = ?2",
                ["completed", &execution.id],
            )
            .unwrap();
        let adapter = fx.adapter(HOST, &execution.id).await.unwrap();
        let release = expire_after_stored(
            "release command stored",
            || released(&peer.commands()),
            Duration::from_millis(300),
            adapter.release_workspace("lease-1"),
        )
        .await;
        expire_after_stored(
            "sweep release retry wait armed",
            || fx.provider.command_waits_for("release") >= 1,
            Duration::from_millis(300),
            env.coordinator.reconcile_ended_in_doubt_spokes(),
        )
        .await;
        assert!(!stopped(&peer.commands()), "sweep must not stop during normal release");
        assert!(release.is_err(), "unanswered release stays pending");
        assert!(
            !fx.db
                .spoke_assignment_for_execution(&execution.id)
                .unwrap()
                .unwrap()
                .resolved
        );
    })
    .await;
}
