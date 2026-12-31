use super::*;
use std::os::unix::fs::PermissionsExt;

#[tokio::test]
async fn openrouter_home_keeps_policy_credentials_and_telemetry_separate() {
    let tmp = tempfile::tempdir().unwrap();
    let workspace = tmp.path().join("workspace");
    let host = tmp.path().join("host");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&host).unwrap();
    let key = tmp.path().join("key");
    std::fs::write(&key, "  OPENROUTER_TEST_CANARY\n").unwrap();
    let options = OpencodeProvisionOptions::builder()
        .homes_root(tmp.path().join("homes"))
        .transcripts_root(tmp.path().join("transcripts"))
        .host_home(host)
        .token_file(key)
        .bedrock_endpoint("http://127.0.0.1:18001/api/v1")
        .build();
    let driver = OpencodeBedrockDriver::with_profile_options(&OPENROUTER_PROFILE, options.clone());
    let runtime = driver
        .provision_workspace(&workspace, "brief", "openrouter-home")
        .await
        .unwrap()
        .unwrap();
    let state = OpencodeRuntimeState::from_driver_runtime_state(&runtime).unwrap();
    let home = &state.opencode_home;
    let read_json = |file: &str| -> Value { serde_json::from_slice(&std::fs::read(home.join(file)).unwrap()).unwrap() };
    let config = read_json("xdg/config/opencode/opencode.json");
    assert_eq!(config["model"], openrouter_models::MODEL_OPTION);
    assert_eq!(config["small_model"], config["model"]);
    assert_eq!(config["provider"]["openrouter"]["npm"], "@openrouter/ai-sdk-provider");
    assert_eq!(
        config["provider"]["openrouter"]["options"]["baseURL"],
        "http://127.0.0.1:18001/api/v1"
    );
    assert!(config["provider"].get("amazon-bedrock").is_none());
    let policy = read_json("openrouter-policy.json");
    assert_eq!(policy["model"], openrouter_models::DEEPSEEK_FLASH_MODEL);
    assert_eq!(
        policy["approved_providers"],
        serde_json::json!(openrouter_models::DEEPSEEK_FLASH.approved_provider_names())
    );
    assert_eq!(policy["provider"]["zdr"], true);
    assert_eq!(policy["provider"]["data_collection"], "deny");
    assert_eq!(
        policy["provider"]["only"],
        serde_json::json!(openrouter_models::DEEPSEEK_FLASH.endpoint_tags())
    );
    assert_eq!(policy["provider"]["quantizations"], serde_json::json!(["fp8"]));
    assert!(policy["provider"].get("order").is_none());
    // DeepSeek keeps OpenRouter's own host choice and stickiness.
    assert!(policy.get("host_preference").is_none());
    assert_eq!(policy["check_response_host"], true);
    let secret = home.join("openrouter-key");
    assert_eq!(std::fs::read_to_string(&secret).unwrap(), "OPENROUTER_TEST_CANARY");
    assert_eq!(std::fs::metadata(&secret).unwrap().permissions().mode() & 0o777, 0o600);
    assert!(!home.join("bedrock-token").exists());
    assert!(!config.to_string().contains("OPENROUTER_TEST_CANARY"));
    assert!(!policy.to_string().contains("OPENROUTER_TEST_CANARY"));
    let tools = crate::scoped_home::HostToolPaths::from_isolated_home(&options.host_home);
    let env = config::environment_with_for(&OPENROUTER_PROFILE, home, &tools);
    assert!(env.contains(&EnvDirective::ExportFromFile(
        "BOSS_OPENROUTER_API_KEY".into(),
        secret.clone()
    )));
    assert!(
        !env.iter()
            .any(|entry| matches!(entry, EnvDirective::Set(key, _) if key.starts_with("AWS_")))
    );
    let launch = driver
        .acp_worker_launch(Some(&runtime), "openrouter-home", &workspace)
        .unwrap();
    assert_eq!(
        launch.session_config.expected_model_option.as_deref(),
        Some(openrouter_models::DEEPSEEK_FLASH_MODEL_OPTION)
    );
    assert!(launch.throttle_events_path().is_none());
    match driver.pane_conversation("openrouter-home").unwrap() {
        PaneConversation::ConversationFeed {
            launch_credential,
            throttle_events,
            ..
        } => {
            assert_eq!(launch_credential, Some(secret.clone()));
            assert!(throttle_events.is_none());
        }
        other => panic!("expected redacted conversation feed, got {other:?}"),
    }
    std::fs::write(&state.journal_path, "retained journal").unwrap();
    driver
        .teardown_workspace(Some(&workspace), "openrouter-home", Some(&runtime))
        .await
        .unwrap();
    assert!(!secret.exists());
    assert_eq!(
        std::fs::read_to_string(&state.journal_path).unwrap(),
        "retained journal"
    );
}

