//! Split out of `completion.rs`'s `#[cfg(test)] mod tests`.
//! Test functions only; shared fixtures, stubs, and helpers live
//! in the parent [`super`] module (`completion/tests.rs`).

use super::*;
use boss_work_db::WorkDbTestCreators;

#[test]
fn parse_repo_slug_handles_ssh_https_and_trailing_dotgit() {
    assert_eq!(
        parse_repo_slug("git@github.com:spinyfin/mono.git").unwrap(),
        "spinyfin/mono",
    );
    assert_eq!(
        parse_repo_slug("https://github.com/spinyfin/mono.git").unwrap(),
        "spinyfin/mono",
    );
    assert_eq!(
        parse_repo_slug("https://github.com/spinyfin/mono").unwrap(),
        "spinyfin/mono",
    );
    assert_eq!(
        parse_repo_slug("https://github.com/spinyfin/mono/").unwrap(),
        "spinyfin/mono",
    );
    // Anything not on github.com is rejected — we don't have a
    // generic resolver for self-hosted GitHub Enterprise yet, so
    // surfacing an explicit error keeps the failure mode obvious.
    assert!(parse_repo_slug("git@gitlab.com:foo/bar.git").is_err());
    assert!(parse_repo_slug("https://github.com/spinyfin").is_err());
}

/// AI #5 (incident 001): when the `detect_pr_cold_fallback` feature
/// flag is OFF the cold-path fallback must not call the detector
/// even for a `waiting_human` execution with an empty staged-URL
/// cache. The outcome is the new quiet `FallbackDisabledByFlag`,
/// no probe gets queued, the work item stays at its pre-Stop
/// state, and the lease/pane are NOT torn down — the human is
/// the next actor.
#[tokio::test]
async fn on_stop_skips_detector_when_feature_flag_is_off() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _product_id, chore_id, execution_id) = fixture(workspace.path());
    // Detector wired with a deliberately-wrong URL so any
    // accidental fall-through would surface as a wrong pr_url on
    // the chore.
    let detector = StubPrDetector::ok(Some("https://github.com/should/not/pull/999"));

    let flags_dir = tempdir().unwrap();
    let flags = Arc::new(crate::feature_flags::FeatureFlagsStore::new(
        flags_dir.path().join("feature-flags.toml"),
    ));
    flags.load().unwrap();
    flags.set("detect_pr_cold_fallback", false).unwrap();

    let TestHarness {
        handler, pane, probes, ..
    } = TestHarness::new(db.clone(), detector.clone());
    let handler = handler.with_feature_flags(flags.clone());

    let outcome = handler.on_stop(&execution_id).await;
    assert_eq!(outcome, StopOutcome::FallbackDisabledByFlag);
    assert_eq!(
        detector.call_count(),
        0,
        "feature-flag gate must short-circuit before the detector is consulted",
    );
    let item = db.get_work_item(&chore_id).unwrap();
    match item {
        WorkItem::Chore(t) => {
            // Chore stays put — no transition to `in_review` or anything else.
            assert_eq!(t.status, TaskStatus::Active);
            assert!(t.pr_url.is_none());
        }
        other => panic!("expected chore, got {other:?}"),
    }
    let execution = db.get_execution(&execution_id).unwrap();
    assert_eq!(
        execution.status,
        ExecutionStatus::Running,
        "execution must remain live for the human to resolve",
    );
    assert!(
        execution.cube_lease_id.is_some(),
        "cube lease must be retained — the human may want to re-enter the workspace",
    );
    assert!(
        pane.calls.lock().await.is_empty(),
        "pane teardown must NOT fire when the fallback is suppressed by flag",
    );
    assert!(
        probes.snapshot().is_empty(),
        "no probe must be queued — the human is the next actor",
    );
}

/// AI #5 mirror: the merge-poller's `recheck_for_pr` sweep must
/// honour the same flag. The poller fires every ~60s, so a stuck
/// `detect_pr_cold_fallback=false` setting must keep the
/// fallback off on every sweep, not just the on-Stop path.
#[tokio::test]
async fn recheck_for_pr_skips_detector_when_feature_flag_is_off() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _product_id, _chore_id, execution_id) = fixture(workspace.path());
    let detector = StubPrDetector::ok(Some("https://github.com/should/not/pull/999"));

    let flags_dir = tempdir().unwrap();
    let flags = Arc::new(crate::feature_flags::FeatureFlagsStore::new(
        flags_dir.path().join("feature-flags.toml"),
    ));
    flags.load().unwrap();
    flags.set("detect_pr_cold_fallback", false).unwrap();

    let TestHarness { handler, .. } = TestHarness::new(db.clone(), detector.clone());
    let handler = handler.with_feature_flags(flags.clone());

    let outcome = handler.recheck_for_pr(&execution_id).await;
    assert_eq!(outcome, StopOutcome::FallbackDisabledByFlag);
    assert_eq!(detector.call_count(), 0);
}

/// Default-ON safety contract: with NO override file and no
/// explicit wiring (the typical test path), `detect_pr` MUST still
/// fire. This guards against a future regression where the flag's
/// default flips off by accident — the change would show up here
/// as the test going green on the wrong branch.
#[tokio::test]
async fn on_stop_calls_detector_when_feature_flag_defaults_on() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _product_id, chore_id, execution_id) = fixture(workspace.path());
    let detector = StubPrDetector::ok(Some("https://github.com/foo/bar/pull/42"));

    let flags_dir = tempdir().unwrap();
    let flags = Arc::new(crate::feature_flags::FeatureFlagsStore::new(
        flags_dir.path().join("feature-flags.toml"),
    ));
    flags.load().unwrap(); // missing file → registry default (true)
    // This case is about the detect_pr_cold_fallback default; keep the
    // recovery-authority default out of its assertions.
    flags.set("pr_inference_recovery_only", false).unwrap();

    let TestHarness { handler, .. } = TestHarness::new(db.clone(), detector.clone());
    let handler = handler.with_feature_flags(flags);

    let outcome = handler.on_stop(&execution_id).await;
    // chore_implementation holds task and enqueues reviewer.
    assert!(
        matches!(outcome, StopOutcome::ReviewerEnqueued { .. }),
        "default-ON must still let `detect_pr` fire; got {outcome:?}",
    );
    assert_eq!(detector.call_count(), 1);
    let item = db.get_work_item(&chore_id).unwrap();
    match item {
        WorkItem::Chore(t) => assert_eq!(t.status, TaskStatus::Active),
        other => panic!("expected chore, got {other:?}"),
    }
}

// -----------------------------------------------------------
// Resume-bounce SHA-delta gate regressions.
//
// Reproduces the nudge-loop bug: when a chore was bounced back
// to a worker that already had a PR bound (`chore.pr_url`
// populated), the cold-path detector kept missing the bound PR
// (it searches by `boss/<execution_id>` branch, which is a
// FRESH name for the resume execution but the worker correctly
// pushed to the OLD branch where the PR lives). That false
// miss queued `PROBE_NO_PR`, the worker explained "PR exists",
// the runtime nudged again — loop.
//
// The fix: when `chore.pr_url` is bound, ignore the cold-path
// detector and verify contribution via SHA delta on the bound
// PR's head ref instead. The tests below pin three cases:
//   1. Resume + push (head moved) → no probe, chore finalized.
//   2. Resume + no push (head same) → probe fires.
//   3. No bound PR → existing branch detector still runs
//      (new-PR flow preserved).
// -----------------------------------------------------------

#[tokio::test]
async fn resume_push_to_bound_pr_finalizes_without_nudge() {
    // Resume scenario: chore already had PR 606 bound from a
    // prior run, this run pushed a fix commit so the bound PR's
    // head moved during the run. The cold-path detector would
    // miss the PR (it searches by the new execution's branch
    // name, not the OLD branch where the PR lives) — that's the
    // bug. The SHA-delta gate must intervene and finalize.
    let workspace = tempdir().unwrap();
    let pr_url = "https://github.com/spinyfin/mono/pull/606";
    let head_before = "1111111111111111111111111111111111111111";
    let (_dir, db, product_id, chore_id, execution_id) = resume_fixture(workspace.path(), pr_url, head_before);
    // Cold-path detector reports None — this is what the live
    // engine sees on a resume because the detector searches by
    // `boss/<new-execution-id>`, which has no PR.
    let detector = StubPrDetector::ok(None);
    let verifier = StubBranchVerifier::ok("boss/exec_old");
    // Worker pushed a fix commit: head SHA moved.
    verifier
        .set_head_oid(Ok("2222222222222222222222222222222222222222".into()))
        .await;

    let TestHarness {
        handler,
        cube,
        publisher,
        probes,
        ..
    } = TestHarness::new(db.clone(), detector);
    let handler = handler.with_branch_verifier(verifier);

    let outcome = handler.on_stop(&execution_id).await;
    // chore_implementation holds task and enqueues reviewer.
    assert!(
        matches!(outcome, StopOutcome::ReviewerEnqueued { ref pr_url } if pr_url == "https://github.com/spinyfin/mono/pull/606"),
        "SHA-delta gate must finalize the bound PR when the head moved; got {outcome:?}",
    );
    assert!(
        probes.snapshot().is_empty(),
        "no probe must fire when the bound PR moved during this run; saw {:?}",
        probes.snapshot()
    );
    let item = db.get_work_item(&chore_id).unwrap();
    match item {
        WorkItem::Chore(t) => {
            // Task held in active (reviewer enqueued); pr_url stamped.
            assert_eq!(t.status, TaskStatus::Active);
            assert_eq!(t.pr_url.as_deref(), Some(pr_url));
        }
        other => panic!("expected chore, got {other:?}"),
    }
    let execution = db.get_execution(&execution_id).unwrap();
    assert_eq!(execution.status, ExecutionStatus::Completed);
    assert!(execution.finished_at.is_some());
    assert_eq!(
        cube.release_calls.lock().await.as_slice(),
        ["lease-1"],
        "cube lease must be released after the SHA-delta finalize"
    );
    let work_events = publisher.events.lock().await.clone();
    assert!(
        work_events.iter().any(|(p, w, _)| p == &product_id && w == &chore_id),
        "work-item invalidation must fire for the chore",
    );
}

