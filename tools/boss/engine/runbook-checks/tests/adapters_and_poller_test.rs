use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use boss_engine_storage_values::runbook::{CheckOutcome, LocalSigningFacts, RunbookStepState, StepClaim, StepState};
use boss_runbook_format::Runbook;
use boss_work_db::{
    CreateChoreInput, CreatePairedClientInviteInput, CreateProductInput, RedeemPairedClientInviteInput, WorkDb,
    WorkDbTestCreators,
};
use serde_json::json;
use tempfile::TempDir;
use tokio::time::Instant;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use boss_runbook_checks::asc_api::{AscClient, AscJwtSource, AscResponse, HttpAscClient};
use boss_runbook_checks::buildkite_api::{
    BuildkiteClient, BuildkiteResponse, HttpBuildkiteClient, SecretPolicyStatus, secret_policy_admits_pipeline,
};
use boss_runbook_checks::engine_state::parse_boss_full_version;
use boss_runbook_checks::poller::{ActiveBuildPoller, DEFAULT_MAX_POLL_DURATION, next_poll_delay};
use boss_runbook_checks::redact::scrub;
use boss_runbook_checks::{CheckRunner, CheckRunnerConfig, CheckTriggerReason, PollHint, RunCheckRequest};

fn open_db() -> (TempDir, WorkDb) {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = WorkDb::open(dir.path().join("state.db")).expect("open db");
    (dir, db)
}

fn create_human_task(db: &WorkDb, name: &str) -> String {
    let product = db
        .create_product(CreateProductInput::builder().name("boss-ios-testflight").build())
        .expect("create product")
        .id;
    db.create_chore(
        CreateChoreInput::builder()
            .product_id(product)
            .name(name)
            .description("TestFlight setup runbook")
            .repo_remote_url("https://github.com/spinyfin/mono.git")
            .human_driven(true)
            .build(),
    )
    .expect("create chore")
    .id
}

fn step_state(db: &WorkDb, task_id: &str, step_id: &str) -> RunbookStepState {
    db.get_runbook(task_id)
        .unwrap()
        .unwrap()
        .steps
        .into_iter()
        .find(|s| s.step_id == step_id)
        .unwrap()
}

fn parse_runbook(md: &str) -> Runbook {
    let parsed = boss_runbook_format::parse(md).expect("parse runbook");
    let errors = boss_runbook_format::lint(&parsed);
    assert!(errors.is_empty(), "lint errors: {errors:?}");
    parsed
}

struct StaticJwt;

#[async_trait]
impl AscJwtSource for StaticJwt {
    async fn bearer_jwt(&self) -> Result<String> {
        Ok("eyJhbGciOiJFUzI1NiJ9.eyJpc3MiOiJ0ZXN0In0.sig".to_owned())
    }
}

struct CountingAscClient {
    inner: Arc<dyn AscClient>,
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl AscClient for CountingAscClient {
    async fn get(&self, path_and_query: &str) -> Result<AscResponse> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.get(path_and_query).await
    }
}

struct CountingBkClient {
    inner: Arc<dyn BuildkiteClient>,
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl BuildkiteClient for CountingBkClient {
    async fn get(&self, path_and_query: &str) -> Result<BuildkiteResponse> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.get(path_and_query).await
    }
}

fn valid_signing_facts(cert_not_after_ms: i64, profile_expires_at_ms: i64) -> LocalSigningFacts {
    LocalSigningFacts::builder()
        .cert_subject_cn("Apple Distribution: Spinyfin LLC (6ZYE3S7J62)")
        .cert_team_id("6ZYE3S7J62")
        .cert_sha1_hex("ABCDEF1234567890ABCDEF1234567890ABCDEF12")
        .cert_not_after_ms(cert_not_after_ms)
        .profile_name("Boss iOS App Store")
        .profile_uuid("00000000-1111-2222-3333-444444444444")
        .profile_team_id("6ZYE3S7J62")
        .profile_app_id("6ZYE3S7J62.dev.spinyfin.bossios")
        .profile_get_task_allow(false)
        .profile_device_count(0)
        .profile_cert_sha1s(vec!["abcdef1234567890abcdef1234567890abcdef12".into()])
        .profile_expires_at_ms(profile_expires_at_ms)
        .build()
}

fn pair_device(db: &WorkDb, id: &str, name: &str, platform: &str, version: &str, seen_at: i64, revoked: bool) {
    let mut secret = [0u8; 32];
    secret[0] = id.bytes().fold(1u8, u8::wrapping_add);
    let mut token = [0u8; 32];
    token[0] = secret[0].wrapping_add(100);
    db.create_paired_client_invite(
        &CreatePairedClientInviteInput::builder()
            .invite_id(format!("inv_{id}"))
            .label(name)
            .secret_sha256(secret)
            .created_at(100)
            .expires_at(seen_at + 1000)
            .build(),
    )
    .unwrap();
    db.redeem_paired_client_invite(
        &RedeemPairedClientInviteInput::builder()
            .secret_sha256(secret)
            .device_id(id)
            .device_name(name)
            .platform(platform)
            .client_version(version.to_owned())
            .token_sha256(token)
            .now_epoch_s(seen_at)
            .max_failed_attempts(5)
            .build(),
    )
    .unwrap();
    if revoked {
        db.revoke_paired_client(id, seen_at + 1).unwrap();
    }
}

fn s7_and_s8_markdown() -> &'static str {
    r#"---
kind: runbook
title: TestFlight S7 and S8
order: sequential
---

