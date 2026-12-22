//! Isolated-engine acceptance for the default-off 5% Bedrock OpenCode route
//! trial and the packaged ACP worker against a local mock ConverseStream peer.
//!
//! Routing (including trial-arm snapshots and ordinary-split Bedrock overflow),
//! credential holds, live `bedrock_opencode_acp` rollback, and 4-class USD
//! pricing run on every host. The ACP worker path (real `boss-agent-host` +
//! packaged opencode 1.19.6) is macOS-only, matching the signed runtime.
//!
//! Cube-leased `PaneSpawnRunner` dispatch cannot run under the Bazel macOS
//! seatbelt (`process-exec` of `tmux` is denied). Packaged tests spawn the
//! same `boss-agent-host -- opencode acp` plan `PaneSpawnRunner` execs after
//! provisioning, against the shared Python ConverseStream peer.
//!
//! Packaged scenarios retain the provisioned permission guards and exercise
//! root/subagent denial, token scrubbing, brief delivery, cancellation,
//! usage, credential errors, throttling retries, and controller takeover.

use std::fs;

use anyhow::{Context, Result, anyhow};
use boss_client::BossClient;
use boss_engine::cost_pricing::RateTableUsdEstimator;
use boss_engine::work::{
    BEDROCK_OPENCODE_TRIAL_5PCT_FLAG, DriverDecision, REASON_ALLOCATION_FAILED, REASON_ALLOCATION_OVERFLOW,
    REASON_TRIAL, WorkDb, experiment_bucket,
};
use boss_engine_driver::opencode::OpencodeProvisionOptions;
use boss_engine_driver::{HARNESS_CODEX, HARNESS_OPENCODE};
use boss_feature_flags::route_trial_spec;
use boss_protocol::{
    CreateChoreInput, CreateExecutionInput, CreateProductInput, DriverTrafficSplit, ExecutionKind, ExecutionStatus,
    FrontendEvent, FrontendRequest, Task, WorkItem,
};
use boss_usage_report::{PricedTokens, UsdEstimator};
use boss_work_db_fixtures::WorkDbFixtures;

mod common;
use common::{TestEngine, TestEngineOptions};

fn hosted_claude_and_bedrock_capabilities() -> Vec<String> {
    vec![
        "drivers-probed=true".to_owned(),
        "driver=claude".to_owned(),
        "driver=bedrock".to_owned(),
    ]
}

fn trial_treatment_buckets() -> u8 {
    route_trial_spec(BEDROCK_OPENCODE_TRIAL_5PCT_FLAG)
        .expect("production trial is collected")
        .treatment_buckets
}

fn enroll_trial_chore(db: &WorkDb, product_id: &str, prefix: &str, treatment: bool) -> Task {
    let buckets = trial_treatment_buckets();
    for i in 0..400 {
        let chore = db
            .fixture_chore(
                CreateChoreInput::builder()
                    .product_id(product_id)
                    .name(format!("{prefix} {i}"))
                    .autostart(false)
                    .build(),
            )
            .expect("create chore");
        let bucket = experiment_bucket(&chore.id, BEDROCK_OPENCODE_TRIAL_5PCT_FLAG);
        if (bucket < buckets) == treatment {
            return chore;
        }
    }
    panic!(
        "could not enroll a {} family in 400 draws",
        if treatment { "treatment" } else { "control" }
    );
}

fn decision_snapshot(db: &WorkDb, execution_id: &str) -> serde_json::Value {
    let raw: Option<String> = db
        .connect()
        .expect("connect")
        .query_row(
            "SELECT split_at_decision FROM execution_driver_decisions WHERE execution_id=?1",
            [execution_id],
            |row| row.get(0),
        )
        .expect("snapshot");
    raw.map(|value| serde_json::from_str(&value).expect("snapshot json"))
        .unwrap_or(serde_json::Value::Null)
}

fn ready_chore(db: &WorkDb, work_item_id: &str) -> boss_protocol::WorkExecution {
    db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(work_item_id)
            .kind(ExecutionKind::ChoreImplementation)
            .status(ExecutionStatus::Ready)
            .build(),
    )
    .expect("create ready execution")
}

fn decide_again(db: &WorkDb, execution_id: &str) -> Result<DriverDecision> {
    db.refresh_execution_driver_decision(execution_id)?
        .context("refreshed driver decision")
}

async fn set_flag(client: &mut BossClient, name: &str, enabled: bool) -> Result<()> {
    match client
        .send_request(&FrontendRequest::SetFeatureFlag {
            name: name.to_owned(),
            enabled,
            source: None,
        })
        .await?
    {
        FrontendEvent::FeatureFlagSet { .. } => Ok(()),
        other => Err(anyhow!("unexpected SetFeatureFlag response: {other:?}")),
    }
}