#[tokio::test]
async fn resume_without_push_to_bound_pr_still_probes() {
    // Resume bounce-back where the worker exited without pushing
    // any commit. The gate must NOT swallow this case — the
    // loop-catch nudge is load-bearing for genuinely-idle workers.
    //
    // A PR is already bound, though, so the nudge must point the
    // worker at the *existing* PR (never `gh pr create`): this is
    // this defect family (nudging with "create a PR" when one already exists). The first nudge fires under the
    // circuit-breaker cap.
    let workspace = tempdir().unwrap();
    let pr_url = "https://github.com/spinyfin/mono/pull/606";
    let head = "1111111111111111111111111111111111111111";
    let (_dir, db, _product_id, chore_id, execution_id) = resume_fixture(workspace.path(), pr_url, head);
    let detector = StubPrDetector::ok(None);
    let verifier = StubBranchVerifier::ok("boss/exec_old");
    // Head SHA matches the snapshot — worker didn't push.
    verifier.set_head_oid(Ok(head.into())).await;

    let TestHarness {
        handler, cube, probes, ..
    } = TestHarness::new(db.clone(), detector);
    let handler = handler.with_branch_verifier(verifier);

    let outcome = handler.on_stop(&execution_id).await;
    assert_eq!(
        outcome,
        StopOutcome::AwaitingInput,
        "unchanged head SHA means no contribution; probe must fire"
    );
    let queued = probes.snapshot();
    assert_eq!(queued.len(), 1);
    assert_eq!(
        queued[0].1,
        probe_push_to_existing_pr(pr_url),
        "bound PR exists: nudge must target the existing PR, not `gh pr create`",
    );
    assert!(
        !queued[0].1.contains("gh pr create"),
        "a worker with a bound PR must never be told to `gh pr create`",
    );
    let item = db.get_work_item(&chore_id).unwrap();
    match item {
        // Chore stays put — no finalize.
        WorkItem::Chore(t) => {
            assert_eq!(t.status, TaskStatus::Active);
            assert_eq!(t.pr_url.as_deref(), Some(pr_url));
        }
        other => panic!("expected chore, got {other:?}"),
    }
    assert!(
        cube.release_calls.lock().await.is_empty(),
        "lease must stay held; the worker has unfinished business"
    );
}

#[tokio::test]
async fn new_pr_flow_still_falls_through_to_cold_detector() {
    // Regression guard: when `chore.pr_url` is empty (new-PR
    // flow, first run of the chore), the SHA-delta gate must
    // declare itself inapplicable and let the existing
    // branch-keyed detector run unchanged. Otherwise the fix
    // would regress the brand-new-PR path.
    let workspace = tempdir().unwrap();
    let (_dir, db, _product_id, chore_id, execution_id) = fixture(workspace.path());
    // No `chore.pr_url` set; no `pr_head_before` snapshot.
    let detector = StubPrDetector::ok(Some("https://github.com/foo/bar/pull/42"));

    let TestHarness { handler, probes, .. } = TestHarness::new(db.clone(), detector);

    let outcome = handler.on_stop(&execution_id).await;
    // chore_implementation holds task and enqueues reviewer.
    assert!(
        matches!(outcome, StopOutcome::ReviewerEnqueued { .. }),
        "expected ReviewerEnqueued; got {outcome:?}",
    );
    let item = db.get_work_item(&chore_id).unwrap();
    match item {
        WorkItem::Chore(t) => {
            assert_eq!(t.status, TaskStatus::Active);
            assert_eq!(t.pr_url.as_deref(), Some("https://github.com/foo/bar/pull/42"));
        }
        other => panic!("expected chore, got {other:?}"),
    }
    assert!(
        probes.snapshot().is_empty(),
        "new-PR flow must not probe; got {:?}",
        probes.snapshot()
    );
}

#[tokio::test]
async fn resume_with_missing_snapshot_nudges_to_existing_pr_not_create() {
    // Fail-safe: `chore.pr_url` is bound but `pr_head_before` was
    // never captured (e.g. the snapshot fetch failed at run start),
    // so the SHA-delta gate is inapplicable and the cold-path
    // branch detector runs — and misses the PR, because it searches
    // this execution's own branch. Pre-fix that false miss queued
    // `PROBE_NO_PR` ("create a PR"); the bound PR must be
    // resolved from the structured `pr_url` even with no snapshot,
    // so the worker is pointed at the existing PR instead.
    let workspace = tempdir().unwrap();
    let pr_url = "https://github.com/spinyfin/mono/pull/606";
    let (_dir, db, _product_id, chore_id, execution_id) = fixture(workspace.path());
    db.update_work_item(
        &chore_id,
        crate::work::WorkItemPatch {
            pr_url: Some(pr_url.into()),
            ..crate::work::WorkItemPatch::default()
        },
    )
    .unwrap();
    // Intentionally NOT calling `set_execution_pr_head_before`.
    let detector = StubPrDetector::ok(None);

    let TestHarness { handler, probes, .. } = TestHarness::new(db.clone(), detector);

    let outcome = handler.on_stop(&execution_id).await;
    assert_eq!(
        outcome,
        StopOutcome::AwaitingInput,
        "bound PR exists but worker idle: nudge fires (under the breaker cap)",
    );
    let queued = probes.snapshot();
    assert_eq!(queued.len(), 1);
    assert_eq!(
        queued[0].1,
        probe_push_to_existing_pr(pr_url),
        "missing snapshot must NOT regress to `gh pr create`; resolve the bound PR from pr_url",
    );
    assert!(!queued[0].1.contains("gh pr create"));
}

// -----------------------------------------------------------
// Auto-nudge circuit breaker (the Worf incident).
//
// exec_18b3945c5b7d7e78_1b (ci_remediation on a chore) was sent
// the "produce a PR" nudge 20 times because the chore's PR #869 was
// bound on a sibling chore_implementation exec, not on the
// remediation exec's own row — the branch-keyed cold-path search
// missed it and concluded "no PR". The two guards below pin:
//   1. A ci_remediation exec whose chore has a bound PR is NEVER
//      told to `gh pr create`, and the breaker parks it after N
//      unproductive nudges instead of looping forever.
//   2. A genuine no-PR chore_implementation exec still gets the
//      "produce a PR" nudge (healthy case preserved), but the
//      breaker bounds even that after N.
// -----------------------------------------------------------

#[tokio::test]
async fn ci_remediation_with_bound_pr_never_creates_and_breaker_parks() {
    let workspace = tempdir().unwrap();
    let (_dir, db, product_id, _chore_id, execution_id, _attempt_id) = ci_remediation_fixture(workspace.path());
    let bound_pr = "https://github.com/spinyfin/mono/pull/88";
    // Cold-path detector finds no PR on the remediation exec's own
    // branch — exactly the Worf false miss.
    let detector = StubPrDetector::ok(None);

    // Default cap is 3: nudges 1..=3 fire, the 4th trips.
    let TestHarness {
        handler,
        publisher,
        probes,
        ..
    } = TestHarness::new(db.clone(), detector);

    let mut outcomes = Vec::new();
    for _ in 0..4 {
        outcomes.push(handler.on_stop(&execution_id).await);
    }

    // First three nudges fire; all target the existing PR, none say
    // `gh pr create`, none are the "produce a PR" probe.
    let queued = probes.snapshot();
    assert_eq!(queued.len(), 3, "exactly 3 nudges before the breaker trips");
    for (_, text) in &queued {
        assert_eq!(text, &probe_push_to_existing_pr(bound_pr));
        assert!(!text.contains("gh pr create"), "must never instruct create");
        assert_ne!(text, PROBE_NO_PR, "must never send the produce-a-PR nudge");
    }
    assert!(
        matches!(outcomes[0], StopOutcome::AwaitingInput),
        "first nudge fires; got {:?}",
        outcomes[0]
    );
    assert!(
        matches!(outcomes[3], StopOutcome::NudgeBreakerParked { .. }),
        "the 4th attempt must trip the breaker; got {:?}",
        outcomes[3]
    );

    // The execution is parked with a surfaced attention item.
    let items = db.list_attention_items(&execution_id).unwrap();
    let parked = items
        .iter()
        .find(|i| i.kind == NUDGE_BREAKER_ATTENTION_KIND)
        .expect("breaker must file an attention item");
    assert!(
        parked.body_markdown.contains(bound_pr),
        "parked reason should name the existing PR; got {:?}",
        parked.body_markdown
    );
    // Idempotent: only one attention item despite the repeated trips.
    assert_eq!(
        items.iter().filter(|i| i.kind == NUDGE_BREAKER_ATTENTION_KIND).count(),
        1,
        "repeated trips must not pile up duplicate attention items",
    );
    // Surfaced to the coordinator/UI.
    let typed = publisher.typed_events.lock().await.clone();
    assert!(
        typed
            .iter()
            .any(|(p, ev)| p == &product_id && matches!(ev, boss_protocol::FrontendEvent::AttentionItemCreated { .. })),
        "an AttentionItemCreated event must be published; got {typed:?}",
    );
    // Exactly one legacy AttentionItemCreated event, despite the repeated
    // trips above — this still-live event surface is distinct from the
    // newer AttentionCreated/attentions_created path the populator uses.
    assert_eq!(publisher.attention_items_created().await, 1);
}