- [ ] Switch on TestFlight and verify first build {#enable-and-build who=agent approval=required after=none}

  Enable `BOSS_IOS_TESTFLIGHT_ENABLED=1` and verify build.

  ```runbook-check
  kind: composite
  mode: testflight_release
  org: flunge
  pipeline: mono-boss-ios-release
  branch: main
  bundle_id: dev.spinyfin.bossios
  app_id: "6739000001"
  marketing_version: "1.0.0"
  enabled_env: BOSS_IOS_TESTFLIGHT_ENABLED
  ```

- [ ] Install on iPhone and connect {#phone-connect who=person after=enable-and-build}

  Open the TestFlight build on iPhone.

  ```runbook-check
  kind: engine_state
  query: paired_device_connected
  from_step_evidence: enable-and-build
  ```
"#
}

#[tokio::test]
async fn runbook_surface_off_makes_zero_external_calls_and_cancels_polls() {
    let (_dir, db) = open_db();
    let task_id = create_human_task(&db, "Surface off test");
    let md = r#"---
kind: runbook
---
- [ ] Agreements {#agreements who=person after=none}

  Accept agreements.

  ```runbook-check
  kind: asc_api
  endpoint: /v1/profiles?limit=1
  ```
"#;
    let def = parse_runbook(md);
    let run_id = db.reconcile_runbook(&task_id, md, None).unwrap();

    let asc_server = MockServer::start().await;
    let asc_calls = Arc::new(AtomicUsize::new(0));
    let asc_client = Arc::new(CountingAscClient {
        inner: Arc::new(HttpAscClient::with_base_url(asc_server.uri(), Arc::new(StaticJwt)).unwrap()),
        calls: asc_calls.clone(),
    });
    let bk_calls = Arc::new(AtomicUsize::new(0));
    let bk_server = MockServer::start().await;
    let bk_client = Arc::new(CountingBkClient {
        inner: Arc::new(HttpBuildkiteClient::with_base_url(bk_server.uri(), "bkua_secret_token_123456").unwrap()),
        calls: bk_calls.clone(),
    });

    let poller = ActiveBuildPoller::default();
    poller.add_subscriber(&run_id).await;
    poller.arm(&task_id, &run_id, "agreements", false, Instant::now()).await;
    assert_eq!(poller.armed_count().await, 1);

    let runner = CheckRunner::new(
        db.clone(),
        CheckRunnerConfig::default(),
        Some(asc_client),
        Some(bk_client),
        poller.clone(),
    );
    db.set_runbook_surface(false).unwrap();

    let resp = runner
        .run_step(
            &def,
            RunCheckRequest::builder()
                .work_item_id(&task_id)
                .step_id("agreements")
                .reason(CheckTriggerReason::Explicit)
                .build(),
        )
        .await
        .unwrap();
    assert!(resp.skipped_disabled);
    assert_eq!(asc_calls.load(Ordering::SeqCst), 0);
    assert_eq!(bk_calls.load(Ordering::SeqCst), 0);
    assert_eq!(poller.armed_count().await, 0);
}

#[tokio::test]
async fn s1_pla_403_is_quiet_on_passive_and_failed_on_explicit_then_passes_on_200() {
    let (_dir, db) = open_db();
    let task_id = create_human_task(&db, "S1 PLA");
    let md = r#"---
kind: runbook
---
- [ ] Agreements {#agreements who=person after=none}

  Accept agreements.

  ```runbook-check
  kind: asc_api
  endpoint: /v1/profiles?limit=1
  ```
"#;
    let def = parse_runbook(md);
    db.reconcile_runbook(&task_id, md, None).unwrap();

    let asc_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/profiles"))
        .and(query_param("limit", "1"))
        .respond_with(ResponseTemplate::new(403).set_body_json(json!({
            "errors": [{
                "code": "FORBIDDEN.REQUIRED_AGREEMENTS_MISSING_OR_EXPIRED",
                "detail": "PLA Update available"
            }]
        })))
        .mount(&asc_server)
        .await;

    let asc_client = Arc::new(HttpAscClient::with_base_url(asc_server.uri(), Arc::new(StaticJwt)).unwrap());
    let runner = CheckRunner::new(
        db.clone(),
        CheckRunnerConfig::default(),
        Some(asc_client),
        None,
        ActiveBuildPoller::default(),
    );

    // Passive refocus keeps S1 READY with quiet evidence.
    runner
        .run_step(
            &def,
            RunCheckRequest::builder()
                .work_item_id(&task_id)
                .step_id("agreements")
                .reason(CheckTriggerReason::Refocus)
                .build(),
        )
        .await
        .unwrap();
    let st = step_state(&db, &task_id, "agreements");
    assert_eq!(st.state, StepState::Ready);
    assert!(st.evidence_summary.unwrap().contains("checked on return to Boss"));

    // Explicit Check now turns NotYetPresent into FAILED.
    runner
        .run_step(
            &def,
            RunCheckRequest::builder()
                .work_item_id(&task_id)
                .step_id("agreements")
                .reason(CheckTriggerReason::Explicit)
                .build(),
        )
        .await
        .unwrap();
    assert_eq!(step_state(&db, &task_id, "agreements").state, StepState::Failed);

    // Once Apple returns 200, S1 checks true.
    asc_server.reset().await;
    Mock::given(method("GET"))
        .and(path("/profiles"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": [] })))
        .mount(&asc_server)
        .await;
    runner
        .run_step(
            &def,
            RunCheckRequest::builder()
                .work_item_id(&task_id)
                .step_id("agreements")
                .reason(CheckTriggerReason::Refocus)
                .build(),
        )
        .await
        .unwrap();
    assert_eq!(step_state(&db, &task_id, "agreements").state, StepState::Checked);
}

#[tokio::test]
async fn s5_cluster_secrets_require_both_key_and_pipeline_policy_via_rest_only() {
    let (_dir, db) = open_db();
    let task_id = create_human_task(&db, "S5 Secrets");
    let md = r#"---
kind: runbook
---
- [ ] Buildkite cluster secrets {#buildkite-secrets who=person after=none}

  Store all secrets.

  ```runbook-check
  kind: buildkite_api
  org: flunge
  pipeline_slug: mono-boss-ios-release
  required_secrets:
    - BOSS_DEVELOPER_TEAM_ID
    - APP_STORE_CONNECT_KEY_ID
  ```
"#;
    let def = parse_runbook(md);
    db.reconcile_runbook(&task_id, md, None).unwrap();

    let bk_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v2/organizations/flunge/clusters"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            { "id": "cluster-default", "name": "Default", "default_queue_id": "q1" }
        ])))
        .mount(&bk_server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v2/organizations/flunge/clusters/cluster-default/secrets"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {
                "key": "BOSS_DEVELOPER_TEAM_ID",
                "policy": "- pipeline_slug: mono-boss-ios-release\n"
            },
            {
                "key": "APP_STORE_CONNECT_KEY_ID",
                "policy": "- pipeline_slug: other-pipeline\n"
            }
        ])))
        .mount(&bk_server)
        .await;

    let bk_client =
        Arc::new(HttpBuildkiteClient::with_base_url(bk_server.uri(), "bkua_token_123456789012345").unwrap());
    let runner = CheckRunner::new(
        db.clone(),
        CheckRunnerConfig::default(),
        None,
        Some(bk_client.clone()),
        ActiveBuildPoller::default(),
    );

    // Passive check keeps S5 READY with quiet evidence naming the unshared key.
    runner
        .run_step(
            &def,
            RunCheckRequest::builder()
                .work_item_id(&task_id)
                .step_id("buildkite-secrets")
                .reason(CheckTriggerReason::OnOpen)
                .build(),
        )
        .await
        .unwrap();
    let st = step_state(&db, &task_id, "buildkite-secrets");
    assert_eq!(st.state, StepState::Ready);
    let summary = st.evidence_summary.unwrap();
    assert!(summary.contains("APP_STORE_CONNECT_KEY_ID"), "{summary}");
    assert!(summary.contains("checked on open"), "{summary}");

    // Explicit Check now turns unshared secret into FAILED.
    runner
        .run_step(
            &def,
            RunCheckRequest::builder()
                .work_item_id(&task_id)
                .step_id("buildkite-secrets")
                .reason(CheckTriggerReason::Explicit)
                .build(),
        )
        .await
        .unwrap();
    assert_eq!(step_state(&db, &task_id, "buildkite-secrets").state, StepState::Failed);

    // Granting pipeline_slug access ticks S5 CHECKED.
    bk_server.reset().await;
    Mock::given(method("GET"))
        .and(path("/v2/organizations/flunge/clusters"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            { "id": "cluster-default", "name": "Default", "default_queue_id": "q1" }
        ])))
        .mount(&bk_server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v2/organizations/flunge/clusters/cluster-default/secrets"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {
                "key": "BOSS_DEVELOPER_TEAM_ID",
                "policy": "- pipeline_slug: mono-boss-ios-release\n"
            },
            {
                "key": "APP_STORE_CONNECT_KEY_ID",
                "policy": "- pipeline_slug: other-pipeline\n- pipeline_slug: mono-boss-ios-release\n"
            }
        ])))
        .mount(&bk_server)
        .await;

    runner
        .run_step(
            &def,
            RunCheckRequest::builder()
                .work_item_id(&task_id)
                .step_id("buildkite-secrets")
                .reason(CheckTriggerReason::TerminalCommandFinished)
                .build(),
        )
        .await
        .unwrap();
    assert_eq!(step_state(&db, &task_id, "buildkite-secrets").state, StepState::Checked);

    // GraphQL is refused outright.
    let err = bk_client.get("/v2/graphql").await.unwrap_err();
    assert!(err.to_string().contains("GraphQL"), "{err}");

    // Direct policy helper unit checks.
    assert_eq!(
        secret_policy_admits_pipeline(
            Some("- pipeline_slug: mono-boss-ios-release\n"),
            "mono-boss-ios-release"
        ),
        SecretPolicyStatus::Admitted
    );
    assert_eq!(
        secret_policy_admits_pipeline(
            Some("- pipeline_slug: mono-boss-ios-release-staging\n"),
            "mono-boss-ios-release"
        ),
        SecretPolicyStatus::NotAdmitted
    );
    assert_eq!(
        secret_policy_admits_pipeline(None, "mono-boss-ios-release"),
        SecretPolicyStatus::NotAdmitted
    );
}