async fn create_product(client: &mut BossClient) -> Result<String> {
    match client
        .send_request(&FrontendRequest::CreateProduct {
            input: CreateProductInput::builder()
                .name("Boss")
                .repo_remote_url("git@example.com:boss.git")
                .build(),
        })
        .await?
    {
        FrontendEvent::WorkItemCreated {
            item: WorkItem::Product(product),
        } => Ok(product.id),
        other => Err(anyhow!("unexpected CreateProduct response: {other:?}")),
    }
}

#[tokio::test]
async fn isolated_engine_trial_routes_overflows_and_stays_inert_by_default() -> Result<()> {
    let _switch = boss_engine_driver::test_support::bedrock_opencode_override(true);
    let engine = TestEngine::spawn_with(TestEngineOptions {
        on_disk_db: true,
        local_capabilities: Some(hosted_claude_and_bedrock_capabilities()),
        ..Default::default()
    })
    .await?;
    let db = WorkDb::open(engine.db_path.clone())?;
    let mirrored = db.get_metadata(BEDROCK_OPENCODE_TRIAL_5PCT_FLAG)?;
    assert_ne!(mirrored.as_deref(), Some("true"), "the trial ships inert");

    let mut client = BossClient::connect_socket(engine.socket_str()).await?;
    let product_id = create_product(&mut client).await?;
    let off = enroll_trial_chore(&db, &product_id, "e2e off", true);
    let off_exec = ready_chore(&db, &off.id);
    let off_decision = db
        .get_execution_driver_decision(&off_exec.id)?
        .context("off-path decision")?;
    assert_ne!(off_decision.reason, REASON_TRIAL);
    assert_ne!(off_decision.driver.as_deref(), Some("bedrock"));

    set_flag(&mut client, BEDROCK_OPENCODE_TRIAL_5PCT_FLAG, true).await?;
    let treatment = enroll_trial_chore(&db, &product_id, "e2e on", true);
    let treatment_exec = ready_chore(&db, &treatment.id);
    let treatment_decision = db
        .get_execution_driver_decision(&treatment_exec.id)?
        .context("treatment decision")?;
    assert_eq!(treatment_decision.reason, REASON_TRIAL);
    assert_eq!(treatment_decision.driver.as_deref(), Some("bedrock"));
    let treatment_snapshot = decision_snapshot(&db, &treatment_exec.id);
    assert_eq!(
        treatment_snapshot["trial_key"],
        serde_json::json!(BEDROCK_OPENCODE_TRIAL_5PCT_FLAG)
    );
    assert_eq!(treatment_snapshot["trial_arm"], serde_json::json!("treatment"));

    let control = enroll_trial_chore(&db, &product_id, "e2e control", false);
    let control_exec = ready_chore(&db, &control.id);
    let control_decision = db
        .get_execution_driver_decision(&control_exec.id)?
        .context("control decision")?;
    assert_ne!(control_decision.reason, REASON_TRIAL);
    assert_ne!(control_decision.driver.as_deref(), Some("bedrock"));
    let control_snapshot = decision_snapshot(&db, &control_exec.id);
    assert_eq!(
        control_snapshot["trial_key"],
        serde_json::json!(BEDROCK_OPENCODE_TRIAL_5PCT_FLAG)
    );
    assert_eq!(control_snapshot["trial_arm"], serde_json::json!("control"));

    db.connect()?.execute(
        "UPDATE tasks SET reasoning='investigation' WHERE id=?1",
        [&treatment.id],
    )?;
    let ineligible = decide_again(&db, &treatment_exec.id)?;
    assert_ne!(ineligible.reason, REASON_TRIAL);

    db.connect()?
        .execute("UPDATE tasks SET reasoning=NULL WHERE id=?1", [&treatment.id])?;
    set_flag(&mut client, "bedrock_traffic_allocation", false).await?;
    let still_trial = decide_again(&db, &treatment_exec.id)?;
    assert_eq!(still_trial.reason, REASON_TRIAL);
    assert_eq!(still_trial.driver.as_deref(), Some("bedrock"));

    db.connect()?.execute(
        "UPDATE work_executions SET status='running', driver='bedrock' WHERE id=?1",
        [&treatment_exec.id],
    )?;
    let overflow_item = enroll_trial_chore(&db, &product_id, "e2e overflow", true);
    let overflow_exec = ready_chore(&db, &overflow_item.id);
    let overflow = db
        .get_execution_driver_decision(&overflow_exec.id)?
        .context("overflow decision")?;
    assert_eq!(overflow.reason, REASON_ALLOCATION_OVERFLOW);
    assert_ne!(overflow.driver.as_deref(), Some("bedrock"));
    let overflow_snapshot = decision_snapshot(&db, &overflow_exec.id);
    assert_eq!(overflow_snapshot["trial_arm"], serde_json::json!("treatment"));
    Ok(())
}