#[tokio::test]
async fn ci_remediation_with_flaky_retrigger_signal_parks_without_nudging() {
    // Issue #1205: the worker diagnosed the CI failure as flaky/infra
    // and re-ran the job (`mark-retriggered`), which armed the
    // `ci_flaky_retriggered` signal. On the next Stop the completion
    // path must park the worker (no nudge, no diff probe) — the stuck
    // loop is the bug. It must also NOT mark the (already-terminal)
    // attempt failed.
    let workspace = tempdir().unwrap();
    let (_dir, db, _product_id, chore_id, execution_id, attempt_id) = ci_remediation_fixture(workspace.path());
    // The worker's marker: flip the attempt terminal + arm the signal.
    db.mark_ci_remediation_retriggered(&attempt_id)
        .unwrap()
        .expect("retrigger flip");

    // Detector finds no PR on the remediation exec's own branch — the
    // same false miss that would otherwise drive the nudge loop.
    let detector = StubPrDetector::ok(None);

    let TestHarness { handler, probes, .. } = TestHarness::new(db.clone(), detector);

    // Probe it several times: every Stop must park, never nudge.
    let mut outcomes = Vec::new();
    for _ in 0..3 {
        outcomes.push(handler.on_stop(&execution_id).await);
    }

    assert!(
        probes.snapshot().is_empty(),
        "a flaky-retriggered worker must never be nudged; got {:?}",
        probes.snapshot(),
    );
    for outcome in &outcomes {
        assert!(
            matches!(outcome, StopOutcome::FlakyRetriggered { pr_url } if pr_url == "https://github.com/spinyfin/mono/pull/88"),
            "every Stop must park as FlakyRetriggered; got {outcome:?}",
        );
    }

    // The catch-all finalizer must NOT mark the attempt failed — it is
    // terminal `retriggered`, not a give-up.
    let attempt = db.get_ci_remediation(&attempt_id).unwrap().unwrap();
    assert_eq!(attempt.status, "retriggered");
    assert!(
        attempt.failure_reason.is_none(),
        "retrigger is not a failure; got {:?}",
        attempt.failure_reason,
    );

    // No breaker attention item is filed — parking here is the normal,
    // expected outcome, not a tripped circuit breaker.
    let items = db.list_attention_items(&execution_id).unwrap();
    assert!(
        !items.iter().any(|i| i.kind == NUDGE_BREAKER_ATTENTION_KIND),
        "flaky park must not masquerade as a breaker trip",
    );
    let _ = chore_id;
}

#[tokio::test]
async fn genuine_no_pr_chore_still_nudges_then_breaker_parks() {
    // Healthy case: a chore_implementation exec with no bound PR and
    // no PR on its branch. The legitimate "produce a PR" nudge must
    // still fire — but the breaker bounds it too. Cap lowered to 2
    // to keep the test short.
    //
    // `exec_18b932df99d17658_475` incident: a worker that concludes
    // there's nothing left to do (whether or not it declares the sanctioned
    // `no-changes-needed` outcome) must not be left parked holding its cube
    // lease and worker slot forever once the breaker gives up on it —
    // the auto-remediation this test now also proves.
    let workspace = tempdir().unwrap();
    let (_dir, db, _product_id, chore_id, execution_id) = fixture(workspace.path());
    let detector = StubPrDetector::ok(None);

    let TestHarness {
        handler,
        cube,
        publisher,
        pane,
        probes,
    } = TestHarness::new(db.clone(), detector);
    let handler = handler.with_max_unproductive_nudges(2);

    let o1 = handler.on_stop(&execution_id).await;
    let o2 = handler.on_stop(&execution_id).await;
    let o3 = handler.on_stop(&execution_id).await;

    let queued = probes.snapshot();
    assert_eq!(queued.len(), 2, "the legitimate produce-a-PR nudge fires up to the cap");
    assert_eq!(
        queued[0].1, PROBE_NO_PR,
        "healthy no-PR case must still nudge to create"
    );
    assert_eq!(queued[1].1, PROBE_NO_PR);
    assert!(matches!(o1, StopOutcome::AwaitingInput));
    assert!(matches!(o2, StopOutcome::AwaitingInput));
    assert!(
        matches!(o3, StopOutcome::NudgeBreakerParked { .. }),
        "breaker must bound the no-PR nudge after the cap; got {o3:?}",
    );
    // The failed attempt is visible and excluded from automatic replacement.
    match db.get_work_item(&chore_id).unwrap() {
        WorkItem::Chore(t) => {
            assert_eq!(t.status, TaskStatus::Blocked);
            assert!(t.pr_url.is_none());
            assert_eq!(t.blocked_reason.as_deref(), Some("worker_failed"));
            assert!(t.blocked_detail.as_deref().unwrap().contains("circuit breaker"));
        }
        other => panic!("expected chore, got {other:?}"),
    }
    // The execution itself, however, MUST be finalized — this is the
    // auto-remediation: the slot and lease are freed instead of being
    // held by a parked worker forever.
    let execution = db.get_execution(&execution_id).unwrap();
    assert_eq!(
        execution.status,
        ExecutionStatus::Failed,
        "a breaker-tripped no-op conclusion must finalize the execution, not leave it parked",
    );
    assert!(execution.cube_lease_id.is_none());
    assert!(execution.cube_workspace_id.is_none());
    assert!(execution.finished_at.is_some());
    assert_eq!(
        cube.release_calls.lock().await.as_slice(),
        ["lease-1"],
        "the breaker-tripped park must release the cube lease",
    );
    assert_eq!(
        pane.calls.lock().await.as_slice(),
        [execution_id.as_str()],
        "the breaker-tripped park must tear down the worker pane",
    );
    assert!(
        publisher
            .publish_calls
            .lock()
            .await
            .iter()
            .any(|(_, _, _, reason)| reason == "worker_failure_finalized"),
        "must publish a worker_failure_finalized event",
    );

    // Idempotent: a further Stop (hook re-fire) on the now-terminal
    // execution must not double-release or re-park.
    let o4 = handler.on_stop(&execution_id).await;
    assert!(
        matches!(o4, StopOutcome::AlreadyTerminal),
        "a re-fired Stop on an already-abandoned execution must be AlreadyTerminal; got {o4:?}",
    );
    assert_eq!(
        cube.release_calls.lock().await.as_slice(),
        ["lease-1"],
        "a re-fired Stop must not release the lease a second time",
    );

    let items = db.list_attention_items(&execution_id).unwrap();
    assert!(
        items.iter().any(|i| i.kind == NUDGE_BREAKER_ATTENTION_KIND),
        "parking must file an attention item",
    );
}

// -----------------------------------------------------------
// Sanctioned no-op terminal for chore_implementation.
//
// A fresh chore_implementation worker whose work is already done on
// main (empty diff, no PR) must be able to terminate cleanly. When it
// declares `propose done --outcome no-changes-needed` the engine closes
// the task as done WITHOUT a PR and sends NO nudge — replacing the
// produce-a-PR nudge loop. A worker that stops with no declaration is
// still nudged.
// -----------------------------------------------------------

#[tokio::test]
async fn no_op_declaration_closes_task_as_done_without_nudge() {
    // The incident path: a chore_implementation worker verified the
    // work was already done (empty diff, no PR) and declared
    // `no-changes-needed`. It must terminate ONCE as a clean no-op: task
    // → done (no pr_url), NO probe queued, lease + pane released, NO
    // breaker attention item.
    let workspace = tempdir().unwrap();
    let (_dir, db, _product_id, chore_id, execution_id) = fixture(workspace.path());
    declare_no_changes_needed(&db, &execution_id);
    let detector = StubPrDetector::ok(None);

    let TestHarness {
        handler,
        cube,
        publisher,
        pane,
        probes,
    } = TestHarness::new(db.clone(), detector);

    let outcome = handler.on_stop(&execution_id).await;
    assert!(
        matches!(&outcome, StopOutcome::NoChangesNeeded { work_item_id } if work_item_id == &chore_id),
        "expected NoChangesNeeded for the chore; got {outcome:?}",
    );
    assert!(
        probes.snapshot().is_empty(),
        "a sanctioned no-op must NOT queue a produce-a-PR probe; got {:?}",
        probes.snapshot(),
    );
    match db.get_work_item(&chore_id).unwrap() {
        WorkItem::Chore(t) => {
            assert_eq!(t.status, TaskStatus::Done, "no-op must close the task as done");
            assert!(t.pr_url.is_none(), "no-op must not stamp a pr_url; got {:?}", t.pr_url);
        }
        other => panic!("expected chore, got {other:?}"),
    }
    let execution = db.get_execution(&execution_id).unwrap();
    assert_eq!(execution.status, ExecutionStatus::Completed);
    assert!(execution.cube_lease_id.is_none());
    assert!(execution.finished_at.is_some());
    assert_eq!(
        cube.release_calls.lock().await.as_slice(),
        ["lease-1"],
        "no-op completion must release the cube lease",
    );
    assert_eq!(
        pane.calls.lock().await.as_slice(),
        [execution_id.as_str()],
        "no-op completion must tear down the worker pane",
    );
    let items = db.list_attention_items(&execution_id).unwrap();
    assert!(
        !items.iter().any(|i| i.kind == NUDGE_BREAKER_ATTENTION_KIND),
        "a clean no-op must not masquerade as a parked nudge-breaker trip",
    );
    assert!(
        publisher
            .publish_calls
            .lock()
            .await
            .iter()
            .any(|(_, _, _, reason)| reason == "worker_no_op_completed"),
        "no-op completion must publish a worker_no_op_completed event",
    );

    // Idempotent: a second Stop (hook re-fire) is a quiet terminal — no
    // second nudge, no re-loop.
    let outcome2 = handler.on_stop(&execution_id).await;
    assert!(
        matches!(outcome2, StopOutcome::AlreadyTerminal),
        "a re-fired Stop on an already-closed no-op must be AlreadyTerminal; got {outcome2:?}",
    );
    assert!(
        probes.snapshot().is_empty(),
        "the re-fired Stop must not queue a probe either",
    );
}