#[tokio::test]
async fn s3_apple_signing_validates_and_regresses_after_p12_deletion_on_expiry() {
    let (_dir, db) = open_db();
    let task_id = create_human_task(&db, "S3 Signing");
    let md = r#"---
kind: runbook
---
- [ ] Export signing files {#signing-files who=person after=none}

  Select `.p12` and `.mobileprovision`.

  ```runbook-check
  kind: apple_signing_files
  team_id: 6ZYE3S7J62
  app_id: 6ZYE3S7J62.dev.spinyfin.bossios
  ```
"#;
    let def = parse_runbook(md);
    db.reconcile_runbook(&task_id, md, None).unwrap();

    let runner = CheckRunner::new(
        db.clone(),
        CheckRunnerConfig::default(),
        None,
        None,
        ActiveBuildPoller::default(),
    );

    let now_ms = boss_engine_utils::epoch_time::now_epoch_ms() as i64;
    // Reject development profile (get-task-allow=true).
    let mut dev_facts = valid_signing_facts(now_ms + 86_400_000, now_ms + 86_400_000);
    dev_facts.profile_get_task_allow = true;
    let resp = runner
        .record_local_signing_check(&def, &task_id, "signing-files", dev_facts, now_ms)
        .await
        .unwrap();
    assert_eq!(resp.outcome, Some(CheckOutcome::FailMalformed));
    assert_eq!(step_state(&db, &task_id, "signing-files").state, StepState::Failed);

    // Valid pair passes and persists non-secret metadata.
    let valid_facts = valid_signing_facts(now_ms + 86_400_000, now_ms + 86_400_000);
    let resp = runner
        .record_local_signing_check(&def, &task_id, "signing-files", valid_facts, now_ms)
        .await
        .unwrap();
    assert_eq!(resp.outcome, Some(CheckOutcome::Pass));
    assert_eq!(step_state(&db, &task_id, "signing-files").state, StepState::Checked);

    // Simulate cert expiry after .p12 deletion: mutate stored cert_not_after_ms into the past.
    let mut expired = valid_signing_facts(now_ms - 60_000, now_ms + 86_400_000);
    expired.cert_not_after_ms = now_ms - 60_000;
    let detail_json = serde_json::to_string(&boss_engine_storage_values::runbook::StepEvidenceDetail {
        signing: Some(expired),
        verified_build: None,
    })
    .unwrap();
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE runbook_step_states SET evidence_detail_json = ?1 WHERE step_id = 'signing-files'",
            [detail_json],
        )
        .unwrap();
    }

    runner
        .run_step(
            &def,
            RunCheckRequest::builder()
                .work_item_id(&task_id)
                .step_id("signing-files")
                .reason(CheckTriggerReason::Explicit)
                .build(),
        )
        .await
        .unwrap();
    let regressed = step_state(&db, &task_id, "signing-files");
    assert_eq!(regressed.state, StepState::Regressed);
    assert!(regressed.failure_reason.unwrap().contains("expired"));
}