#[test]
fn openrouter_errors_hold_for_thirty_minutes_without_echoing_provider_text() {
    let driver = OpencodeBedrockDriver::for_profile(&OPENROUTER_PROFILE);
    for (class, expected) in [
        ("authentication", "401"),
        ("credits_exhausted", "402"),
        ("rate_limited", "429"),
        ("no_compliant_provider", "zero-data-retention"),
        ("unapproved_provider", "unapproved provider"),
        ("unverified_provider", "does not show which host"),
        ("forbidden", "403"),
    ] {
        let text = format!("APIError: boss_openrouter_error={class} secret-canary");
        let signal = driver.extract_provider_limit(&text, 100).unwrap();
        assert!(signal.provider_message.contains(expected), "{signal:?}");
        assert!(!signal.provider_message.contains("secret-canary"));
        assert_eq!(signal.wait_secs(100), Some(1800));
        assert_eq!(signal.reset_epoch_s, Some(1900));
        assert_eq!(driver.classify_error(&text), WorkerErrorClass::QuotaExhausted);
    }
    for ordinary in [
        "request id 429",
        "HTTP 401 in test output",
        "boss_openrouter_error=authentication_extra",
        "boss_openrouter_error=provider_error",
    ] {
        assert!(driver.extract_provider_limit(ordinary, 100).is_none());
    }
}

#[tokio::test]
async fn openrouter_kill_switch_refuses_retained_driver_instances_before_credentials_or_spawn() {
    let driver = OpencodeBedrockDriver::for_profile(&OPENROUTER_PROFILE);
    let _off = crate::test_support::openrouter::enabled(false);
    assert!(
        driver
            .check_cli_admission()
            .unwrap_err()
            .to_string()
            .contains("openrouter_opencode_acp")
    );
    assert!(
        driver
            .provision_workspace(Path::new("/unused"), "brief", "run")
            .await
            .unwrap_err()
            .to_string()
            .contains("openrouter_opencode_acp")
    );
    let plan = driver.spawn_invocation(SpawnRequest {
        model: openrouter_models::MODEL,
        effort: None,
        settings_path: None,
        non_opus_auto_mode: false,
        permission_mode_override: None,
        run_id: Some("run"),
    });
    assert!(plan.command.contains("openrouter_opencode_acp"));
    assert!(plan.env.is_empty());
}

