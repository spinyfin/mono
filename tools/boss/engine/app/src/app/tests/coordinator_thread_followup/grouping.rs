//! The classifier's answer arrives after a slow model call. Whatever threaded
//! the same turns meanwhile is the conversation's thread, not a second topic.
use super::*;
use boss_protocol::CoordinatorThreadLink;
use std::sync::OnceLock;

type LateState = Arc<OnceLock<(Arc<ServerState>, String)>>;

fn ask() -> SeedTurn {
    SeedTurn::new(1, "I'm a bit confused by this chart", "It shows both stores.")
}

fn breakdown() -> SeedTurn {
    SeedTurn::new(2, "I wanted the breakdown by size", "Measuring it now.")
}

fn promotion(prior: i64) -> String {
    json!({
        "action": "promote_prior_turns", "confidence": 0.9, "prior_turn_uids": [turn_uid(prior)],
        "new_thread": {"title": "Cache hit rate", "status_line": "Measuring by size"}
    })
    .to_string()
}

/// What the reconciler records when `turn` launches a background agent.
fn agent_thread(state: &ServerState, product: &str, turn: &SeedTurn) -> CoordinatorThreadSummary {
    let mut seed = CoordinatorThreadSummary::builder()
        .id(format!("thr_agent_{}", turn.seq))
        .primary_product_id(product)
        .title("Measure cache hit rate by output size")
        .creation_trigger(Trigger::Subagent)
        .created_at(turn.started_at())
        .updated_at(turn.started_at())
        .last_activity_at(turn.started_at())
        .build();
    seed.links.push(CoordinatorThreadLink {
        target_kind: CoordinatorThreadLinkKind::Subagent,
        target_id: format!("{SESSION}:child"),
        product_id: None,
    });
    state
        .work_db
        .reconcile_coordinator_thread(&seed, &[turn_uid(turn.seq)], "engine_subagent", false)
        .unwrap()
}

/// Answers with `answer`, running `meanwhile` while the model call is open.
async fn racing(
    answer: String,
    meanwhile: impl Fn(&ServerState, &str) + Send + Sync + 'static,
) -> (Arc<ServerState>, tempfile::TempDir, String) {
    let late = LateState::default();
    let seen = late.clone();
    let server = loopback(move |_, _| {
        let (state, product) = seen.get().unwrap();
        meanwhile(state, product);
        answer.clone()
    })
    .await;
    let (state, dir) = state_for(&server);
    let product = product(&state);
    assert!(late.set((state.clone(), product.clone())).is_ok());
    (state, dir, product)
}

fn only_thread(state: &ServerState, product: &str) -> CoordinatorThreadSummary {
    let mut threads = all_threads(state, product);
    assert_eq!(threads.len(), 1, "{threads:#?}");
    threads.remove(0)
}

#[tokio::test]
async fn an_agent_recorded_during_the_model_call_shares_the_conversations_thread() {
    let (state, _dir, product) = racing(promotion(1), |state, product| {
        agent_thread(state, product, &breakdown());
    })
    .await;
    seed_history(&state, &product, &[ask(), breakdown()]);
    run(&state, work_for(&product, &breakdown())).await;

    let thread = only_thread(&state, &product);
    assert_eq!(thread.title, "Cache hit rate");
    assert_eq!(thread.links.len(), 1);
    for turn in [ask(), breakdown()] {
        assert_eq!(thread_ids_for(&state, &turn), std::slice::from_ref(&thread.id));
    }
}

#[tokio::test]
async fn the_next_message_joins_the_thread_its_earlier_turn_gained_meanwhile() {
    let next = || SeedTurn::new(3, "Fix the dashboard too", "Filed.");
    let (state, _dir, product) = racing(promotion(2), move |state, product| {
        agent_thread(state, product, &breakdown());
    })
    .await;
    let dashboard = chore(&state, &product, "Fix the dashboard");
    let mut filing = next();
    filing.latent = vec![dashboard.clone()];
    seed_history(&state, &product, &[ask(), breakdown(), filing.clone()]);
    run(&state, work_for(&product, &filing)).await;

    let thread = only_thread(&state, &product);
    assert_eq!(thread.id, "thr_agent_2");
    assert!(thread.links.iter().any(|link| link.target_id == dashboard));
    assert_eq!(thread_ids_for(&state, &filing), std::slice::from_ref(&thread.id));
}

#[tokio::test]
async fn a_turn_whose_agent_opened_a_thread_is_still_placed_in_its_conversation() {
    let server = replying(promotion(1)).await;
    let (state, _dir) = state_for(&server);
    let product = product(&state);
    let turns = [ask(), breakdown()];
    seed_history(&state, &product, &turns);
    agent_thread(&state, &product, &turns[1]);
    let now = BASE_MS + 10 * 60_000;
    let history = [imported(&turns[1], now - 60_000, now - 55_000)];
    let attribution = AttributionSnapshot {
        turns: vec![span(&turns[1], TurnKind::Operator, true, None)],
        ..Default::default()
    };
    let flag = boss_feature_flags::COORDINATOR_THREAD_TOPIC_GROUPING_FLAG;
    state.feature_flags.set(flag, false).unwrap();
    let off = Tracker::default().collect(&state, &attribution, &history, &[], now);
    assert!(off.turns.is_empty(), "the kill switch restores the old selection");

    state.feature_flags.set(flag, true).unwrap();
    let work = Tracker::default().collect(&state, &attribution, &history, &[], now);
    assert_eq!(work.turns.len(), 1);
    // The archived turn is dated by the seeded history, not the import above.
    run(&state, work_for(&product, &turns[1])).await;
    let thread = only_thread(&state, &product);
    assert_eq!(thread_ids_for(&state, &turns[0]), std::slice::from_ref(&thread.id));
}

#[tokio::test]
async fn a_changed_subject_with_its_own_agent_keeps_its_own_thread() {
    let server = replying(json!({"action": "none", "confidence": 0.9}).to_string()).await;
    let (state, _dir) = state_for(&server);
    let product = product(&state);
    let viewer = SeedTurn::new(3, "Make the thread viewer fit three items", "On it.");
    seed_history(&state, &product, &[ask(), breakdown(), viewer.clone()]);
    let cache = agent_thread(&state, &product, &breakdown());
    let own = agent_thread(&state, &product, &viewer);
    run(&state, work_for(&product, &viewer)).await;
    assert_eq!(server.calls(), 1);
    assert_eq!(all_threads(&state, &product).len(), 2);
    assert_eq!(thread_ids_for(&state, &viewer), [own.id]);
    assert_eq!(thread_ids_for(&state, &breakdown()), [cache.id]);
}

#[tokio::test]
async fn with_grouping_off_the_classifier_promotes_as_before() {
    let (state, _dir, product) = racing(promotion(1), |state, product| {
        agent_thread(state, product, &breakdown());
    })
    .await;
    state
        .feature_flags
        .set(boss_feature_flags::COORDINATOR_THREAD_TOPIC_GROUPING_FLAG, false)
        .unwrap();
    seed_history(&state, &product, &[ask(), breakdown()]);
    run(&state, work_for(&product, &breakdown())).await;
    assert_eq!(all_threads(&state, &product).len(), 2);
}