#[tokio::test]
async fn s7_action_started_and_manual_started_survive_30_hourly_noop_builds_and_s8_rejects_bad_versions() {
    for action_started in [true, false] {
        let (_dir, db) = open_db();
        let label = if action_started { "action" } else { "manual" };
        let task_id = create_human_task(&db, &format!("S7 {label}"));
        let md = s7_and_s8_markdown();
        let def = parse_runbook(md);
        let run_id = db.reconcile_runbook(&task_id, md, None).unwrap();

        if action_started {
            db.record_runbook_claim(
                &run_id,
                "enable-and-build",
                &StepClaim {
                    actor: "runbook-step-runner".into(),
                    at: "100".into(),
                    note: json!({ "pinned_build_number": 42 }).to_string(),
                },
            )
            .unwrap();
        }

        let bk_server = MockServer::start().await;
        let asc_server = MockServer::start().await;

        // Pipeline enabled.
        Mock::given(method("GET"))
            .and(path("/v2/organizations/flunge/pipelines/mono-boss-ios-release"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "slug": "mono-boss-ios-release",
                "env": { "BOSS_IOS_TESTFLIGHT_ENABLED": "1" }
            })))
            .mount(&bk_server)
            .await;

        // Initial build #42 passed in Buildkite and VALID + unexpired in ASC.
        Mock::given(method("GET"))
            .and(path(
                "/v2/organizations/flunge/pipelines/mono-boss-ios-release/builds/42",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "number": 42, "state": "passed", "branch": "main"
            })))
            .mount(&bk_server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/organizations/flunge/pipelines/mono-boss-ios-release/builds"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                { "number": 42, "state": "passed", "branch": "main" }
            ])))
            .mount(&bk_server)
            .await;
        Mock::given(method("GET"))
            .and(path("/builds"))
            .and(query_param("filter[app]", "6739000001"))
            .and(query_param("filter[version]", "42"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{
                    "id": "b42",
                    "attributes": { "version": "42", "processingState": "VALID", "expired": false }
                }]
            })))
            .mount(&asc_server)
            .await;
        Mock::given(method("GET"))
            .and(path("/builds"))
            .and(query_param("filter[app]", "6739000001"))
            .and(query_param("sort", "-uploadedDate"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{
                    "id": "b42",
                    "attributes": { "version": "42", "processingState": "VALID", "expired": false }
                }]
            })))
            .mount(&asc_server)
            .await;

        let bk_client =
            Arc::new(HttpBuildkiteClient::with_base_url(bk_server.uri(), "bkua_token_123456789012345").unwrap());
        let asc_client = Arc::new(HttpAscClient::with_base_url(asc_server.uri(), Arc::new(StaticJwt)).unwrap());
        let runner = CheckRunner::new(
            db.clone(),
            CheckRunnerConfig::default(),
            Some(asc_client),
            Some(bk_client),
            ActiveBuildPoller::default(),
        );
        runner.register_run(&task_id, def.clone()).await;

        // First verification ticks S7 CHECKED and persists verified_build=42.
        runner
            .run_step(
                &def,
                RunCheckRequest::builder()
                    .work_item_id(&task_id)
                    .step_id("enable-and-build")
                    .reason(CheckTriggerReason::Explicit)
                    .build(),
            )
            .await
            .unwrap();
        let s7 = step_state(&db, &task_id, "enable-and-build");
        assert_eq!(s7.state, StepState::Checked, "case={label}");
        assert_eq!(
            s7.evidence_detail
                .as_ref()
                .unwrap()
                .verified_build
                .as_ref()
                .unwrap()
                .buildkite_build_number,
            42
        );

        // Now push 30 (>25) hourly no-op builds (#43..=#72) into Buildkite list endpoint,
        // completely evicting #42 from the per_page=25 recent builds window.
        let recent_30_noops: Vec<_> = (43..=72)
            .rev()
            .map(|n| json!({ "number": n, "state": "passed", "branch": "main" }))
            .collect();
        bk_server.reset().await;
        Mock::given(method("GET"))
            .and(path("/v2/organizations/flunge/pipelines/mono-boss-ios-release"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "slug": "mono-boss-ios-release",
                "env": { "BOSS_IOS_TESTFLIGHT_ENABLED": "1" }
            })))
            .mount(&bk_server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/organizations/flunge/pipelines/mono-boss-ios-release/builds"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!(recent_30_noops)))
            .mount(&bk_server)
            .await;
        Mock::given(method("GET"))
            .and(path(
                "/v2/organizations/flunge/pipelines/mono-boss-ios-release/builds/42",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "number": 42, "state": "passed", "branch": "main"
            })))
            .mount(&bk_server)
            .await;

        // Re-check S7 explicitly: must fetch build #42 directly and STAY CHECKED.
        runner
            .run_step(
                &def,
                RunCheckRequest::builder()
                    .work_item_id(&task_id)
                    .step_id("enable-and-build")
                    .reason(CheckTriggerReason::Explicit)
                    .build(),
            )
            .await
            .unwrap();
        assert_eq!(
            step_state(&db, &task_id, "enable-and-build").state,
            StepState::Checked,
            "case={label}"
        );

        // S8: Event-driven paired device wake checks BossFullVersion strictly.
        let s7_satisfied = step_state(&db, &task_id, "enable-and-build")
            .satisfied_at
            .unwrap()
            .parse::<i64>()
            .unwrap();

        // Cable-installed unstamped build -> stays READY.
        pair_device(
            &db,
            "dev-cable",
            "Cable iPhone",
            "ios",
            "0.0.0-dev-unstamped",
            s7_satisfied + 10,
            false,
        );
        runner.notify_paired_device_event().await.unwrap();
        assert_eq!(step_state(&db, &task_id, "phone-connect").state, StepState::Ready);

        // Bare marketing version without build number -> stays READY.
        pair_device(&db, "dev-bare", "Bare iPhone", "ios", "1.0.0", s7_satisfied + 20, false);
        runner.notify_paired_device_event().await.unwrap();
        assert_eq!(step_state(&db, &task_id, "phone-connect").state, StepState::Ready);

        // Older TestFlight build 1.0.0 (41) -> stays READY.
        pair_device(
            &db,
            "dev-old",
            "Old TF iPhone",
            "ios",
            "1.0.0 (41)",
            s7_satisfied + 30,
            false,
        );
        runner.notify_paired_device_event().await.unwrap();
        assert_eq!(step_state(&db, &task_id, "phone-connect").state, StepState::Ready);

        // Matching TestFlight build 1.0.0 (42) on unrevoked iOS seen after S7 -> CHECKED!
        pair_device(
            &db,
            "dev-tf",
            "Brian's iPhone",
            "ios",
            "1.0.0 (42)",
            s7_satisfied + 40,
            false,
        );
        runner.notify_paired_device_event().await.unwrap();
        assert_eq!(step_state(&db, &task_id, "phone-connect").state, StepState::Checked);
    }
}