#[tokio::test]
async fn no_op_without_declaration_still_nudges_to_produce_pr() {
    // Guardrail: a worker that stopped with NO PR and did NOT declare
    // `no-changes-needed` is "gave up / not done", not "verified
    // already done". The legitimate produce-a-PR nudge must still fire —
    // the no-op gate must NOT globally suppress it.
    let workspace = tempdir().unwrap();
    let (_dir, db, _product_id, chore_id, execution_id) = fixture(workspace.path());
    // A real transcript exists, but the run never declared anything.
    write_assistant_transcript(
        &db,
        workspace.path(),
        &execution_id,
        "## Summary\nI made some progress but have not finished the change yet.\n",
    );
    let detector = StubPrDetector::ok(None);

    let TestHarness { handler, probes, .. } = TestHarness::new(db.clone(), detector);

    let outcome = handler.on_stop(&execution_id).await;
    assert!(
        matches!(outcome, StopOutcome::AwaitingInput),
        "no declaration → normal produce-a-PR nudge; got {outcome:?}",
    );
    let queued = probes.snapshot();
    assert_eq!(
        queued.len(),
        1,
        "the no-PR worker without a declaration is still nudged once"
    );
    assert_eq!(queued[0].1, PROBE_NO_PR, "the nudge is the produce-a-PR probe");
    match db.get_work_item(&chore_id).unwrap() {
        WorkItem::Chore(t) => {
            assert_eq!(
                t.status,
                TaskStatus::Active,
                "no declaration → task is NOT closed as a no-op"
            );
            assert!(t.pr_url.is_none());
        }
        other => panic!("expected chore, got {other:?}"),
    }
}

// -----------------------------------------------------------
// Worker escalation/blocker detection: `boss propose effort-escalation`
// and `boss propose blocked` file attention items and suppress the
// produce-a-PR auto-nudge while unresolved. Transcript markers are not
// scanned. A coordinator probe on the run resolves the item and resumes
// normal nudging.
// -----------------------------------------------------------

#[tokio::test]
async fn effort_escalation_proposal_files_attention_and_suppresses_nudge() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _product_id, chore_id, execution_id) = fixture(workspace.path());
    as_ci_remediation_run(&db, &execution_id, "https://github.com/spinyfin/mono/pull/88");
    db.submit_worker_proposal(crate::work::SubmitWorkerProposalInput {
        execution_id: &execution_id,
        work_item_id: &chore_id,
        kind: ProposalKind::EffortEscalation,
        payload_json: r#"{"requested_level":"large","reason":"multi-subsystem race; rule-3 missed"}"#,
        idempotency_key: "key-1",
    })
    .unwrap()
    .unwrap();
    let detector = StubPrDetector::ok(None);
    let TestHarness { handler, probes, .. } = TestHarness::new(db.clone(), detector);

    let outcome = handler.on_stop(&execution_id).await;
    assert!(
        matches!(outcome, StopOutcome::EscalationPending { .. }),
        "an unresolved escalation must suppress the auto-nudge; got {outcome:?}",
    );
    assert!(
        probes.snapshot().is_empty(),
        "the produce-a-PR nudge must NOT fire while the escalation is unresolved; got {:?}",
        probes.snapshot(),
    );
    let items = db.list_attention_items(&execution_id).unwrap();
    assert_eq!(
        items
            .iter()
            .filter(|i| i.kind == worker_escalation::WORKER_ESCALATION_ATTENTION_KIND)
            .count(),
        1,
        "exactly one worker_escalation attention item must be filed; got {items:?}",
    );
    let item = items
        .iter()
        .find(|i| i.kind == worker_escalation::WORKER_ESCALATION_ATTENTION_KIND)
        .unwrap();
    assert_eq!(item.status, "open");
    assert!(
        item.body_markdown.contains("large"),
        "attention body must carry the requested level; got: {}",
        item.body_markdown,
    );
    match db.get_work_item(&chore_id).unwrap() {
        WorkItem::Chore(t) => assert_eq!(t.status, TaskStatus::Active),
        other => panic!("expected chore, got {other:?}"),
    }
}

#[tokio::test]
async fn legacy_effort_escalation_marker_triggers_corrective_nudge_and_is_not_applied() {
    let workspace = tempdir().unwrap();
    let (_dir, db, product_id, chore_id, execution_id) = fixture(workspace.path());
    write_assistant_transcript(
        &db,
        workspace.path(),
        &execution_id,
        "Hit a multi-subsystem race.\n\n\
         [effort-escalation] requested_level=large reason=\"multi-subsystem race; rule-3 missed\"\n",
    );
    let detector = StubPrDetector::ok(None);
    let TestHarness { handler, probes, .. } = TestHarness::new(db.clone(), detector);

    let outcome = handler.on_stop(&execution_id).await;
    assert_eq!(
        outcome,
        StopOutcome::AwaitingInput,
        "retired [effort-escalation] marker must trigger corrective nudge rather than parking idle; got {outcome:?}",
    );
    let queued = probes.snapshot();
    assert_eq!(queued.len(), 1, "expected exactly one corrective nudge; got {queued:?}");
    assert!(
        queued[0].1.contains("not supported") && queued[0].1.contains("propose effort-escalation"),
        "corrective nudge must explain the marker is unsupported and instruct `boss propose effort-escalation`; got: {}",
        queued[0].1,
    );
    let items = db.list_attention_items(&execution_id).unwrap();
    assert!(
        items
            .iter()
            .all(|i| i.kind != worker_escalation::WORKER_ESCALATION_ATTENTION_KIND),
        "retired [effort-escalation] marker must not file a worker_escalation attention; got {items:?}",
    );
    // Work item effort and audit table must remain untouched — text marker is never parsed/applied.
    match db.get_work_item(&chore_id).unwrap() {
        WorkItem::Chore(t) => {
            assert_eq!(t.status, TaskStatus::Active);
            assert!(
                t.effort_level.is_none(),
                "effort_level must not be mutated by text marker"
            );
            assert!(t.effort_matched_rule.is_none());
        }
        other => panic!("expected chore, got {other:?}"),
    }
    assert!(
        db.list_effort_escalations_for_product(&product_id, None)
            .unwrap()
            .is_empty(),
        "text marker must not record an effort_escalations audit row",
    );
}

#[tokio::test]
async fn malformed_legacy_effort_escalation_marker_also_triggers_corrective_nudge() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _product_id, _chore_id, execution_id) = fixture(workspace.path());
    write_assistant_transcript(
        &db,
        workspace.path(),
        &execution_id,
        "I need guidance before proceeding.\n\n[effort-escalation]\n",
    );
    let detector = StubPrDetector::ok(None);
    let TestHarness { handler, probes, .. } = TestHarness::new(db.clone(), detector);

    let outcome = handler.on_stop(&execution_id).await;
    assert_eq!(outcome, StopOutcome::AwaitingInput, "got {outcome:?}");
    let queued = probes.snapshot();
    assert_eq!(queued.len(), 1, "expected corrective nudge; got {queued:?}");
    assert!(
        queued[0].1.contains("propose effort-escalation"),
        "got: {}",
        queued[0].1,
    );
    let items = db.list_attention_items(&execution_id).unwrap();
    assert!(
        items
            .iter()
            .all(|i| i.kind != worker_escalation::WORKER_ESCALATION_ATTENTION_KIND),
        "malformed legacy [effort-escalation] marker must not file a worker_escalation attention; got {items:?}",
    );
}

#[tokio::test]
async fn pr_review_legacy_effort_escalation_marker_triggers_corrective_nudge() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _product_id, _chore_id, execution_id, _pr_url) = pr_review_exec_fixture(workspace.path(), None);
    write_assistant_transcript(
        &db,
        workspace.path(),
        &execution_id,
        "Review is too large for this pass.\n\n\
         [effort-escalation] requested_level=large reason=\"review spans several subsystems\"\n",
    );
    let detector = StubPrDetector::ok(None);
    let TestHarness { handler, probes, .. } = TestHarness::new(db.clone(), detector);

    let outcome = handler.on_stop(&execution_id).await;
    assert_eq!(
        outcome,
        StopOutcome::AwaitingInput,
        "pr_review finalizer must not swallow the retired marker; got {outcome:?}",
    );
    let queued = probes.snapshot();
    assert_eq!(queued.len(), 1, "expected exactly one corrective nudge; got {queued:?}");
    assert!(
        queued[0].1.contains("not supported") && queued[0].1.contains("propose effort-escalation"),
        "corrective nudge must instruct `boss propose effort-escalation`; got: {}",
        queued[0].1,
    );
    let items = db.list_attention_items(&execution_id).unwrap();
    assert!(
        items
            .iter()
            .all(|i| i.kind != worker_escalation::WORKER_ESCALATION_ATTENTION_KIND),
        "retired marker must not file worker_escalation attention; got {items:?}",
    );
}

#[tokio::test]
async fn review_guide_legacy_effort_escalation_marker_triggers_corrective_nudge() {
    let (dir, db) = crate::test_support::open_db();
    let db = Arc::new(db);
    let product = crate::test_support::create_product(&db);
    let root = crate::test_support::create_active_chore(&db, &product, "guide producer");
    let (series, comparison) = crate::test_support::seed_review_guide_series(&db, &root);
    let attempt = db
        .create_pr_review_guide_attempt(&series, &comparison, boss_review_guide::PROMPT_VERSION)
        .unwrap();
    let execution = db.create_pr_review_guide_execution(&comparison, "acme/widget").unwrap();
    db.bind_pr_review_guide_attempt_execution(&attempt.id, &execution.id)
        .unwrap();
    db.start_execution_run(
        &execution.id,
        "review-1",
        "mono",
        "lease-1",
        "ws-1",
        dir.path().to_str().unwrap(),
    )
    .unwrap();
    write_assistant_transcript(
        &db,
        dir.path(),
        &execution.id,
        "Guide work is bigger than estimated.\n\n\
         [effort-escalation] requested_level=large reason=\"guide spans several subsystems\"\n",
    );
    let harness = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let outcome = harness.handler.on_stop(&execution.id).await;
    assert_eq!(
        outcome,
        StopOutcome::AwaitingInput,
        "review-guide finalizer must not swallow the retired marker; got {outcome:?}",
    );
    let queued = harness.probes.snapshot();
    assert_eq!(queued.len(), 1, "expected exactly one corrective nudge; got {queued:?}");
    assert!(
        queued[0].1.contains("propose effort-escalation"),
        "got: {}",
        queued[0].1,
    );
    let attempt = db
        .pr_review_guide_attempt_for_execution(&execution.id)
        .unwrap()
        .unwrap();
    assert_ne!(
        attempt.status, "failed",
        "corrective nudge must not fail the guide attempt; got {}",
        attempt.status
    );
}

