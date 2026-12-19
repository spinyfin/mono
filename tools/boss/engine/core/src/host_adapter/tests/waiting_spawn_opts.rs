use super::*;

#[test]
fn remote_spawn_opts_carry_waiting_kill_switches_without_feature_flags() {
    let dir = tempfile::tempdir().unwrap();
    let flags = boss_feature_flags::FeatureFlagsStore::new(dir.path().join("flags.toml"));
    let defaults = remote_spawn_opts(&flags, 0, None, None);
    assert!(defaults.feature_flags.is_none());
    assert!(!defaults.disable_native_command_waiting);
    assert!(!defaults.restore_in_turn_polling);
    flags
        .set(boss_feature_flags::NATIVE_COMMAND_WAITING_FLAG, false)
        .unwrap();
    flags
        .set(boss_feature_flags::END_TURN_WHILE_WAITING_FLAG, false)
        .unwrap();
    let rolled = remote_spawn_opts(&flags, 0, None, None);
    assert!(rolled.feature_flags.is_none());
    assert!(rolled.disable_native_command_waiting);
    assert!(rolled.restore_in_turn_polling);
}

#[test]
fn ssh_preparation_honours_waiting_kill_switches() {
    let dir = tempfile::tempdir().unwrap();
    let flags = Arc::new(boss_feature_flags::FeatureFlagsStore::new(
        dir.path().join("flags.toml"),
    ));
    let adapter = ssh_adapter("spoke", "spoke.example").with_feature_flags(flags.clone());
    let db = &adapter.work_db;
    let product = crate::test_support::create_test_product(db);
    let chore = crate::test_support::create_test_chore(db, &product.id, "Widget import");
    let execution = crate::test_support::create_ready_chore_execution(db, &chore.id);
    let item = WorkItem::Chore(chore);
    for (native, end_turn) in [(true, true), (false, true), (false, false)] {
        flags
            .set(boss_feature_flags::NATIVE_COMMAND_WAITING_FLAG, native)
            .unwrap();
        flags
            .set(boss_feature_flags::END_TURN_WHILE_WAITING_FLAG, end_turn)
            .unwrap();
        let opts = remote_spawn_opts(&flags, 0, Some(true), None);
        assert!(opts.feature_flags.is_none());
        assert_eq!(opts.disable_native_command_waiting, !native);
        assert_eq!(opts.restore_in_turn_polling, !end_turn);
        let launch = adapter
            .prepare_launch(
                crate::hub_spawn::RemoteLaunchInput::builder()
                    .db(db)
                    .execution(&execution)
                    .item(&item)
                    .driver_slug("claude")
                    .lease_id("lease")
                    .host("spoke")
                    .workspace_path(Path::new("/remote/ws"))
                    .events_socket_path(Path::new("/remote/events.sock"))
                    .boss_event_path(Path::new(REMOTE_BOSS_EVENT_BIN))
                    .opts(opts)
                    .prompt_text("prompt")
                    .build(),
            )
            .unwrap();
        assert_eq!(launch.launch_options.disable_native_command_waiting, !native);
        assert_eq!(launch.launch_options.restore_in_turn_polling, !end_turn);
    }
}