#[tokio::test]
async fn s7_uses_separate_expired_attribute_and_adopts_newer_valid_build() {
    let (_dir, db) = open_db();
    let task_id = create_human_task(&db, "S7 expiry");
    let md = s7_and_s8_markdown();
    let def = parse_runbook(md);
    let run_id = db.reconcile_runbook(&task_id, md, None).unwrap();

    // Seed previously verified build #42.
    db.record_runbook_claim(
        &run_id,
        "enable-and-build",
        &StepClaim {
            actor: "action".into(),
            at: "100".into(),
            note: json!({ "pinned_build_number": 42 }).to_string(),
        },
    )
    .unwrap();

    let bk_server = MockServer::start().await;
    let asc_server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/v2/organizations/flunge/pipelines/mono-boss-ios-release"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "slug": "mono-boss-ios-release",
            "env": { "BOSS_IOS_TESTFLIGHT_ENABLED": "1" }
        })))
        .mount(&bk_server)
        .await;
    Mock::given(method("GET"))
        .and(path(
            "/v2/organizations/flunge/pipelines/mono-boss-ios-release/builds/42",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "number": 42, "state": "passed", "branch": "main"
        })))
        .mount(&bk_server)
        .await;
    Mock::given(method("GET"))
        .and(path("/builds"))
        .and(query_param("filter[app]", "6739000001"))
        .and(query_param("filter[version]", "42"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{
                "id": "b42",
                "attributes": { "version": "42", "processingState": "VALID", "expired": false }
            }]
        })))
        .mount(&asc_server)
        .await;

    let bk_client =
        Arc::new(HttpBuildkiteClient::with_base_url(bk_server.uri(), "bkua_token_123456789012345").unwrap());
    let asc_client = Arc::new(HttpAscClient::with_base_url(asc_server.uri(), Arc::new(StaticJwt)).unwrap());
    let runner = CheckRunner::new(
        db.clone(),
        CheckRunnerConfig::default(),
        Some(asc_client),
        Some(bk_client),
        ActiveBuildPoller::default(),
    );

    runner
        .run_step(
            &def,
            RunCheckRequest::builder()
                .work_item_id(&task_id)
                .step_id("enable-and-build")
                .reason(CheckTriggerReason::Explicit)
                .build(),
        )
        .await
        .unwrap();
    assert_eq!(step_state(&db, &task_id, "enable-and-build").state, StepState::Checked);

    // Mark #42 as processingState=VALID AND expired=true; offer #50 as valid+unexpired.
    asc_server.reset().await;
    bk_server.reset().await;
    Mock::given(method("GET"))
        .and(path("/v2/organizations/flunge/pipelines/mono-boss-ios-release"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "slug": "mono-boss-ios-release",
            "env": { "BOSS_IOS_TESTFLIGHT_ENABLED": "1" }
        })))
        .mount(&bk_server)
        .await;
    Mock::given(method("GET"))
        .and(path(
            "/v2/organizations/flunge/pipelines/mono-boss-ios-release/builds/42",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "number": 42, "state": "passed", "branch": "main"
        })))
        .mount(&bk_server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v2/organizations/flunge/pipelines/mono-boss-ios-release/builds"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            { "number": 50, "state": "passed", "branch": "main" },
            { "number": 42, "state": "passed", "branch": "main" }
        ])))
        .mount(&bk_server)
        .await;
    Mock::given(method("GET"))
        .and(path("/builds"))
        .and(query_param("filter[app]", "6739000001"))
        .and(query_param("filter[version]", "42"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{
                "id": "b42",
                "attributes": { "version": "42", "processingState": "VALID", "expired": true }
            }]
        })))
        .mount(&asc_server)
        .await;
    Mock::given(method("GET"))
        .and(path("/builds"))
        .and(query_param("filter[app]", "6739000001"))
        .and(query_param("sort", "-uploadedDate"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [
                { "id": "b50", "attributes": { "version": "50", "processingState": "VALID", "expired": false } },
                { "id": "b42", "attributes": { "version": "42", "processingState": "VALID", "expired": true } }
            ]
        })))
        .mount(&asc_server)
        .await;

    runner
        .run_step(
            &def,
            RunCheckRequest::builder()
                .work_item_id(&task_id)
                .step_id("enable-and-build")
                .reason(CheckTriggerReason::Explicit)
                .build(),
        )
        .await
        .unwrap();
    let updated = step_state(&db, &task_id, "enable-and-build");
    assert_eq!(updated.state, StepState::Checked);
    assert_eq!(
        updated
            .evidence_detail
            .unwrap()
            .verified_build
            .unwrap()
            .buildkite_build_number,
        50
    );
}

async fn mount_s7_expiry_servers(
    bk_server: &MockServer,
    asc_server: &MockServer,
    bk_recent_builds: serde_json::Value,
    asc_recent_builds: serde_json::Value,
) {
    bk_server.reset().await;
    asc_server.reset().await;
    Mock::given(method("GET"))
        .and(path("/v2/organizations/flunge/pipelines/mono-boss-ios-release"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "slug": "mono-boss-ios-release",
            "env": { "BOSS_IOS_TESTFLIGHT_ENABLED": "1" }
        })))
        .mount(bk_server)
        .await;
    Mock::given(method("GET"))
        .and(path(
            "/v2/organizations/flunge/pipelines/mono-boss-ios-release/builds/42",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "number": 42, "state": "passed", "branch": "main"
        })))
        .mount(bk_server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v2/organizations/flunge/pipelines/mono-boss-ios-release/builds"))
        .respond_with(ResponseTemplate::new(200).set_body_json(bk_recent_builds))
        .mount(bk_server)
        .await;
    Mock::given(method("GET"))
        .and(path("/builds"))
        .and(query_param("filter[app]", "6739000001"))
        .and(query_param("filter[version]", "42"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{
                "id": "b42",
                "attributes": { "version": "42", "processingState": "VALID", "expired": true }
            }]
        })))
        .mount(asc_server)
        .await;
    Mock::given(method("GET"))
        .and(path("/builds"))
        .and(query_param("filter[app]", "6739000001"))
        .and(query_param("sort", "-uploadedDate"))
        .respond_with(ResponseTemplate::new(200).set_body_json(asc_recent_builds))
        .mount(asc_server)
        .await;
}