#[tokio::test]
async fn finalize_effort_escalation_releases_pane_lease_and_queues_successor() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _product_id, chore_id, execution_id) = fixture(workspace.path());
    let detector = StubPrDetector::ok(None);
    let TestHarness {
        handler, pane, cube, ..
    } = TestHarness::new(db.clone(), detector);

    let outcome = handler
        .finalize_effort_escalation(&execution_id, "Effort escalated to `large`")
        .await;
    let successor_id = match outcome {
        EffortEscalationFinalizeOutcome::Released {
            successor_execution_id: Some(id),
        } => id,
        other => panic!("expected Released with successor execution, got {other:?}"),
    };
    assert_ne!(successor_id, execution_id);
    assert_eq!(
        db.get_execution(&execution_id).unwrap().status,
        ExecutionStatus::Cancelled,
    );
    assert_eq!(db.get_execution(&successor_id).unwrap().status, ExecutionStatus::Ready,);
    assert_eq!(
        pane.calls.lock().await.as_slice(),
        std::slice::from_ref(&execution_id),
        "pane must be released so the run does not hold a slot idle",
    );
    assert!(
        !cube.release_calls.lock().await.is_empty(),
        "cube workspace lease must be released",
    );
    match db.get_work_item(&chore_id).unwrap() {
        WorkItem::Chore(t) => assert_eq!(t.status, TaskStatus::Todo),
        other => panic!("expected chore, got {other:?}"),
    }
}

#[tokio::test]
async fn blocked_proposal_files_attention_and_suppresses_nudge() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _product_id, chore_id, execution_id) = fixture(workspace.path());
    db.submit_worker_proposal(crate::work::SubmitWorkerProposalInput {
        execution_id: &execution_id,
        work_item_id: &chore_id,
        kind: ProposalKind::Blocked,
        payload_json: r#"{"reason":"bazel E0583, survives clean --expunge; need explicit direction"}"#,
        idempotency_key: "key-1",
    })
    .unwrap()
    .unwrap();
    let detector = StubPrDetector::ok(None);
    let TestHarness { handler, probes, .. } = TestHarness::new(db.clone(), detector);

    let outcome = handler.on_stop(&execution_id).await;
    assert!(
        matches!(outcome, StopOutcome::RunDoneDeclaredWithoutDelivery { .. }),
        "got {outcome:?}"
    );
    assert!(probes.snapshot().is_empty());
    let items = db.list_attention_items(&execution_id).unwrap();
    assert_eq!(
        items
            .iter()
            .filter(|i| i.kind == worker_escalation::WORKER_BLOCKED_ATTENTION_KIND)
            .count(),
        1,
        "exactly one worker_blocked attention item must be filed; got {items:?}",
    );
}

#[tokio::test]
async fn transcript_markers_do_not_file_worker_signals_or_deferred_scope() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _product_id, _chore_id, execution_id) = fixture(workspace.path());
    write_assistant_transcript(
        &db,
        workspace.path(),
        &execution_id,
        "[effort-escalation] requested_level=large reason=\"multi-subsystem race\"\n\
         [blocked] reason=\"need explicit direction\"\n\
         [deferred-scope] summary=\"notifications wiring\" reason=\"needs new data plumbing\"\n",
    );
    let detector = StubPrDetector::ok(None);
    let TestHarness { handler, probes, .. } = TestHarness::new(db.clone(), detector);

    let outcome = handler.on_stop(&execution_id).await;
    assert!(
        !matches!(outcome, StopOutcome::EscalationPending { .. }),
        "transcript markers must not suppress the nudge; got {outcome:?}",
    );
    let queued = probes.snapshot();
    assert_eq!(queued.len(), 1, "expected exactly one nudge; got {queued:?}");
    assert_eq!(
        queued[0].1, PROBE_LEGACY_EFFORT_ESCALATION_MARKER,
        "the retired [effort-escalation] marker gets the corrective reply",
    );
    let items = db.list_attention_items(&execution_id).unwrap();
    assert!(
        items.iter().all(|i| {
            i.kind != worker_escalation::WORKER_ESCALATION_ATTENTION_KIND
                && i.kind != worker_escalation::WORKER_BLOCKED_ATTENTION_KIND
                && i.kind != crate::work::deferred_scope::DEFERRED_SCOPE_ATTENTION_KIND
        }),
        "transcript markers must not file attention; got {items:?}",
    );
}

#[tokio::test]
async fn blocked_proposal_files_attention_even_while_execution_still_running() {
    let workspace = tempdir().unwrap();
    let dir = tempdir().unwrap();
    let path = dir.path().join("boss.db");
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(path).unwrap());
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Detect worker stop while running");
    let execution = create_ready_chore_execution(&db, chore.id.clone());
    let (execution, _run) = db
        .start_execution_run(
            &execution.id,
            "worker-1",
            "mono",
            "lease-1",
            "mono-agent-001",
            workspace.path().to_str().unwrap(),
        )
        .unwrap();
    assert_eq!(
        execution.status,
        ExecutionStatus::Running,
        "fixture must leave the execution in `running` — the state under test",
    );
    db.submit_worker_proposal(crate::work::SubmitWorkerProposalInput {
        execution_id: &execution.id,
        work_item_id: &chore.id,
        kind: ProposalKind::Blocked,
        payload_json: r#"{"reason":"design doc marks this deferred; need coordinator confirmation before pulling it into scope"}"#,
        idempotency_key: "key-1",
    })
    .unwrap()
    .unwrap();
    let detector = StubPrDetector::ok(None);
    let TestHarness { handler, probes, .. } = TestHarness::new(db.clone(), detector);

    let outcome = handler.on_stop(&execution.id).await;
    assert!(
        matches!(outcome, StopOutcome::RunDoneDeclaredWithoutDelivery { .. }),
        "a turn that ends on an unresolved blocker records the run as blocked; got {outcome:?}",
    );
    assert!(
        probes.snapshot().is_empty(),
        "no produce-a-PR nudge may be queued for a worker that just declared itself blocked",
    );
    let items = db.list_attention_items(&execution.id).unwrap();
    assert_eq!(
        items
            .iter()
            .filter(|i| i.kind == worker_escalation::WORKER_BLOCKED_ATTENTION_KIND)
            .count(),
        1,
        "the blocked proposal must file an attention item for a live `running` worker; got {items:?}",
    );
}

#[tokio::test]
async fn blocked_proposal_on_first_stop_clears_any_stale_queued_probe() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _product_id, chore_id, execution_id) = fixture(workspace.path());
    db.submit_worker_proposal(crate::work::SubmitWorkerProposalInput {
        execution_id: &execution_id,
        work_item_id: &chore_id,
        kind: ProposalKind::Blocked,
        payload_json: r#"{"reason":"bazel E0583, survives clean --expunge; need explicit direction"}"#,
        idempotency_key: "key-1",
    })
    .unwrap()
    .unwrap();
    let detector = StubPrDetector::ok(None);
    let TestHarness { handler, probes, .. } = TestHarness::new(db.clone(), detector);

    let outcome = handler.on_stop(&execution_id).await;
    assert!(
        matches!(outcome, StopOutcome::RunDoneDeclaredWithoutDelivery { .. }),
        "got {outcome:?}"
    );
    assert!(
        probes.snapshot().is_empty(),
        "no new nudge should be queued on the blocked Stop"
    );
    assert_eq!(
        probes.clear_snapshot(),
        vec![execution_id.clone()],
        "on_stop must clear any stale queued probe for this run so dispatch_probe_on_stop \
         cannot deliver a nudge minted before the blocker was recognized",
    );
}

#[tokio::test]
async fn leftover_transcript_marker_does_not_duplicate_a_proposal_attention() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _product_id, chore_id, execution_id) = fixture(workspace.path());
    as_ci_remediation_run(&db, &execution_id, "https://github.com/spinyfin/mono/pull/88");
    db.submit_worker_proposal(crate::work::SubmitWorkerProposalInput {
        execution_id: &execution_id,
        work_item_id: &chore_id,
        kind: ProposalKind::EffortEscalation,
        payload_json: r#"{"requested_level":"large","reason":"multi-subsystem race"}"#,
        idempotency_key: "key-1",
    })
    .unwrap()
    .unwrap();
    write_assistant_transcript(
        &db,
        workspace.path(),
        &execution_id,
        "[effort-escalation] requested_level=large reason=\"multi-subsystem race\"\n",
    );

    let detector = StubPrDetector::ok(None);
    let TestHarness { handler, probes, .. } = TestHarness::new(db.clone(), detector);

    let outcome = handler.on_stop(&execution_id).await;
    assert!(
        matches!(outcome, StopOutcome::EscalationPending { .. }),
        "got {outcome:?}"
    );
    assert!(probes.snapshot().is_empty());

    let items = db.list_attention_items(&execution_id).unwrap();
    assert_eq!(
        items
            .iter()
            .filter(|i| i.kind == worker_escalation::WORKER_ESCALATION_ATTENTION_KIND)
            .count(),
        1,
        "the proposal's synchronous apply already filed the attention item; a leftover \
         transcript marker must not re-file it; got {items:?}",
    );
}