#[tokio::test]
async fn isolated_engine_ordinary_split_overflows_capped_bedrock() -> Result<()> {
    let _switch = boss_engine_driver::test_support::bedrock_opencode_override(true);
    let engine = TestEngine::spawn_with(TestEngineOptions {
        on_disk_db: true,
        local_capabilities: Some(hosted_claude_and_bedrock_capabilities()),
        ..Default::default()
    })
    .await?;
    let db = WorkDb::open(engine.db_path.clone())?;
    let mut client = BossClient::connect_socket(engine.socket_str()).await?;
    let product_id = create_product(&mut client).await?;
    db.set_driver_traffic_split(DriverTrafficSplit {
        bedrock: 50,
        claude: 50,
        ..DriverTrafficSplit::new(0, 50, 0, 0)
    })?;

    let mut live = None;
    for i in 0..40 {
        let chore = db.fixture_chore(
            CreateChoreInput::builder()
                .product_id(&product_id)
                .name(format!("ordinary live {i}"))
                .autostart(false)
                .build(),
        )?;
        let execution = ready_chore(&db, &chore.id);
        if db
            .get_execution_driver_decision(&execution.id)?
            .is_some_and(|decision| decision.driver.as_deref() == Some("bedrock"))
        {
            db.connect()?.execute(
                "UPDATE work_executions SET status='running', driver='bedrock' WHERE id=?1",
                [&execution.id],
            )?;
            live = Some(execution.id);
            break;
        }
    }
    live.context("ordinary split must place at least one family on Bedrock")?;

    let mut overflowed = None;
    for i in 0..40 {
        let chore = db.fixture_chore(
            CreateChoreInput::builder()
                .product_id(&product_id)
                .name(format!("ordinary overflow {i}"))
                .autostart(false)
                .build(),
        )?;
        let execution = ready_chore(&db, &chore.id);
        let decision = db
            .get_execution_driver_decision(&execution.id)?
            .context("ordinary overflow decision")?;
        assert_ne!(decision.driver.as_deref(), Some("bedrock"));
        if decision.reason == REASON_ALLOCATION_OVERFLOW {
            overflowed = Some(execution.id);
            break;
        }
    }
    let overflow_id = overflowed.context("ordinary-split Bedrock work must overflow the 1-worker cap")?;
    let snapshot = decision_snapshot(&db, &overflow_id);
    assert_eq!(snapshot["bedrock_overflow"], serde_json::json!(true));
    assert_eq!(snapshot["overflow_from"], serde_json::json!("bedrock"));
    Ok(())
}