#[tokio::test]
async fn s7_expired_build_keeps_polling_a_building_replacement_until_it_is_valid() {
    let (_dir, db) = open_db();
    let task_id = create_human_task(&db, "S7 expiry polling");
    let md = s7_and_s8_markdown();
    let def = parse_runbook(md);
    let run_id = db.reconcile_runbook(&task_id, md, None).unwrap();

    let s7_fp = step_state(&db, &task_id, "enable-and-build").check_fingerprint_sha256;
    db.record_runbook_check(
        &run_id,
        "enable-and-build",
        &boss_engine_storage_values::runbook::RunbookCheckResult::builder()
            .check_fingerprint_sha256(s7_fp)
            .outcome(CheckOutcome::Pass)
            .reason(boss_engine_storage_values::runbook::CheckReason::Explicit)
            .summary("2/2 passed")
            .detail(boss_engine_storage_values::runbook::StepEvidenceDetail {
                signing: None,
                verified_build: Some(boss_engine_storage_values::runbook::VerifiedBuild {
                    marketing_version: "1.0.0".into(),
                    buildkite_build_number: 42,
                    testflight_build_numbers: vec!["42".into()],
                }),
            })
            .build(),
    )
    .unwrap();
    assert_eq!(step_state(&db, &task_id, "enable-and-build").state, StepState::Checked);

    let bk_server = MockServer::start().await;
    let asc_server = MockServer::start().await;
    let bk_client =
        Arc::new(HttpBuildkiteClient::with_base_url(bk_server.uri(), "bkua_token_123456789012345").unwrap());
    let asc_client = Arc::new(HttpAscClient::with_base_url(asc_server.uri(), Arc::new(StaticJwt)).unwrap());
    let poller = ActiveBuildPoller::default();
    poller.add_subscriber(&run_id).await;
    let runner = CheckRunner::new(
        db.clone(),
        CheckRunnerConfig::default(),
        Some(asc_client),
        Some(bk_client),
        poller.clone(),
    );
    runner.register_run(&task_id, def.clone()).await;

    // Replacement build #50 is still running in Buildkite: report expiry as a
    // failure but keep polling the replacement.
    mount_s7_expiry_servers(
        &bk_server,
        &asc_server,
        json!([
            { "number": 50, "state": "running", "branch": "main" },
            { "number": 42, "state": "passed", "branch": "main" }
        ]),
        json!({
            "data": [
                { "id": "b42", "attributes": { "version": "42", "processingState": "VALID", "expired": true } }
            ]
        }),
    )
    .await;
    let response = runner
        .run_step(
            &def,
            RunCheckRequest::builder()
                .work_item_id(&task_id)
                .step_id("enable-and-build")
                .reason(CheckTriggerReason::Explicit)
                .build(),
        )
        .await
        .unwrap();
    assert_eq!(response.outcome, Some(CheckOutcome::FailMalformed));
    assert_eq!(
        response.poll_hints,
        vec![PollHint::BuildkiteBuild {
            org: "flunge".into(),
            pipeline: "mono-boss-ios-release".into(),
            build_number: 50,
        }]
    );
    assert_eq!(
        step_state(&db, &task_id, "enable-and-build").state,
        StepState::Regressed
    );
    assert_eq!(poller.armed_count().await, 1);

    // Buildkite passed but ASC is still PROCESSING: the poller stays armed on ASC.
    mount_s7_expiry_servers(
        &bk_server,
        &asc_server,
        json!([
            { "number": 50, "state": "passed", "branch": "main" },
            { "number": 42, "state": "passed", "branch": "main" }
        ]),
        json!({
            "data": [
                { "id": "b50", "attributes": { "version": "50", "processingState": "PROCESSING", "expired": false } },
                { "id": "b42", "attributes": { "version": "42", "processingState": "VALID", "expired": true } }
            ]
        }),
    )
    .await;
    let mut poll_at = Instant::now() + Duration::from_secs(31);
    let polled = runner.tick_poller(poll_at).await.unwrap();
    assert_eq!(polled.len(), 1);
    assert_eq!(polled[0].outcome, Some(CheckOutcome::FailMalformed));
    assert_eq!(
        polled[0].poll_hints,
        vec![PollHint::AscBuild {
            app_id: "6739000001".into(),
            build_number: 50,
        }]
    );
    assert_eq!(
        step_state(&db, &task_id, "enable-and-build").state,
        StepState::Regressed
    );
    assert_eq!(poller.armed_count().await, 1);

    // Replacement #50 is now passed and VALID: adopt it as CHECKED.
    mount_s7_expiry_servers(
        &bk_server,
        &asc_server,
        json!([
            { "number": 50, "state": "passed", "branch": "main" },
            { "number": 42, "state": "passed", "branch": "main" }
        ]),
        json!({
            "data": [
                { "id": "b50", "attributes": { "version": "50", "processingState": "VALID", "expired": false } },
                { "id": "b42", "attributes": { "version": "42", "processingState": "VALID", "expired": true } }
            ]
        }),
    )
    .await;
    poll_at += Duration::from_secs(31);
    let adopted = runner.tick_poller(poll_at).await.unwrap();
    assert_eq!(adopted.len(), 1);
    assert_eq!(adopted[0].outcome, Some(CheckOutcome::Pass));
    let updated = step_state(&db, &task_id, "enable-and-build");
    assert_eq!(updated.state, StepState::Checked);
    assert_eq!(
        updated
            .evidence_detail
            .unwrap()
            .verified_build
            .unwrap()
            .buildkite_build_number,
        50
    );
    assert_eq!(poller.armed_count().await, 0);
}

