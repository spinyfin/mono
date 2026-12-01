use super::*;

const ENCODED_ARMS: &str = r#"{"coord_alpha":"treatment"}"#;
const LATER_ARMS: &str = r#"{"coord_beta":"treatment"}"#;

#[tokio::test]
async fn start_new_persists_experiment_arms_and_adoption_does_not_rewrite_them() {
    let (db, tmux, _server, dir) = fixture(FakeTmux::new(vec![], None, "0"));
    let mut spawn = spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe);
    spawn.experiment_arms = Some(ENCODED_ARMS);
    let created = ensure_for_attach(&spawn).await.unwrap();
    assert_eq!(created.experiment_arms.as_deref(), Some(ENCODED_ARMS));
    assert_eq!(
        db.coordinator_tmux_record()
            .unwrap()
            .unwrap()
            .experiment_arms
            .as_deref(),
        Some(ENCODED_ARMS),
        "spawn intent must round-trip the encoded arm set"
    );

    let (tmux, _server) = tmux_for(FakeTmux::new(
        vec![COORDINATOR_SESSION_NAME],
        Some(&created.spawn_token),
        "0",
    ));
    let mut later = spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe);
    later.experiment_arms = Some(LATER_ARMS);
    let adopted = ensure_for_attach(&later).await.unwrap();
    assert_eq!(adopted.spawn_token, created.spawn_token);
    assert_eq!(
        adopted.experiment_arms.as_deref(),
        Some(ENCODED_ARMS),
        "a later flag flip on CoordinatorSpawn must not rewrite launch-time arms"
    );
    assert_eq!(
        db.coordinator_tmux_record()
            .unwrap()
            .unwrap()
            .experiment_arms
            .as_deref(),
        Some(ENCODED_ARMS)
    );
}

#[tokio::test]
async fn start_new_without_arms_leaves_the_record_unrecorded() {
    let (db, tmux, _server, dir) = fixture(FakeTmux::new(vec![], None, "0"));
    let created = ensure_for_attach(&spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe))
        .await
        .unwrap();
    assert_eq!(created.experiment_arms, None);
    assert_eq!(
        db.coordinator_tmux_record().unwrap().unwrap().experiment_arms,
        None,
        "a spawn that did not resolve arms must read back as None"
    );
}

#[tokio::test]
async fn a_replacement_session_records_the_arms_in_force_at_the_new_spawn() {
    let (db, tmux, _server, dir) = fixture(FakeTmux::new(vec![], None, "0"));
    let mut first = spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe);
    first.experiment_arms = Some(ENCODED_ARMS);
    let created = ensure_for_attach(&first).await.unwrap();
    assert_eq!(created.experiment_arms.as_deref(), Some(ENCODED_ARMS));

    let (tmux, _server) = tmux_for(FakeTmux::new(vec![], None, "0"));
    let mut replacement = spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe);
    replacement.experiment_arms = Some(LATER_ARMS);
    let replaced = ensure_for_attach(&replacement).await.unwrap();
    assert_ne!(replaced.spawn_token, created.spawn_token);
    assert_eq!(
        replaced.experiment_arms.as_deref(),
        Some(LATER_ARMS),
        "a new session records the arms resolved at its own spawn"
    );
}

#[tokio::test]
async fn start_new_passes_autocompact_flag_only_when_auto_compact_window_is_set() {
    let (db, tmux, server, dir) = fixture(FakeTmux::new(vec![], None, "0"));
    let control = spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe);
    ensure_for_attach(&control).await.unwrap();
    let control_cmd = new_session_command(&server.calls()).expect("control new-session");
    assert!(
        !control_cmd.contains("--autocompact"),
        "control coordinator launch must omit --autocompact: {control_cmd}"
    );

    let (db, tmux, server, dir) = fixture(FakeTmux::new(vec![], None, "0"));
    let mut treated = spawn_ctx(&db, &tmux, &tmux, "opus", dir.path(), &NoneProbe);
    treated.experiment_arms = Some(r#"{"coordinator_autocompact":"treatment"}"#);
    treated.auto_compact_window = Some(inbox::COORDINATOR_AUTO_COMPACT_WINDOW);
    let created = ensure_for_attach(&treated).await.unwrap();
    assert_eq!(
        created.experiment_arms.as_deref(),
        Some(r#"{"coordinator_autocompact":"treatment"}"#)
    );
    let treated_cmd = new_session_command(&server.calls()).expect("treated new-session");
    assert!(
        treated_cmd.contains("--autocompact '150k'"),
        "treated coordinator launch must pass --autocompact '150k': {treated_cmd}"
    );
}