#[test]
fn openrouter_inputs_do_not_resolve_bedrock_credentials_or_endpoints() {
    let tmp = tempfile::tempdir().unwrap();
    let key = tmp.path().join("openrouter-key");
    let bedrock = tmp.path().join("bedrock-token");
    std::fs::write(&bedrock, "BEDROCK_CANARY").unwrap();
    let _bedrock = crate::test_support::bedrock_inputs_override(&bedrock, Some("http://localhost:18002"));
    let _openrouter =
        crate::test_support::openrouter::openrouter_inputs_override(&key, Some("http://localhost:18003/api/v1"));
    assert!(crate::openrouter_credentials::read_key().is_none());
    assert!(crate::openrouter_credentials::probe_credentials().is_err());
    std::fs::write(&key, "\n  OPENROUTER_CANARY \n").unwrap();
    assert_eq!(
        crate::openrouter_credentials::read_key().as_deref(),
        Some("OPENROUTER_CANARY")
    );
    assert!(crate::openrouter_credentials::probe_credentials().is_ok());
    assert_eq!(
        OPENROUTER_PROFILE.default_endpoint_override().as_deref(),
        Some("http://localhost:18003/api/v1")
    );
    assert_eq!(
        BEDROCK_PROFILE.default_endpoint_override().as_deref(),
        Some("http://localhost:18002")
    );
    assert_eq!(
        openrouter_models::policy_for(
            &openrouter_models::DEEPSEEK_FLASH,
            Some("https://unexpected.example/api/v1"),
            true
        )["base_url"],
        openrouter_models::API_BASE_URL
    );
    assert!(!openrouter_models::accepts_model("deepseek/deepseek-v4.1-flash"));
    assert!(!openrouter_models::accepts_model("global.amazon.ergo-1.0"));
    assert!(openrouter_models::accepts_model(openrouter_models::ERGO_MODEL));
    assert!(openrouter_models::accepts_model(openrouter_models::ERGO_MODEL_OPTION));
}

#[tokio::test]
async fn openrouter_ergo_provisions_model_policy_and_expected_model_option() {
    let tmp = tempfile::tempdir().unwrap();
    let workspace = tmp.path().join("workspace");
    let host = tmp.path().join("host");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&host).unwrap();
    let key = tmp.path().join("key");
    std::fs::write(&key, "OPENROUTER_ERGO_CANARY\n").unwrap();
    let options = OpencodeProvisionOptions::builder()
        .homes_root(tmp.path().join("homes"))
        .transcripts_root(tmp.path().join("transcripts"))
        .host_home(host)
        .token_file(key)
        .bedrock_endpoint("http://127.0.0.1:18004/api/v1")
        .build();
    let driver = OpencodeBedrockDriver::with_profile_options(&OPENROUTER_PROFILE, options);

    // Unsupported/undated models are refused before provisioning.
    for bad in ["deepseek/deepseek-v4.1-flash", "global.amazon.ergo-1.0"] {
        assert!(
            driver
                .provision_workspace_for_model(
                    &workspace,
                    "brief",
                    "bad-model",
                    ExecutionWorkspaceKind::Cube,
                    Some(bad)
                )
                .await
                .is_err(),
            "expected refusal for {bad}"
        );
    }

    let runtime = driver
        .provision_workspace_for_model(
            &workspace,
            "brief",
            "openrouter-ergo",
            ExecutionWorkspaceKind::Cube,
            Some(openrouter_models::ERGO_MODEL),
        )
        .await
        .unwrap()
        .unwrap();
    let state = OpencodeRuntimeState::from_driver_runtime_state(&runtime).unwrap();
    let read_json = |file: &str| -> Value {
        serde_json::from_slice(&std::fs::read(state.opencode_home.join(file)).unwrap()).unwrap()
    };

    let config = read_json("xdg/config/opencode/opencode.json");
    assert_eq!(config["model"], openrouter_models::ERGO_MODEL_OPTION);
    assert_eq!(config["small_model"], openrouter_models::ERGO_MODEL_OPTION);
    assert_eq!(
        config["provider"]["openrouter"]["models"][openrouter_models::ERGO_MODEL]["limit"]["context"],
        1_048_568
    );
    assert_eq!(
        config["provider"]["openrouter"]["models"][openrouter_models::ERGO_MODEL]["limit"]["output"],
        128_000
    );

    let policy = read_json("openrouter-policy.json");
    assert_eq!(policy["model"], openrouter_models::ERGO_MODEL);
    assert_eq!(policy["provider"]["zdr"], true);
    assert_eq!(policy["provider"]["data_collection"], "deny");
    assert_eq!(
        policy["provider"]["quantizations"],
        serde_json::json!(["fp4", "mxfp4", "unknown"])
    );
    assert!(policy["provider"].get("order").is_none());
    assert_eq!(policy["check_response_host"], true);
    assert_eq!(policy["host_preference"][0]["tag"], "reka");
    assert_eq!(policy["host_preference"][0]["provider_name"], "Reka");
    let tags = openrouter_models::ERGO.endpoint_tags();
    assert!(tags.len() >= 3);
    assert!(!tags.contains(&"akashml/fp4"));
    assert!(!tags.contains(&"chutes/mxfp4"));
    assert!(!tags.contains(&"amazon-bedrock/us"));
    assert_eq!(policy["provider"]["only"], serde_json::json!(tags));
    assert_eq!(
        policy["approved_providers"],
        serde_json::json!(openrouter_models::ERGO.approved_provider_names())
    );
    assert!(
        openrouter_models::ERGO
            .endpoints
            .iter()
            .filter(|endpoint| endpoint.precision.is_none())
            .count()
            >= 2,
        "expected unstated-precision hosts Reka and Amazon Bedrock"
    );

    let launch = driver
        .acp_worker_launch(Some(&runtime), "openrouter-ergo", &workspace)
        .unwrap();
    assert_eq!(
        launch.session_config.expected_model_option.as_deref(),
        Some(openrouter_models::ERGO_MODEL_OPTION)
    );
    // Restart readoption with persisted JSON preserves model_option.
    let reparsed = OpencodeRuntimeState::from_driver_runtime_state(&runtime).unwrap();
    assert_eq!(
        reparsed.model_option.as_deref(),
        Some(openrouter_models::ERGO_MODEL_OPTION)
    );
    driver
        .teardown_workspace(Some(&workspace), "openrouter-ergo", Some(&runtime))
        .await
        .unwrap();
}