#[tokio::test]
async fn freshness_cache_applies_only_to_on_open_and_poller_backs_off_boundedly() {
    let (_dir, db) = open_db();
    let task_id = create_human_task(&db, "Cache & poller");
    let md = r#"---
kind: runbook
---
- [ ] Agreements {#agreements who=person after=none}

  Accept agreements.

  ```runbook-check
  kind: asc_api
  endpoint: /v1/profiles?limit=1
  ```
"#;
    let def = parse_runbook(md);
    let run_id = db.reconcile_runbook(&task_id, md, None).unwrap();

    let asc_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/profiles"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": [] })))
        .mount(&asc_server)
        .await;

    let calls = Arc::new(AtomicUsize::new(0));
    let asc_client = Arc::new(CountingAscClient {
        inner: Arc::new(HttpAscClient::with_base_url(asc_server.uri(), Arc::new(StaticJwt)).unwrap()),
        calls: calls.clone(),
    });
    let runner = CheckRunner::new(
        db,
        CheckRunnerConfig::builder()
            .freshness_window(Duration::from_secs(30))
            .build(),
        Some(asc_client),
        None,
        ActiveBuildPoller::default(),
    );

    // First OnOpen hits ASC.
    let first = runner
        .run_step(
            &def,
            RunCheckRequest::builder()
                .work_item_id(&task_id)
                .step_id("agreements")
                .reason(CheckTriggerReason::OnOpen)
                .build(),
        )
        .await
        .unwrap();
    assert!(!first.skipped_fresh);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Second OnOpen within 30s reuses freshness cache.
    let second = runner
        .run_step(
            &def,
            RunCheckRequest::builder()
                .work_item_id(&task_id)
                .step_id("agreements")
                .reason(CheckTriggerReason::OnOpen)
                .build(),
        )
        .await
        .unwrap();
    assert!(second.skipped_fresh);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Refocus / TerminalCommandFinished / Explicit bypass the 30s cache.
    for reason in [
        CheckTriggerReason::Refocus,
        CheckTriggerReason::TerminalCommandFinished,
        CheckTriggerReason::Explicit,
    ] {
        let resp = runner
            .run_step(
                &def,
                RunCheckRequest::builder()
                    .work_item_id(&task_id)
                    .step_id("agreements")
                    .reason(reason)
                    .build(),
            )
            .await
            .unwrap();
        assert!(!resp.skipped_fresh);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 4);

    // Poller backoff sequence: 10s -> 20s -> 30s -> 30s, max 30m.
    assert_eq!(next_poll_delay(0), Duration::from_secs(10));
    assert_eq!(next_poll_delay(1), Duration::from_secs(20));
    assert_eq!(next_poll_delay(2), Duration::from_secs(30));
    assert_eq!(next_poll_delay(9), Duration::from_secs(30));
    assert_eq!(DEFAULT_MAX_POLL_DURATION, Duration::from_secs(1800));

    let poller = ActiveBuildPoller::new(Duration::from_secs(1800));
    let start = Instant::now();
    poller.add_subscriber(&run_id).await;
    poller.arm(&task_id, &run_id, "agreements", false, start).await;
    assert!(poller.take_due(start + Duration::from_secs(9)).await.is_empty());
    assert_eq!(poller.take_due(start + Duration::from_secs(10)).await.len(), 1);
    assert!(poller.take_due(start + Duration::from_secs(29)).await.is_empty());
    assert_eq!(poller.take_due(start + Duration::from_secs(30)).await.len(), 1);
    // Past 30m cap, target is evicted.
    assert!(poller.take_due(start + Duration::from_secs(1800)).await.is_empty());
    assert_eq!(poller.armed_count().await, 0);

    // Sanity check parser & scrubber exports.
    assert!(parse_boss_full_version("1.0.0 (42)").is_some());
    assert!(parse_boss_full_version("0.0.0-dev-unstamped").is_none());
    assert!(parse_boss_full_version("1.0.0").is_none());
    assert!(parse_boss_full_version("1.0.0 (0)").is_none());
    assert!(!scrub("bkua_1234567890abcdef1234567890").contains("bkua_"));
}