#[tokio::test]
async fn leftover_transcript_marker_with_a_distinct_reason_is_not_filed() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _product_id, chore_id, execution_id) = fixture(workspace.path());
    db.submit_worker_proposal(crate::work::SubmitWorkerProposalInput {
        execution_id: &execution_id,
        work_item_id: &chore_id,
        kind: ProposalKind::Blocked,
        payload_json: r#"{"reason":"reason A"}"#,
        idempotency_key: "key-1",
    })
    .unwrap()
    .unwrap();
    write_assistant_transcript(&db, workspace.path(), &execution_id, "[blocked] reason=\"reason B\"\n");

    let detector = StubPrDetector::ok(None);
    let TestHarness { handler, probes, .. } = TestHarness::new(db.clone(), detector);

    let outcome = handler.on_stop(&execution_id).await;
    assert!(
        matches!(outcome, StopOutcome::RunDoneDeclaredWithoutDelivery { .. }),
        "got {outcome:?}"
    );
    assert!(probes.snapshot().is_empty());

    let items = db.list_attention_items(&execution_id).unwrap();
    let blocked_items: Vec<_> = items
        .iter()
        .filter(|i| i.kind == worker_escalation::WORKER_BLOCKED_ATTENTION_KIND)
        .collect();
    assert_eq!(
        blocked_items.len(),
        1,
        "a leftover transcript marker is not a second signal; got {items:?}",
    );
    assert!(
        blocked_items.iter().any(|i| i.body_markdown.contains("reason A")),
        "the reason-A proposal's own synchronous apply must still have filed its item; \
         got {items:?}",
    );
}

// -----------------------------------------------------------
// Deferred-scope declaration: `boss propose deferred-scope` records a
// durable audit line on the work item's description AND a
// coordinator-visible attention item — but, unlike escalation/blocker
// proposals, must NOT suppress the "produce a PR" nudge: the worker
// already produced its (narrower) deliverable.
// -----------------------------------------------------------

#[tokio::test]
async fn deferred_scope_proposal_records_audit_line_and_candidate_without_creating_task() {
    let workspace = tempdir().unwrap();
    let (_dir, db, product_id, chore_id, execution_id) = fixture(workspace.path());
    db.submit_worker_proposal(crate::work::SubmitWorkerProposalInput {
        execution_id: &execution_id,
        work_item_id: &chore_id,
        kind: ProposalKind::DeferredScope,
        payload_json: r#"{"category":"later","summary":"notifications wiring","reason":"needs new data plumbing, not just wiring"}"#,
        idempotency_key: "key-1",
    })
    .unwrap()
    .unwrap();
    let detector = StubPrDetector::ok(None);
    let TestHarness { handler, .. } = TestHarness::new(db.clone(), detector);

    handler.on_stop(&execution_id).await;

    match db.get_work_item(&chore_id).unwrap() {
        WorkItem::Chore(t) => {
            assert!(
                t.description.contains("[deferred-scope]") && t.description.contains("category=\"later\""),
                "description must carry a classified [deferred-scope] audit line; got: {}",
                t.description,
            );
            assert!(
                t.description.contains("notifications wiring"),
                "audit line must carry the deferred summary; got: {}",
                t.description,
            );
            assert_eq!(
                t.description.matches("[deferred-scope]").count(),
                1,
                "the audit line must carry the tag exactly once; got: {}",
                t.description,
            );
        }
        other => panic!("expected chore, got {other:?}"),
    }

    assert!(
        db.list_attention_items(&execution_id)
            .unwrap()
            .iter()
            .all(|i| i.kind != crate::work::deferred_scope::DEFERRED_SCOPE_ATTENTION_KIND),
        "a declared deferral records a candidate, not a deferred_scope attention"
    );
    let followups: i64 = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM tasks WHERE created_via LIKE 'deferred-scope:%'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap();
    assert_eq!(
        followups, 0,
        "the declared deferral must not auto-create a follow-up task"
    );
    assert_eq!(
        db.list_candidates(&product_id).unwrap().len(),
        1,
        "a `later` deferral must record one candidate"
    );
}

#[tokio::test]
async fn deferred_scope_proposal_does_not_suppress_the_produce_a_pr_nudge() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _product_id, chore_id, execution_id) = fixture(workspace.path());
    db.submit_worker_proposal(crate::work::SubmitWorkerProposalInput {
        execution_id: &execution_id,
        work_item_id: &chore_id,
        kind: ProposalKind::DeferredScope,
        payload_json: r#"{"category":"later","summary":"notifications wiring","reason":"needs new data plumbing"}"#,
        idempotency_key: "key-1",
    })
    .unwrap()
    .unwrap();
    let detector = StubPrDetector::ok(None);
    let TestHarness { handler, .. } = TestHarness::new(db.clone(), detector);

    let outcome = handler.on_stop(&execution_id).await;
    assert!(
        !matches!(outcome, StopOutcome::EscalationPending { .. }),
        "a deferred-scope proposal alone must not suppress the nudge; got {outcome:?}",
    );
}

#[tokio::test]
async fn repeated_stops_do_not_duplicate_the_deferred_scope_record() {
    let workspace = tempdir().unwrap();
    let (_dir, db, product_id, chore_id, execution_id) = fixture(workspace.path());
    db.submit_worker_proposal(crate::work::SubmitWorkerProposalInput {
        execution_id: &execution_id,
        work_item_id: &chore_id,
        kind: ProposalKind::DeferredScope,
        payload_json: r#"{"category":"later","summary":"notifications wiring","reason":"needs new data plumbing"}"#,
        idempotency_key: "key-1",
    })
    .unwrap()
    .unwrap();
    let detector = StubPrDetector::ok(None);
    let TestHarness { handler, .. } = TestHarness::new(db.clone(), detector);

    handler.on_stop(&execution_id).await;
    handler.on_stop(&execution_id).await;

    let followups: i64 = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM tasks WHERE created_via LIKE 'deferred-scope:%'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap();
    assert_eq!(followups, 0);
    assert_eq!(
        db.list_candidates(&product_id).unwrap().len(),
        1,
        "the same proposal must only ever record one candidate"
    );
    match db.get_work_item(&chore_id).unwrap() {
        WorkItem::Chore(t) => assert_eq!(
            t.description.matches("[deferred-scope]").count(),
            1,
            "the same proposal must only ever append one audit line; got: {}",
            t.description,
        ),
        other => panic!("expected chore, got {other:?}"),
    }
}

#[tokio::test]
async fn escalated_worker_is_held_across_repeated_stops() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _product_id, chore_id, execution_id) = fixture(workspace.path());
    as_ci_remediation_run(&db, &execution_id, "https://github.com/spinyfin/mono/pull/88");
    db.submit_worker_proposal(crate::work::SubmitWorkerProposalInput {
        execution_id: &execution_id,
        work_item_id: &chore_id,
        kind: ProposalKind::EffortEscalation,
        payload_json: r#"{"requested_level":"large","reason":"multi-subsystem race"}"#,
        idempotency_key: "key-1",
    })
    .unwrap()
    .unwrap();
    let detector = StubPrDetector::ok(None);
    let TestHarness {
        handler,
        cube,
        pane,
        probes,
        ..
    } = TestHarness::new(db.clone(), detector);
    let handler = handler.with_max_unproductive_nudges(2);

    for _ in 0..5 {
        let outcome = handler.on_stop(&execution_id).await;
        assert!(
            matches!(outcome, StopOutcome::EscalationPending { .. }),
            "every Stop inside the hold limit must be EscalationPending; got {outcome:?}",
        );
    }

    assert!(
        probes.snapshot().is_empty(),
        "an escalated worker must never be nudged; got {:?}",
        probes.snapshot(),
    );
    assert!(
        cube.release_calls.lock().await.is_empty(),
        "an escalated worker's lease is held inside the limit",
    );
    assert!(
        pane.calls.lock().await.is_empty(),
        "an escalated worker's pane is held inside the limit",
    );
    let execution = db.get_execution(&execution_id).unwrap();
    assert_eq!(
        execution.status,
        ExecutionStatus::Running,
        "an escalated worker stays live inside the limit",
    );
    assert!(execution.cube_lease_id.is_some(), "lease must remain attached");
    match db.get_work_item(&chore_id).unwrap() {
        WorkItem::Chore(t) => assert_eq!(t.status, TaskStatus::Active),
        other => panic!("expected chore, got {other:?}"),
    }
    let items = db.list_attention_items(&execution_id).unwrap();
    assert!(
        !items.iter().any(|i| i.kind == NUDGE_BREAKER_ATTENTION_KIND),
        "a suppressed-nudge escalation must not also masquerade as a breaker trip",
    );
}

#[tokio::test]
async fn coordinator_resolution_resumes_normal_nudging() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _product_id, chore_id, execution_id) = fixture(workspace.path());
    as_ci_remediation_run(&db, &execution_id, "https://github.com/spinyfin/mono/pull/88");
    db.submit_worker_proposal(crate::work::SubmitWorkerProposalInput {
        execution_id: &execution_id,
        work_item_id: &chore_id,
        kind: ProposalKind::EffortEscalation,
        payload_json: r#"{"requested_level":"large","reason":"multi-subsystem race"}"#,
        idempotency_key: "key-1",
    })
    .unwrap()
    .unwrap();
    let detector = StubPrDetector::ok(None);
    let TestHarness { handler, probes, .. } = TestHarness::new(db.clone(), detector);

    let outcome1 = handler.on_stop(&execution_id).await;
    assert!(
        matches!(outcome1, StopOutcome::EscalationPending { .. }),
        "got {outcome1:?}"
    );
    assert!(
        probes.snapshot().is_empty(),
        "nudge must be suppressed before resolution"
    );

    let resolved = db
        .resolve_worker_signal_attentions_for_execution(&execution_id)
        .unwrap();
    assert_eq!(resolved, 1, "exactly one open item should have been resolved");

    let outcome2 = handler.on_stop(&execution_id).await;
    assert!(
        matches!(outcome2, StopOutcome::AwaitingInput),
        "resolution must resume the normal nudge; got {outcome2:?}",
    );
    let queued = probes.snapshot();
    assert_eq!(queued.len(), 1, "the nudge must fire exactly once after resolution");
    assert_eq!(
        queued[0].1,
        probe_push_to_existing_pr("https://github.com/spinyfin/mono/pull/88")
    );

    let items = db.list_attention_items(&execution_id).unwrap();
    assert_eq!(
        items
            .iter()
            .filter(|i| i.kind == worker_escalation::WORKER_ESCALATION_ATTENTION_KIND)
            .count(),
        1,
        "resolution must not re-file a fresh attention item; got {items:?}",
    );
    assert_eq!(
        items
            .iter()
            .find(|i| i.kind == worker_escalation::WORKER_ESCALATION_ATTENTION_KIND)
            .unwrap()
            .status,
        "resolved",
    );
}