/// Deterministic reproduction of the background ambient-probe race from Linux CI:
/// when a local capability probe records `drivers-probed=true` without `driver=bedrock`
/// (or a CLI admission probe refuses `"bedrock"` where the macOS-only `opencode`
/// runtime is absent), the control arm's decision snapshot omits `trial_key`
/// (`trial_key == Null`) and ordinary 50/50 split allocation excludes `"bedrock"`.
#[tokio::test]
async fn unhosted_or_cli_refused_local_probe_reproduces_routing_exclusions() -> Result<()> {
    let _switch = boss_engine_driver::test_support::bedrock_opencode_override(true);
    let engine = TestEngine::spawn_with(TestEngineOptions {
        on_disk_db: true,
        local_capabilities: Some(vec!["drivers-probed=true".to_owned()]),
        ..Default::default()
    })
    .await?;
    let db = WorkDb::open(engine.db_path.clone())?;
    let mut client = BossClient::connect_socket(engine.socket_str()).await?;
    let product_id = create_product(&mut client).await?;

    set_flag(&mut client, BEDROCK_OPENCODE_TRIAL_5PCT_FLAG, true).await?;
    let treatment = enroll_trial_chore(&db, &product_id, "repro treatment", true);
    let treatment_exec = ready_chore(&db, &treatment.id);
    let treatment_decision = db
        .get_execution_driver_decision(&treatment_exec.id)?
        .context("treatment decision")?;
    assert_eq!(treatment_decision.reason, REASON_ALLOCATION_FAILED);

    let control = enroll_trial_chore(&db, &product_id, "repro control", false);
    let control_exec = ready_chore(&db, &control.id);
    let control_decision = db
        .get_execution_driver_decision(&control_exec.id)?
        .context("control decision")?;
    assert_eq!(control_decision.reason, REASON_ALLOCATION_FAILED);
    assert_eq!(
        control_snapshot_trial_key(&db, &control_exec.id),
        serde_json::Value::Null
    );

    // Hosting Claude without Bedrock still keeps the family out of the Bedrock
    // trial (`trial_key == Null`) while letting Claude serve ordinary split work.
    db.replace_auto_host_capabilities("local", &["drivers-probed=true".to_owned(), "driver=claude".to_owned()])?;
    let claude_only_control = decide_again(&db, &control_exec.id)?;
    assert_eq!(claude_only_control.driver.as_deref(), Some("claude"));
    assert_eq!(
        control_snapshot_trial_key(&db, &control_exec.id),
        serde_json::Value::Null
    );

    // Restoring hosted capabilities for both drivers re-enables trial enrolment;
    // recording a Linux-style CLI admission refusal for `"bedrock"` then
    // deterministically reproduces the ordinary-split Bedrock exclusion until cleared.
    db.replace_auto_host_capabilities("local", &hosted_claude_and_bedrock_capabilities())?;
    let recovered_treatment = decide_again(&db, &treatment_exec.id)?;
    assert_eq!(recovered_treatment.reason, REASON_TRIAL);
    assert_eq!(recovered_treatment.driver.as_deref(), Some("bedrock"));
    let recovered_control = decide_again(&db, &control_exec.id)?;
    assert_eq!(recovered_control.driver.as_deref(), Some("claude"));
    assert_eq!(
        control_snapshot_trial_key(&db, &control_exec.id),
        serde_json::json!(BEDROCK_OPENCODE_TRIAL_5PCT_FLAG)
    );

    set_flag(&mut client, BEDROCK_OPENCODE_TRIAL_5PCT_FLAG, false).await?;
    db.set_driver_traffic_split(DriverTrafficSplit {
        bedrock: 50,
        claude: 50,
        ..DriverTrafficSplit::new(0, 50, 0, 0)
    })?;
    db.record_driver_cli_admission("bedrock", Some("packaged opencode 1.19.6 is unavailable"))?;
    for i in 0..40 {
        let chore = db.fixture_chore(
            CreateChoreInput::builder()
                .product_id(&product_id)
                .name(format!("refused bedrock {i}"))
                .autostart(false)
                .build(),
        )?;
        let execution = ready_chore(&db, &chore.id);
        let decision = db
            .get_execution_driver_decision(&execution.id)?
            .context("refused bedrock decision")?;
        assert_eq!(decision.driver.as_deref(), Some("claude"));
    }
    db.record_driver_cli_admission("bedrock", None)?;
    let mut placed_on_bedrock = false;
    for i in 0..40 {
        let chore = db.fixture_chore(
            CreateChoreInput::builder()
                .product_id(&product_id)
                .name(format!("admitted bedrock {i}"))
                .autostart(false)
                .build(),
        )?;
        let execution = ready_chore(&db, &chore.id);
        if db
            .get_execution_driver_decision(&execution.id)?
            .is_some_and(|decision| decision.driver.as_deref() == Some("bedrock"))
        {
            placed_on_bedrock = true;
            break;
        }
    }
    assert!(
        placed_on_bedrock,
        "clearing the CLI refusal must restore Bedrock routing"
    );
    Ok(())
}

fn control_snapshot_trial_key(db: &WorkDb, execution_id: &str) -> serde_json::Value {
    decision_snapshot(db, execution_id)["trial_key"].clone()
}

#[test]
fn missing_bearer_token_fails_closed() {
    let tmp = tempfile::tempdir().unwrap();
    let host_home = tmp.path().join("host");
    fs::create_dir_all(&host_home).unwrap();
    let options = OpencodeProvisionOptions::builder()
        .homes_root(tmp.path().join("homes"))
        .transcripts_root(tmp.path().join("transcripts"))
        .host_home(host_home)
        .token_file(tmp.path().join("missing-token"))
        .build();
    let workspace = tmp.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    let err = boss_engine_driver::opencode::home::provision_with(&workspace, "cred-hold", &options).unwrap_err();
    assert!(
        err.downcast_ref::<boss_engine_driver::DriverCredentialsUnavailable>()
            .is_some(),
        "{err:#}"
    );
}