#[tokio::test]
async fn single_flight_dedups_concurrent_checks_and_s8_rejects_revoked_and_stale_devices() {
    let (_dir, db) = open_db();
    let task_id = create_human_task(&db, "Single flight & S8");
    let md = s7_and_s8_markdown();
    let def = parse_runbook(md);
    let run_id = db.reconcile_runbook(&task_id, md, None).unwrap();

    // Seed S7 verified build #42 at epoch 1000.
    let s7_fp = step_state(&db, &task_id, "enable-and-build").check_fingerprint_sha256;
    db.record_runbook_check(
        &run_id,
        "enable-and-build",
        &boss_engine_storage_values::runbook::RunbookCheckResult::builder()
            .check_fingerprint_sha256(s7_fp)
            .outcome(CheckOutcome::Pass)
            .reason(boss_engine_storage_values::runbook::CheckReason::Explicit)
            .summary("2/2 passed")
            .detail(boss_engine_storage_values::runbook::StepEvidenceDetail {
                signing: None,
                verified_build: Some(boss_engine_storage_values::runbook::VerifiedBuild {
                    marketing_version: "1.0.0".into(),
                    buildkite_build_number: 42,
                    testflight_build_numbers: vec!["42".into()],
                }),
            })
            .build(),
    )
    .unwrap();
    let s7_satisfied = step_state(&db, &task_id, "enable-and-build")
        .satisfied_at
        .unwrap()
        .parse::<i64>()
        .unwrap();

    let runner = CheckRunner::new(
        db.clone(),
        CheckRunnerConfig::default(),
        None,
        None,
        ActiveBuildPoller::default(),
    );
    runner.register_run(&task_id, def.clone()).await;

    // Seen before S7 completed -> rejected.
    pair_device(
        &db,
        "dev-early",
        "Early iPhone",
        "ios",
        "1.0.0 (42)",
        s7_satisfied - 5,
        false,
    );
    runner.notify_paired_device_event().await.unwrap();
    assert_eq!(step_state(&db, &task_id, "phone-connect").state, StepState::Ready);

    // Wrong platform -> rejected.
    pair_device(
        &db,
        "dev-mac",
        "Mac App",
        "macos",
        "1.0.0 (42)",
        s7_satisfied + 5,
        false,
    );
    runner.notify_paired_device_event().await.unwrap();
    assert_eq!(step_state(&db, &task_id, "phone-connect").state, StepState::Ready);

    // Revoked iOS device -> rejected.
    pair_device(
        &db,
        "dev-rev",
        "Revoked iPhone",
        "ios",
        "1.0.0 (42)",
        s7_satisfied + 10,
        true,
    );
    runner.notify_paired_device_event().await.unwrap();
    assert_eq!(step_state(&db, &task_id, "phone-connect").state, StepState::Ready);

    // Single-flight check against a slow mock ASC server.
    let single_task = create_human_task(&db, "Single flight ASC");
    let single_md = r#"---
kind: runbook
---
- [ ] Agreements {#agreements who=person after=none}

  Accept agreements.

  ```runbook-check
  kind: asc_api
  endpoint: /v1/profiles?limit=1
  ```
"#;
    let single_def = parse_runbook(single_md);
    db.reconcile_runbook(&single_task, single_md, None).unwrap();

    let asc_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/profiles"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(80))
                .set_body_json(json!({ "data": [] })),
        )
        .mount(&asc_server)
        .await;
    let calls = Arc::new(AtomicUsize::new(0));
    let asc_client = Arc::new(CountingAscClient {
        inner: Arc::new(HttpAscClient::with_base_url(asc_server.uri(), Arc::new(StaticJwt)).unwrap()),
        calls: calls.clone(),
    });
    let sf_runner = Arc::new(CheckRunner::new(
        db,
        CheckRunnerConfig::default(),
        Some(asc_client),
        None,
        ActiveBuildPoller::default(),
    ));
    let r1 = sf_runner.clone();
    let d1 = single_def.clone();
    let t1 = single_task.clone();
    let r2 = sf_runner.clone();
    let d2 = single_def;
    let t2 = single_task;
    let (res1, res2) = tokio::join!(
        r1.run_step(
            &d1,
            RunCheckRequest::builder()
                .work_item_id(t1)
                .step_id("agreements")
                .reason(CheckTriggerReason::Explicit)
                .build(),
        ),
        r2.run_step(
            &d2,
            RunCheckRequest::builder()
                .work_item_id(t2)
                .step_id("agreements")
                .reason(CheckTriggerReason::Explicit)
                .build(),
        ),
    );
    assert!(res1.unwrap().outcome == Some(CheckOutcome::Pass));
    assert!(res2.unwrap().outcome == Some(CheckOutcome::Pass));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn s4_sequence_s6_pipeline_schedule_and_poller_subscriber_rules() {
    let (_dir, db) = open_db();
    let task_id = create_human_task(&db, "S4 and S6");
    let md = r#"---
kind: runbook
---
- [ ] App record and internal group {#asc-app-and-group who=either approval=required after=none}

  Create app record and Boss Internal beta group.

  ```runbook-check
  kind: asc_api
  steps:
    - endpoint: /v1/apps?filter[bundleId]=dev.spinyfin.bossios
      expect:
        exact_field:
          where:
            bundleId: dev.spinyfin.bossios
            sku: boss-ios
      evidence: "App {{bundleId}} (id {{id}})"
    - endpoint: /v1/apps/{id}/betaGroups
      expect:
        exact_field:
          where:
            name: Boss Internal
            isInternalGroup: true
            hasAccessToAllBuilds: true
      evidence: "Group {{name}} ready"
  ```

- [ ] Create pipeline and hourly schedule {#create-pipeline who=agent approval=required after=none}

  Create inert pipeline and schedule.

  ```runbook-check
  kind: buildkite_api
  org: flunge
  pipeline: mono-boss-ios-release
  repository: spinyfin/mono
  default_branch: main
  expect_push_pr_disabled: true
  expect_schedule_cron: "0 * * * *"
  expect_env:
    BOSS_IOS_TESTFLIGHT_ENABLED: "0"
  ```
"#;
    let def = parse_runbook(md);
    let run_id = db.reconcile_runbook(&task_id, md, None).unwrap();

    let asc_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/apps"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{
                "id": "6739000001",
                "attributes": { "bundleId": "dev.spinyfin.bossios", "sku": "boss-ios" }
            }]
        })))
        .mount(&asc_server)
        .await;
    Mock::given(method("GET"))
        .and(path("/apps/6739000001/betaGroups"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{
                "id": "bg1",
                "attributes": {
                    "name": "Boss Internal",
                    "isInternalGroup": true,
                    "hasAccessToAllBuilds": true
                }
            }]
        })))
        .mount(&asc_server)
        .await;

    let bk_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v2/organizations/flunge/pipelines/mono-boss-ios-release"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "slug": "mono-boss-ios-release",
            "repository": "git@github.com:spinyfin/mono.git",
            "default_branch": "main",
            "env": { "BOSS_IOS_TESTFLIGHT_ENABLED": "0" },
            "provider": {
                "settings": { "build_branches": false, "build_pull_requests": false }
            }
        })))
        .mount(&bk_server)
        .await;
    Mock::given(method("GET"))
        .and(path(
            "/v2/organizations/flunge/pipelines/mono-boss-ios-release/schedules",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            { "cronline": "0 * * * *", "enabled": true }
        ])))
        .mount(&bk_server)
        .await;

    let runner = CheckRunner::new(
        db.clone(),
        CheckRunnerConfig::default(),
        Some(Arc::new(
            HttpAscClient::with_base_url(asc_server.uri(), Arc::new(StaticJwt)).unwrap(),
        )),
        Some(Arc::new(
            HttpBuildkiteClient::with_base_url(bk_server.uri(), "bkua_token_123456789012345").unwrap(),
        )),
        ActiveBuildPoller::default(),
    );
    let results = runner
        .run_all(&def, &task_id, CheckTriggerReason::OnOpen)
        .await
        .unwrap();
    assert_eq!(results.len(), 2);
    assert_eq!(step_state(&db, &task_id, "asc-app-and-group").state, StepState::Checked);
    assert_eq!(step_state(&db, &task_id, "create-pipeline").state, StepState::Checked);

    // Poller drops non-action target when no subscriber is attached, keeps action-triggered target.
    let poller = ActiveBuildPoller::new(Duration::from_secs(1800));
    let start = Instant::now();
    poller.arm(&task_id, &run_id, "create-pipeline", false, start).await;
    poller.arm(&task_id, &run_id, "asc-app-and-group", true, start).await;
    let due = poller.take_due(start + Duration::from_secs(10)).await;
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].key.step_id, "asc-app-and-group");
    assert_eq!(poller.armed_count().await, 1);
}