// -----------------------------------------------------------
// Build-wait suppression (2026-07-14 log-volume incident:
// `exec_18c21add1416b5e8_3b`, `exec_18c21ba9b3fd2ef8_9e`). A worker
// narrating that it is legitimately waiting on a backgrounded
// build/test gate must not be nudged — each nudge manufactured the
// very Stop cadence that exhausted the auto-nudge circuit breaker in
// about two minutes and parked/abandoned a healthy worker mid-wait.
// -----------------------------------------------------------

#[tokio::test]
async fn build_wait_narration_suppresses_nudge_across_repeated_stops() {
    // The incident transcript, verbatim in spirit: the worker explains
    // it is waiting on an armed monitor for a backgrounded build/test
    // gate before it can push. Fire more Stops than the (lowered)
    // breaker cap would tolerate for an ordinary unproductive nudge —
    // if build-wait suppression did not short-circuit before the
    // breaker, this would trip `fail_for_unproductive_nudges` and
    // discard the worker's in-progress session.
    let workspace = tempdir().unwrap();
    let (_dir, db, _product_id, chore_id, execution_id) = fixture(workspace.path());
    write_assistant_transcript(
        &db,
        workspace.path(),
        &execution_id,
        "the build gate requires an actual green build before I push, so I must let it finish. \
         The monitor (task b9qrwn8c7) is armed... I'm not going to push until the test run \
         comes back green. Waiting.",
    );
    let detector = StubPrDetector::ok(None);
    let TestHarness {
        handler,
        cube,
        pane,
        probes,
        ..
    } = TestHarness::new(db.clone(), detector);
    let handler = handler.with_max_unproductive_nudges(2);

    for _ in 0..5 {
        let outcome = handler.on_stop(&execution_id).await;
        assert!(
            matches!(outcome, StopOutcome::BuildWaitPending { .. }),
            "every Stop while the worker narrates a build wait must be BuildWaitPending; got {outcome:?}",
        );
    }

    assert!(
        probes.snapshot().is_empty(),
        "a worker legitimately waiting on a build must never be nudged; got {:?}",
        probes.snapshot(),
    );
    assert!(
        cube.release_calls.lock().await.is_empty(),
        "a healthy build-waiting worker's lease must never be released",
    );
    assert!(
        pane.calls.lock().await.is_empty(),
        "a healthy build-waiting worker's pane must never be torn down",
    );
    let execution = db.get_execution(&execution_id).unwrap();
    assert_eq!(
        execution.status,
        ExecutionStatus::Running,
        "a healthy build-waiting worker must stay live, not be finalized",
    );
    assert!(execution.cube_lease_id.is_some(), "lease must remain attached");
    match db.get_work_item(&chore_id).unwrap() {
        WorkItem::Chore(t) => assert_eq!(t.status, TaskStatus::Active),
        other => panic!("expected chore, got {other:?}"),
    }
    // No nudge-breaker attention item was filed — the breaker was
    // never even consulted.
    let items = db.list_attention_items(&execution_id).unwrap();
    assert!(
        !items.iter().any(|i| i.kind == NUDGE_BREAKER_ATTENTION_KIND),
        "build-wait suppression must not masquerade as a breaker trip",
    );
}

#[tokio::test]
async fn build_wait_horizon_expiry_falls_back_to_normal_nudge() {
    // Requirement: genuine wedge detection must keep working — a
    // worker that keeps narrating "waiting" without the horizon's
    // trust budget resets to normal nudging. A `0`-second horizon
    // means the very first detection is already past its budget,
    // deterministically exercising the fallback without a real
    // wall-clock wait (the elapsed-time arithmetic itself is covered
    // by `crate::build_wait_tracker`'s own unit tests).
    let workspace = tempdir().unwrap();
    let (_dir, db, _product_id, _chore_id, execution_id) = fixture(workspace.path());
    write_assistant_transcript(&db, workspace.path(), &execution_id, "still building, waiting");
    let detector = StubPrDetector::ok(None);
    let TestHarness { handler, probes, .. } = TestHarness::new(db.clone(), detector);
    let handler = handler.with_build_wait_horizon_secs(0);

    let outcome = handler.on_stop(&execution_id).await;
    assert!(
        matches!(outcome, StopOutcome::AwaitingInput),
        "an expired build-wait horizon must fall back to the normal produce-a-PR nudge; got {outcome:?}",
    );
    let queued = probes.snapshot();
    assert_eq!(
        queued.len(),
        1,
        "the normal nudge must fire once the horizon has elapsed"
    );
    assert_eq!(queued[0].1, PROBE_NO_PR);
}

// -----------------------------------------------------------
// Background-children suppression (observed live 2026-07-17). A worker
// whose Stop-boundary process tree still has live descendant processes — a backgrounded
// subagent spawned via the harness Agent tool that has not yet
// reported back — must not be nudged: the worker's turn genuinely
// ended, but it is waiting, not stalled.
// -----------------------------------------------------------

#[tokio::test]
async fn background_children_suppress_nudge_across_repeated_stops() {
    // Same shape as `build_wait_narration_suppresses_nudge_across_repeated_stops`:
    // fire more Stops than the (lowered) breaker cap would tolerate for
    // an ordinary unproductive nudge — if background-children
    // suppression did not short-circuit before the breaker, this would
    // trip `fail_for_unproductive_nudges` and discard the worker's
    // in-progress session while its subagent is still running.
    let workspace = tempdir().unwrap();
    let (_dir, db, _product_id, _chore_id, execution_id) = fixture(workspace.path());
    let detector = StubPrDetector::ok(None);
    let TestHarness {
        handler,
        cube,
        pane,
        probes,
        ..
    } = TestHarness::new(db.clone(), detector);
    let handler = handler
        .with_max_unproductive_nudges(2)
        .with_background_activity_probe(Arc::new(FixedDescendantProbe(2)));

    for _ in 0..5 {
        let outcome = handler.on_stop(&execution_id).await;
        assert!(
            matches!(
                outcome,
                StopOutcome::BackgroundChildrenPending {
                    descendant_count: 2,
                    ..
                }
            ),
            "every Stop while live descendants remain must be BackgroundChildrenPending; got {outcome:?}",
        );
    }

    assert!(
        probes.snapshot().is_empty(),
        "a worker waiting on live background children must never be nudged; got {:?}",
        probes.snapshot(),
    );
    assert!(
        cube.release_calls.lock().await.is_empty(),
        "a healthy worker with live background children must never have its lease released",
    );
    assert!(
        pane.calls.lock().await.is_empty(),
        "a healthy worker with live background children must never have its pane torn down",
    );
    let execution = db.get_execution(&execution_id).unwrap();
    assert_eq!(
        execution.status,
        ExecutionStatus::Running,
        "a healthy worker with live background children must stay live, not be finalized",
    );
    let items = db.list_attention_items(&execution_id).unwrap();
    assert!(
        !items.iter().any(|i| i.kind == NUDGE_BREAKER_ATTENTION_KIND),
        "background-children suppression must not masquerade as a breaker trip",
    );
}

#[tokio::test]
async fn background_children_horizon_expiry_falls_back_to_normal_nudge() {
    // Requirement: genuine wedge detection must keep working — a
    // subagent that never exits does not suppress forever. A
    // `0`-second horizon means the very first sighting is already past
    // budget, deterministically exercising the fallback.
    let workspace = tempdir().unwrap();
    let (_dir, db, _product_id, _chore_id, execution_id) = fixture(workspace.path());
    let detector = StubPrDetector::ok(None);
    let TestHarness { handler, probes, .. } = TestHarness::new(db.clone(), detector);
    let handler = handler
        .with_background_activity_probe(Arc::new(FixedDescendantProbe(1)))
        .with_background_children_horizon_secs(0);

    let outcome = handler.on_stop(&execution_id).await;
    assert!(
        matches!(outcome, StopOutcome::AwaitingInput),
        "an expired background-children horizon must fall back to the normal produce-a-PR nudge; got {outcome:?}",
    );
    let queued = probes.snapshot();
    assert_eq!(
        queued.len(),
        1,
        "the normal nudge must fire once the horizon has elapsed"
    );
    assert_eq!(queued[0].1, PROBE_NO_PR);
}

#[tokio::test]
async fn indeterminate_background_child_probe_fails_open_to_nudge() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _product_id, _chore_id, execution_id) = fixture(workspace.path());
    let detector = StubPrDetector::ok(None);
    let TestHarness { handler, probes, .. } = TestHarness::new(db, detector);
    let handler = handler.with_background_activity_probe(Arc::new(FailingDescendantProbe));

    let outcome = handler.on_stop(&execution_id).await;
    assert_eq!(outcome, StopOutcome::AwaitingInput);
    assert_eq!(probes.snapshot(), [(execution_id, PROBE_NO_PR.to_owned())]);
}