#[tokio::test]
async fn host_check_off_refuses_ergo_and_launches_deepseek_with_the_same_routing_policy() {
    let tmp = tempfile::tempdir().unwrap();
    let workspace = tmp.path().join("workspace");
    let host = tmp.path().join("host");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&host).unwrap();
    let key = tmp.path().join("key");
    std::fs::write(&key, "OPENROUTER_TEST_CANARY\n").unwrap();
    let options = OpencodeProvisionOptions::builder()
        .homes_root(tmp.path().join("homes"))
        .transcripts_root(tmp.path().join("transcripts"))
        .host_home(host)
        .token_file(key)
        .bedrock_endpoint("http://127.0.0.1:18005/api/v1")
        .build();
    let driver = OpencodeBedrockDriver::with_profile_options(&OPENROUTER_PROFILE, options);
    let _off = crate::test_support::openrouter::host_check(false);

    for ergo in [openrouter_models::ERGO_MODEL, openrouter_models::ERGO_MODEL_OPTION] {
        let error = driver
            .provision_workspace_for_model(
                &workspace,
                "brief",
                "ergo-off",
                ExecutionWorkspaceKind::Cube,
                Some(ergo),
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("openrouter_response_host_check"), "{error}");
    }

    let runtime = driver
        .provision_workspace(&workspace, "brief", "deepseek-off")
        .await
        .unwrap()
        .unwrap();
    let state = OpencodeRuntimeState::from_driver_runtime_state(&runtime).unwrap();
    let policy: Value =
        serde_json::from_slice(&std::fs::read(state.opencode_home.join("openrouter-policy.json")).unwrap()).unwrap();
    assert_eq!(policy["check_response_host"], false);
    let checked = openrouter_models::policy_for(&openrouter_models::DEEPSEEK_FLASH, None, true);
    assert_eq!(policy["provider"], checked["provider"]);
    driver
        .teardown_workspace(Some(&workspace), "deepseek-off", Some(&runtime))
        .await
        .unwrap();
}