#[tokio::test]
async fn isolated_engine_harness_flag_controls_trial_enrolment_across_restart() -> Result<()> {
    let _switch = boss_engine_driver::test_support::bedrock_opencode_override(true);
    let mut engine = TestEngine::spawn_with(TestEngineOptions {
        on_disk_db: true,
        local_capabilities: Some(hosted_claude_and_bedrock_capabilities()),
        ..Default::default()
    })
    .await?;
    let db = WorkDb::open(engine.db_path.clone())?;
    // Flag changes refresh automatic capabilities using real host probes. Keep
    // the fixture's hosted drivers available even when those CLIs are absent.
    db.add_user_host_capability("local", "driver=claude")?;
    db.add_user_host_capability("local", "driver=bedrock")?;
    let flag = boss_feature_flags::BEDROCK_OPENCODE_ACP_FLAG;
    assert_eq!(db.get_metadata(flag)?.as_deref(), Some("true"));
    let mut client = BossClient::connect_socket(engine.socket_str()).await?;
    let product_id = create_product(&mut client).await?;
    set_flag(&mut client, BEDROCK_OPENCODE_TRIAL_5PCT_FLAG, true).await?;
    let chore = enroll_trial_chore(&db, &product_id, "harness switch", true);
    let execution = ready_chore(&db, &chore.id);
    assert_eq!(decision_snapshot(&db, &execution.id)["trial_arm"], "treatment");

    set_flag(&mut client, flag, false).await?;
    assert_eq!(db.get_metadata(flag)?.as_deref(), Some("false"));
    assert_ne!(decide_again(&db, &execution.id)?.reason, REASON_TRIAL);
    assert!(decision_snapshot(&db, &execution.id)["trial_arm"].is_null());

    // Startup must restore the persisted switch even if the mirror is stale.
    db.set_metadata(flag, "true")?;
    engine.restart().await?;
    assert_eq!(db.get_metadata(flag)?.as_deref(), Some("false"));
    assert_ne!(decide_again(&db, &execution.id)?.reason, REASON_TRIAL);
    let mut client = BossClient::connect_socket(engine.socket_str()).await?;
    let event = client
        .send_request(&FrontendRequest::UnsetFeatureFlag {
            name: flag.into(),
            source: None,
        })
        .await?;
    assert!(matches!(event, FrontendEvent::FeatureFlagSet { .. }), "{event:?}");
    assert_eq!(db.get_metadata(flag)?.as_deref(), Some("true"));
    assert_eq!(decide_again(&db, &execution.id)?.reason, REASON_TRIAL);
    assert_eq!(decision_snapshot(&db, &execution.id)["trial_arm"], "treatment");
    Ok(())
}

#[test]
fn live_bedrock_opencode_acp_rollback_keeps_recorded_harness() {
    let _switch = boss_engine_driver::test_support::bedrock_opencode_override(true);
    let registry = boss_engine_driver::DriverRegistry::default();
    let rolled_back = boss_engine_driver::DriverRegistry::default().with_bedrock_opencode_acp(false);
    assert_eq!(
        registry.require("bedrock").unwrap().descriptor().harness,
        HARNESS_OPENCODE
    );
    assert_eq!(
        rolled_back.require("bedrock").unwrap().descriptor().harness,
        HARNESS_CODEX
    );
    let in_flight = boss_engine_driver::DriverRuntimeState::new(serde_json::json!({"harness": HARNESS_OPENCODE}));
    boss_engine_driver::set_bedrock_opencode_acp_enabled(false);
    assert_eq!(registry.require("bedrock").unwrap().descriptor().harness, HARNESS_CODEX);
    assert_eq!(
        registry
            .require_for_runtime_state("bedrock", Some(&in_flight))
            .unwrap()
            .descriptor()
            .harness,
        HARNESS_OPENCODE
    );
    assert_eq!(
        rolled_back
            .require_for_runtime_state("bedrock", Some(&in_flight))
            .unwrap()
            .descriptor()
            .harness,
        HARNESS_OPENCODE
    );
}

#[test]
fn mock_four_class_usage_prices_in_usd() {
    let tokens = PricedTokens::builder()
        .input(11)
        .output(7)
        .cache_creation(17)
        .cache_read(13)
        .build();
    let usd = RateTableUsdEstimator
        .estimate_usd("global.amazon.ergo-1.0", tokens)
        .expect("Ergo prices all four classes");
    assert!(usd > 0.0, "list-price USD must be positive, got {usd}");
    let expected = 11.0 * 1.0 + 7.0 * 3.0 + 17.0 * 1.25 + 13.0 * 0.03;
    assert!(
        (usd * 1_000_000.0 - expected).abs() < 1e-9,
        "got {usd}, expected micros {expected}"
    );
}

#[cfg(target_os = "macos")]
mod bedrock_opencode_packaged;