// -----------------------------------------------------------
// Operator hold (`bossctl agents hold`). An explicit hold must skip the
// idle-park flow entirely — no nudge, no breaker consultation, no park
// — until released.
// -----------------------------------------------------------

#[tokio::test]
async fn operator_hold_suppresses_nudge_and_never_touches_breaker() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _product_id, _chore_id, execution_id) = fixture(workspace.path());
    let detector = StubPrDetector::ok(None);
    let TestHarness {
        handler,
        cube,
        pane,
        probes,
        ..
    } = TestHarness::new(db.clone(), detector);
    let hold_registry = Arc::new(crate::hold_registry::HoldRegistry::new());
    hold_registry.hold(&execution_id, Some("debugging by hand".to_owned()), 0);
    let handler = handler
        .with_max_unproductive_nudges(2)
        .with_hold_registry(hold_registry);

    for _ in 0..5 {
        let outcome = handler.on_stop(&execution_id).await;
        assert!(
            matches!(outcome, StopOutcome::Held { .. }),
            "every Stop on a held execution must be Held; got {outcome:?}",
        );
    }

    assert!(probes.snapshot().is_empty(), "a held execution must never be nudged");
    assert!(
        cube.release_calls.lock().await.is_empty(),
        "a held execution's lease must never be released",
    );
    assert!(
        pane.calls.lock().await.is_empty(),
        "a held execution's pane must never be torn down",
    );
    let items = db.list_attention_items(&execution_id).unwrap();
    assert!(
        !items.iter().any(|i| i.kind == NUDGE_BREAKER_ATTENTION_KIND),
        "a hold must not masquerade as a breaker trip",
    );
}

#[tokio::test]
async fn releasing_a_hold_resumes_normal_nudging() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _product_id, _chore_id, execution_id) = fixture(workspace.path());
    let detector = StubPrDetector::ok(None);
    let TestHarness { handler, probes, .. } = TestHarness::new(db.clone(), detector);
    let hold_registry = Arc::new(crate::hold_registry::HoldRegistry::new());
    hold_registry.hold(&execution_id, None, 0);
    let handler = handler.with_hold_registry(hold_registry.clone());

    let held_outcome = handler.on_stop(&execution_id).await;
    assert!(matches!(held_outcome, StopOutcome::Held { .. }), "got {held_outcome:?}");

    hold_registry.release(&execution_id);
    let outcome = handler.on_stop(&execution_id).await;
    assert!(
        matches!(outcome, StopOutcome::AwaitingInput),
        "releasing the hold must resume the normal produce-a-PR nudge; got {outcome:?}",
    );
    assert_eq!(probes.snapshot().len(), 1);
}

// -----------------------------------------------------------
// revision_implementation stop-boundary fix (T-this).
//
// A `revision_implementation` execution must NEVER be told to
// `gh pr create` — the revision's job is to push a new commit to
// the parent task's EXISTING PR branch.  Two sub-cases pinned:
//   1. execution.pr_url was not stamped (older exec) but chain root
//      has a pr_url: chain-root lookup finds the bound PR. The
//      SHA-delta gate is Inapplicable (no `pr_head_before` snapshot
//      either), so the stuck-revision fix routes this
//      through the satisfied-deliverable gate instead of the old
//      "push to existing PR" nudge — see
//      `revision_on_stop_no_pr_head_before_snapshot_*` above for the
//      finalize/await coverage. This test pins the still-load-bearing
//      half of the original fix: PROBE_NO_PR must never fire.
//   2. No bound PR resolvable at all (anomalous data): park instead
//      of contradicting the worker with PROBE_NO_PR.
// -----------------------------------------------------------

#[tokio::test]
async fn revision_with_null_execution_pr_url_falls_back_to_chain_root_pr() {
    // T-this regression: a `revision_implementation` execution whose
    // `execution.pr_url` is NULL (created before reliable stamping)
    // must not receive PROBE_NO_PR ("open a new PR with `gh pr create`").
    // The chain-root lookup must find the parent chore's pr_url and
    // return `probe_push_to_existing_pr` instead.
    let workspace = tempdir().unwrap();
    let parent_pr_url = "https://github.com/spinyfin/mono/pull/966";
    let (_dir, db, _product_id, _revision_id, execution_id) =
        revision_fixture_no_execution_pr_url(workspace.path(), parent_pr_url);
    // Cold-path detector returns None — correct for revisions which
    // have no branch of their own.
    let detector = StubPrDetector::ok(None);

    let TestHarness { handler, probes, .. } = TestHarness::new(db.clone(), detector);

    let outcome = handler.on_stop(&execution_id).await;
    assert_eq!(
        outcome,
        StopOutcome::AwaitingInput,
        "revision with no execution.pr_url must request a completion recheck",
    );
    // A chain-root PR must lead to a completion recheck, not a create/push request.
    let queued = probes.snapshot();
    assert_eq!(queued.len(), 1);
    assert!(queued[0].1.contains("Recheck the existing PR"));
    assert!(queued[0].1.contains("Do not create an empty commit"));
}

#[tokio::test]
async fn revision_with_no_bound_pr_parks_instead_of_nudging_create() {
    // Safety net: if even the chain-root lookup yields no PR URL
    // (anomalous data — e.g. chain root never opened a PR), the
    // revision execution must be parked rather than nudged with
    // PROBE_NO_PR.  A parked revision surfaces as an attention item
    // for a human to investigate; PROBE_NO_PR would contradict the
    // worker's own task instructions.
    use crate::work::{FakePrStateChecker, PrOpenState};
    use boss_protocol::CreateRevisionInput;

    let workspace = tempdir().unwrap();
    let dir = tempdir().unwrap();
    let path = dir.path().join("boss.db");
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(path).unwrap());
    let product = create_test_product_named(&db, "Boss-revision-no-pr-test");
    // Parent chore with NO pr_url (never opened a PR).
    let parent = create_test_chore_manual(&db, product.id.clone(), "Parent chore no PR");
    // Manually set parent to in_review WITHOUT a pr_url so the
    // revision gate passes (bypassed via direct SQL) but the chain
    // root has no PR to resolve.
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'in_review' WHERE id = ?1",
            rusqlite::params![parent.id],
        )
        .unwrap();
        // Force the revision gate to see Open by setting a temporary
        // pr_url, create the revision, then clear it.
        conn.execute(
            "UPDATE tasks SET pr_url = 'https://github.com/spinyfin/mono/pull/999' WHERE id = ?1",
            rusqlite::params![parent.id],
        )
        .unwrap();
    }
    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let revision = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(parent.id.clone())
                .description("Fix conflict — no PR scenario")
                .build(),
            &checker,
        )
        .unwrap();
    // Clear the parent pr_url so the chain-root lookup yields None.
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET pr_url = NULL WHERE id = ?1",
            rusqlite::params![parent.id],
        )
        .unwrap();
    }
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(revision.id.clone())
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Ready)
                .repo_remote_url("git@github.com:spinyfin/mono.git")
                .prefer_is_soft(true)
                .build(),
        )
        .unwrap();
    let (execution, run) = db
        .start_execution_run(
            &execution.id,
            "worker-1",
            "mono",
            "lease-1",
            "mono-agent-001",
            workspace.path().to_str().unwrap(),
        )
        .unwrap();
    finish_run_worker_pane_alive(&db, &execution.id, &run.id, Some("spawned revision worker pane"));

    let detector = StubPrDetector::ok(None);

    let TestHarness { handler, probes, .. } = TestHarness::new(db.clone(), detector);

    let outcome = handler.on_stop(&execution.id).await;
    assert!(
        matches!(outcome, StopOutcome::NudgeBreakerParked { .. }),
        "revision with no resolvable bound PR must park, not produce PROBE_NO_PR; got {outcome:?}",
    );
    let queued = probes.snapshot();
    assert!(
        queued.is_empty(),
        "no probe must be queued when parking a revision with no bound PR; got {queued:?}",
    );
    let items = db.list_attention_items(&execution.id).unwrap();
    assert!(
        items.iter().any(|i| i.kind == NUDGE_BREAKER_ATTENTION_KIND),
        "parking must file an attention item",
    );
    // Critical: PROBE_NO_PR must never be queued.
    assert!(
        queued.iter().all(|(_, t)| t != PROBE_NO_PR),
        "revision must never receive PROBE_NO_PR",
    );
}

#[tokio::test]
async fn nudge_breaker_resets_after_worker_finally_opens_pr() {
    // A worker that gets nudged a couple of times and THEN opens a
    // real PR must finalize cleanly — the accumulated nudge count is
    // reset on finalize, so it doesn't carry over to poison a later
    // cycle.
    let workspace = tempdir().unwrap();
    let (_dir, db, _product_id, chore_id, execution_id) = fixture(workspace.path());
    // First two stops find no PR; the third finds a fresh PR.
    let detector = StubPrDetector::ok(None);

    let TestHarness { handler, .. } = TestHarness::new(db.clone(), detector.clone());

    assert!(matches!(
        handler.on_stop(&execution_id).await,
        StopOutcome::AwaitingInput
    ));
    assert!(matches!(
        handler.on_stop(&execution_id).await,
        StopOutcome::AwaitingInput
    ));
    // The worker finally opens a real PR before the breaker trips.
    detector
        .set_result(PrStatus::Fresh {
            url: "https://github.com/foo/bar/pull/77".to_owned(),
        })
        .await;
    let final_outcome = handler.on_stop(&execution_id).await;
    // chore_implementation holds task and enqueues reviewer.
    assert!(
        matches!(final_outcome, StopOutcome::ReviewerEnqueued { .. }),
        "the worker's real PR must finalize; got {final_outcome:?}",
    );
    match db.get_work_item(&chore_id).unwrap() {
        WorkItem::Chore(t) => assert_eq!(t.status, TaskStatus::Active),
        other => panic!("expected chore, got {other:?}"),
    }
}
