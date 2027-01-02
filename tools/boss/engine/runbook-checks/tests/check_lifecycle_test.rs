use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use boss_engine_storage_values::runbook::StepClaim;
use boss_engine_storage_values::runbook::{
    CheckOutcome, CheckReason, LocalSigningFacts, RunbookCheckResult, RunbookStepState, StepEvidenceDetail, StepState,
    VerifiedBuild,
};
use boss_runbook_checks::asc_api::{AscClient, AscJwtSource, AscResponse, HttpAscClient};
use boss_runbook_checks::buildkite_api::{
    BuildkiteApiAdapter, BuildkiteClient, HttpBuildkiteClient, SecretPolicyStatus, secret_policy_admits_pipeline,
};
use boss_runbook_checks::poller::ActiveBuildPoller;
use boss_runbook_checks::{CheckRunner, CheckRunnerConfig, CheckTriggerReason, RunCheckRequest, RunCheckResponse};
use boss_runbook_format::CheckSpec;
use boss_runbook_format::Runbook;
use boss_work_db::{
    CreateChoreInput, CreatePairedClientInviteInput, CreateProductInput, RedeemPairedClientInviteInput, WorkDb,
    WorkDbTestCreators,
};
use serde_json::json;
use tempfile::TempDir;
use tokio::sync::Notify;
use tokio::time::Instant;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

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

fn valid_signing_facts(now_ms: i64) -> LocalSigningFacts {
    LocalSigningFacts::builder()
        .cert_subject_cn("Apple Distribution: Spinyfin LLC (6ZYE3S7J62)")
        .cert_team_id("6ZYE3S7J62")
        .cert_sha1_hex("ABCDEF1234567890ABCDEF1234567890ABCDEF12")
        .cert_not_after_ms(now_ms + 86_400_000)
        .profile_name("Boss iOS App Store")
        .profile_uuid("00000000-1111-2222-3333-444444444444")
        .profile_team_id("6ZYE3S7J62")
        .profile_app_id("6ZYE3S7J62.dev.spinyfin.bossios")
        .profile_get_task_allow(false)
        .profile_device_count(0)
        .profile_cert_sha1s(vec!["abcdef1234567890abcdef1234567890abcdef12".into()])
        .profile_expires_at_ms(now_ms + 86_400_000)
        .build()
}

struct StaticJwt;

#[async_trait]
impl AscJwtSource for StaticJwt {
    async fn bearer_jwt(&self) -> Result<String> {
        Ok("eyJhbGciOiJFUzI1NiJ9.eyJpc3MiOiJ0ZXN0In0.sig".to_owned())
    }
}

struct FailingAscClient;

#[async_trait]
impl AscClient for FailingAscClient {
    async fn get(&self, _path_and_query: &str) -> Result<AscResponse> {
        anyhow::bail!("connection reset by peer")
    }
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct GateAscClient {
    started: Arc<Notify>,
    release: Arc<Notify>,
    calls: Arc<AtomicUsize>,
    status: u16,
    body: String,
    #[builder(default)]
    active: Arc<AtomicUsize>,
    #[builder(default)]
    peak: Arc<AtomicUsize>,
}

#[async_trait]
impl AscClient for GateAscClient {
    async fn get(&self, _path_and_query: &str) -> Result<AscResponse> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let cur = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(cur, Ordering::SeqCst);
        self.started.notify_waiters();
        self.release.notified().await;
        self.active.fetch_sub(1, Ordering::SeqCst);
        Ok(AscResponse {
            status: self.status,
            body: self.body.clone(),
        })
    }
}

struct SurfaceToggleAscClient {
    db: WorkDb,
    calls: Arc<AtomicUsize>,
    step1_body: String,
}

#[async_trait]
impl AscClient for SurfaceToggleAscClient {
    async fn get(&self, _path_and_query: &str) -> Result<AscResponse> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        if n == 0 {
            self.db.set_runbook_surface(false).unwrap();
        }
        Ok(AscResponse {
            status: 200,
            body: self.step1_body.clone(),
        })
    }
}

fn asc_profile_md() -> &'static str {
    r#"---
kind: runbook
---
- [ ] Agreements {#agreements who=person after=none}

  Accept agreements.

  ```runbook-check
  kind: asc_api
  endpoint: /v1/profiles?limit=1
  ```
"#
}

fn release_markdown() -> &'static str {
    r#"---
kind: runbook
---
- [ ] Release {#release who=agent after=none}

  Verify the release.

  ```runbook-check
  kind: composite
  mode: testflight_release
  org: flunge
  pipeline: release
  branch: main
  enabled_env: RELEASE_ENABLED
  bundle_id: dev.spinyfin.bossios
  app_id: "123"
  marketing_version: "1.0.0"
  ```
"#
}

#[tokio::test]
async fn claimed_release_stays_ready_while_build_or_upload_is_in_progress() {
    for pinned in [false, true] {
        for (build_state, asc_state) in [
            ("scheduled", None),
            ("running", None),
            ("passed", Some("PROCESSING")),
            ("passed", None),
        ] {
            if !pinned && build_state == "passed" && asc_state.is_none() {
                continue; // A manual passed build may be an hourly no-op with no upload.
            }
            let (_dir, db) = open_db();
            let task = create_human_task(&db, "Release progress");
            let md = release_markdown();
            let definition = parse_runbook(md);
            let run = db.reconcile_runbook(&task, md, None).unwrap();
            db.record_runbook_claim(
                &run,
                "release",
                &StepClaim {
                    actor: "agent".into(),
                    at: "2027-01-01T00:00:00Z".into(),
                    note: if pinned {
                        r#"{"pinned_build_number":42}"#
                    } else {
                        "Release started"
                    }
                    .into(),
                },
            )
            .unwrap();
            let server = MockServer::start().await;
            Mock::given(path("/v2/organizations/flunge/pipelines/release"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({"env": {"RELEASE_ENABLED": "1"}})))
                .mount(&server)
                .await;
            let build = json!({"number": 42, "state": build_state, "branch": "main"});
            Mock::given(path("/v2/organizations/flunge/pipelines/release/builds/42"))
                .respond_with(ResponseTemplate::new(200).set_body_json(build.clone()))
                .mount(&server)
                .await;
            Mock::given(path("/v2/organizations/flunge/pipelines/release/builds"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!([build])))
                .mount(&server)
                .await;
            let data = asc_state
                .map(|state| {
                    vec![json!({
                        "id": "build", "attributes": {"version": "42", "processingState": state, "expired": false}
                    })]
                })
                .unwrap_or_default();
            Mock::given(path("/builds"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": data})))
                .mount(&server)
                .await;
            let poller = ActiveBuildPoller::default();
            poller.set_subscribers(&run, 1).await;
            let runner = CheckRunner::new(
                db.clone(),
                CheckRunnerConfig::default(),
                Some(Arc::new(
                    HttpAscClient::with_base_url(server.uri(), Arc::new(StaticJwt)).unwrap(),
                )),
                Some(Arc::new(
                    HttpBuildkiteClient::with_base_url(server.uri(), "token").unwrap(),
                )),
                poller,
            );
            runner.register_run(&task, definition.clone()).await;
            for reason in [CheckTriggerReason::PostAction, CheckTriggerReason::Explicit] {
                let response = runner
                    .run_step(
                        &definition,
                        RunCheckRequest::builder()
                            .work_item_id(&task)
                            .step_id("release")
                            .reason(reason)
                            .build(),
                    )
                    .await
                    .unwrap();
                assert_eq!(
                    response.outcome,
                    Some(CheckOutcome::InProgress),
                    "{pinned} {build_state} {asc_state:?}"
                );
                assert_eq!(step_state(&db, &task, "release").state, StepState::Ready);
            }
            let responses = runner
                .tick_poller(Instant::now() + Duration::from_secs(31))
                .await
                .unwrap();
            assert!(!responses.is_empty());
            assert_eq!(responses[0].outcome, Some(CheckOutcome::InProgress));
            let state = step_state(&db, &task, "release");
            assert_eq!(state.state, StepState::Ready);
            assert!(state.satisfied_at.is_none());
            assert!(state.failure_reason.is_none());
            assert!(state.evidence_summary.is_some());
        }
    }
}

#[tokio::test]
async fn buildkite_rejects_unknown_or_malformed_expectations_before_requesting() {
    let server = MockServer::start().await;
    let adapter = BuildkiteApiAdapter::new(Arc::new(
        HttpBuildkiteClient::with_base_url(server.uri(), "token").unwrap(),
    ));
    for extra in [
        json!({"expect_schedule_crno": "0 * * * *"}),
        json!({"expect_en": {"ENABLED": "0"}}),
        json!({"expect_env": "ENABLED=0"}),
        json!({"required_secrets": []}),
        json!({"required_secrets": ["KEY", 3]}),
        json!({"required_secrets": "KEY"}),
        json!({"required_secrets": [""]}),
        json!({"required_secrets": ["KEY"], "expect_env": {"ENABLED": "0"}}),
    ] {
        let mut value = json!({"kind": "buildkite_api", "org": "flunge", "pipeline": "release"});
        value
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let spec: CheckSpec = serde_json::from_value(value).unwrap();
        assert_eq!(
            adapter.evaluate(&spec).await.unwrap().outcome,
            CheckOutcome::FailMalformed
        );
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn pipeline_checks_exact_repository_and_uploaded_yaml() {
    let server = MockServer::start().await;
    let adapter = BuildkiteApiAdapter::new(Arc::new(
        HttpBuildkiteClient::with_base_url(server.uri(), "token").unwrap(),
    ));
    let spec: CheckSpec = serde_json::from_value(json!({
        "kind": "buildkite_api", "org": "flunge", "pipeline": "release",
        "repository": "spinyfin/mono",
        "expect_pipeline_file": ".buildkite/pipeline-boss-ios-release.yml"
    }))
    .unwrap();
    for (repository, command, expected) in [
        (
            "git@github.com:spinyfin/mono.git",
            "buildkite-agent pipeline upload .buildkite/pipeline-boss-ios-release.yml",
            CheckOutcome::Pass,
        ),
        (
            "https://github.com/SPINYFIN/mono.git",
            "buildkite-agent pipeline upload .buildkite/pipeline-boss-ios-release.yml",
            CheckOutcome::Pass,
        ),
        (
            "git@github.com:spinyfin/mono-anything.git",
            "buildkite-agent pipeline upload .buildkite/pipeline-boss-ios-release.yml",
            CheckOutcome::FailMalformed,
        ),
        (
            "git@github.com:spinyfin/mono.git",
            "buildkite-agent pipeline upload .buildkite/pipeline.yml",
            CheckOutcome::FailMalformed,
        ),
        (
            "git@github.com:spinyfin/mono.git",
            "echo buildkite-agent pipeline upload .buildkite/pipeline-boss-ios-release.yml",
            CheckOutcome::FailMalformed,
        ),
    ] {
        server.reset().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "repository": repository, "configuration": format!("steps:\n  - command: {command}\n")
            })))
            .mount(&server)
            .await;
        assert_eq!(
            adapter.evaluate(&spec).await.unwrap().outcome,
            expected,
            "{repository} {command}"
        );
    }
}

#[tokio::test]
async fn credential_errors_preserve_checked_evidence_and_active_poll() {
    for kind in ["asc_api", "buildkite_api"] {
        for status in [401, 403] {
            let (_dir, db) = open_db();
            let task = create_human_task(&db, "Credential unavailable");
            let md = if kind == "asc_api" {
                asc_profile_md().to_owned()
            } else {
                asc_profile_md().replace(
                    "kind: asc_api\n  endpoint: /v1/profiles?limit=1",
                    "kind: buildkite_api\n  pipeline: release",
                )
            };
            let definition = parse_runbook(&md);
            let run = db.reconcile_runbook(&task, &md, None).unwrap();
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
                .mount(&server)
                .await;
            let poller = ActiveBuildPoller::default();
            poller.set_subscribers(&run, 1).await;
            let runner = CheckRunner::new(
                db.clone(),
                CheckRunnerConfig::default(),
                Some(Arc::new(
                    HttpAscClient::with_base_url(server.uri(), Arc::new(StaticJwt)).unwrap(),
                )),
                Some(Arc::new(
                    HttpBuildkiteClient::with_base_url(server.uri(), "token").unwrap(),
                )),
                poller.clone(),
            );
            runner.register_run(&task, definition.clone()).await;
            let request = || {
                RunCheckRequest::builder()
                    .work_item_id(&task)
                    .step_id("agreements")
                    .reason(CheckTriggerReason::Explicit)
                    .build()
            };
            assert_eq!(
                runner.run_step(&definition, request()).await.unwrap().outcome,
                Some(CheckOutcome::Pass)
            );
            let before = step_state(&db, &task, "agreements");
            server.reset().await;
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(status))
                .mount(&server)
                .await;
            poller.arm(&task, &run, "agreements", false, Instant::now()).await;
            let response = runner.run_step(&definition, request()).await.unwrap();
            assert!(response.unavailable);
            assert!(response.summary.unwrap().contains("credential needs attention"));
            let after = step_state(&db, &task, "agreements");
            assert_eq!(after.state, StepState::Checked);
            assert_eq!(after.evidence_summary, before.evidence_summary);
            assert_eq!(after.satisfied_at, before.satisfied_at);
            assert!(poller.get(&run, "agreements").await.is_some());
        }
    }
}

#[tokio::test]
async fn single_flight_owner_persistence_error_delivers_err_to_waiter() {
    let (_dir, db) = open_db();
    let task_id = create_human_task(&db, "SF error");
    let md_v1 = asc_profile_md();
    let md_v2 = r#"---
kind: runbook
---
- [ ] Agreements {#agreements who=person after=none}

  Accept agreements.

  ```runbook-check
  kind: asc_api
  endpoint: /v1/profiles?limit=2
  ```
"#;
    let def_v1 = parse_runbook(md_v1);
    db.reconcile_runbook(&task_id, md_v1, None).unwrap();

    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let client = Arc::new(
        GateAscClient::builder()
            .started(started.clone())
            .release(release.clone())
            .calls(calls.clone())
            .status(200)
            .body(json!({ "data": [] }).to_string())
            .build(),
    );
    let runner = Arc::new(CheckRunner::new(
        db.clone(),
        CheckRunnerConfig::default(),
        Some(client),
        None,
        ActiveBuildPoller::default(),
    ));

    let r1 = runner.clone();
    let d1 = def_v1.clone();
    let t1 = task_id.clone();
    let owner = tokio::spawn(async move {
        r1.run_step(
            &d1,
            RunCheckRequest::builder()
                .work_item_id(t1)
                .step_id("agreements")
                .reason(CheckTriggerReason::Explicit)
                .build(),
        )
        .await
    });

    started.notified().await;

    let r2 = runner.clone();
    let d2 = def_v1.clone();
    let t2 = task_id.clone();
    let waiter = tokio::spawn(async move {
        r2.run_step(
            &d2,
            RunCheckRequest::builder()
                .work_item_id(t2)
                .step_id("agreements")
                .reason(CheckTriggerReason::Explicit)
                .build(),
        )
        .await
    });

    tokio::task::yield_now().await;
    // Reconcile to a new fingerprint while owner is blocked on HTTP so record_runbook_check rejects it.
    db.reconcile_runbook(&task_id, md_v2, None).unwrap();
    release.notify_waiters();

    let res1 = tokio::time::timeout(Duration::from_secs(5), owner)
        .await
        .expect("owner must not hang")
        .unwrap();
    let res2 = tokio::time::timeout(Duration::from_secs(5), waiter)
        .await
        .expect("waiter must not hang")
        .unwrap();
    assert!(res1.is_err(), "expected owner error, got {res1:?}");
    assert!(res2.is_err(), "expected waiter error, got {res2:?}");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn single_flight_cancelled_owner_wakes_waiter_to_complete() {
    let (_dir, db) = open_db();
    let task_id = create_human_task(&db, "SF cancel");
    let md = asc_profile_md();
    let def = parse_runbook(md);
    db.reconcile_runbook(&task_id, md, None).unwrap();

    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let client = Arc::new(
        GateAscClient::builder()
            .started(started.clone())
            .release(release.clone())
            .calls(calls.clone())
            .status(200)
            .body(json!({ "data": [] }).to_string())
            .build(),
    );
    let runner = Arc::new(CheckRunner::new(
        db.clone(),
        CheckRunnerConfig::default(),
        Some(client),
        None,
        ActiveBuildPoller::default(),
    ));

    let r1 = runner.clone();
    let d1 = def.clone();
    let t1 = task_id.clone();
    let owner = tokio::spawn(async move {
        r1.run_step(
            &d1,
            RunCheckRequest::builder()
                .work_item_id(t1)
                .step_id("agreements")
                .reason(CheckTriggerReason::Explicit)
                .build(),
        )
        .await
    });
    started.notified().await;

    let r2 = runner.clone();
    let d2 = def.clone();
    let t2 = task_id.clone();
    let waiter = tokio::spawn(async move {
        r2.run_step(
            &d2,
            RunCheckRequest::builder()
                .work_item_id(t2)
                .step_id("agreements")
                .reason(CheckTriggerReason::Explicit)
                .build(),
        )
        .await
    });
    tokio::task::yield_now().await;

    owner.abort();
    let _ = owner.await;
    // Release the waiter's retry attempt.
    release.notify_waiters();

    let resp = tokio::time::timeout(Duration::from_secs(5), waiter)
        .await
        .expect("waiter must complete after owner cancel")
        .unwrap()
        .unwrap();
    assert_eq!(resp.outcome, Some(CheckOutcome::Pass));
    assert_eq!(step_state(&db, &task_id, "agreements").state, StepState::Checked);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn checked_step_stays_checked_on_503_and_armed_poll_survives_unavailable_tick() {
    let (_dir, db) = open_db();
    let task_id = create_human_task(&db, "Unavailable 503");
    let md = asc_profile_md();
    let def = parse_runbook(md);
    let run_id = db.reconcile_runbook(&task_id, md, None).unwrap();

    let asc_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/profiles"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": [] })))
        .mount(&asc_server)
        .await;

    let poller = ActiveBuildPoller::default();
    let runner = CheckRunner::new(
        db.clone(),
        CheckRunnerConfig::default(),
        Some(Arc::new(
            HttpAscClient::with_base_url(asc_server.uri(), Arc::new(StaticJwt)).unwrap(),
        )),
        None,
        poller.clone(),
    );
    runner.register_run(&task_id, def.clone()).await;

    // First pass ticks CHECKED.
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
    assert_eq!(step_state(&db, &task_id, "agreements").state, StepState::Checked);

    // 503 must be unavailable, NOT regress CHECKED, and NOT cancel an armed poll.
    asc_server.reset().await;
    Mock::given(method("GET"))
        .and(path("/profiles"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&asc_server)
        .await;

    let start = Instant::now();
    poller.add_subscriber(&run_id).await;
    poller.arm(&task_id, &run_id, "agreements", true, start).await;

    let ticked = runner.tick_poller(start + Duration::from_secs(10)).await.unwrap();
    assert_eq!(ticked.len(), 1);
    assert!(ticked[0].unavailable);
    assert!(ticked[0].outcome.is_none());
    assert_eq!(step_state(&db, &task_id, "agreements").state, StepState::Checked);
    assert_eq!(poller.armed_count().await, 1);

    // 429 also stays CHECKED and unavailable.
    asc_server.reset().await;
    Mock::given(method("GET"))
        .and(path("/profiles"))
        .respond_with(ResponseTemplate::new(429))
        .mount(&asc_server)
        .await;
    let resp_429 = runner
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
    assert!(resp_429.unavailable);
    assert_eq!(step_state(&db, &task_id, "agreements").state, StepState::Checked);

    // Transport error also stays CHECKED and unavailable.
    let err_runner = CheckRunner::new(
        db.clone(),
        CheckRunnerConfig::default(),
        Some(Arc::new(FailingAscClient)),
        None,
        ActiveBuildPoller::default(),
    );
    let resp_err = err_runner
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
    assert!(resp_err.unavailable);
    assert_eq!(step_state(&db, &task_id, "agreements").state, StepState::Checked);
}

#[tokio::test]
async fn reconciled_stricter_definition_rejects_old_def_signing_and_freshness_cache() {
    let (_dir, db) = open_db();
    let task_id = create_human_task(&db, "Fingerprint fence");
    let md_v1 = r#"---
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
    let md_v2 = r#"---
kind: runbook
---
- [ ] Export signing files {#signing-files who=person after=none}

  Select `.p12` and `.mobileprovision`.

  ```runbook-check
  kind: apple_signing_files
  team_id: 9NEWTEAM99
  app_id: 9NEWTEAM99.dev.spinyfin.bossios
  ```
"#;
    let def_v1 = parse_runbook(md_v1);
    let def_v2 = parse_runbook(md_v2);
    db.reconcile_runbook(&task_id, md_v1, None).unwrap();

    let runner = CheckRunner::new(
        db.clone(),
        CheckRunnerConfig::builder()
            .freshness_window(Duration::from_secs(30))
            .build(),
        None,
        None,
        ActiveBuildPoller::default(),
    );

    // OnOpen populates freshness cache for v1.
    let r1 = runner
        .run_step(
            &def_v1,
            RunCheckRequest::builder()
                .work_item_id(&task_id)
                .step_id("signing-files")
                .reason(CheckTriggerReason::OnOpen)
                .build(),
        )
        .await
        .unwrap();
    assert!(!r1.skipped_fresh);

    // Reconcile to stricter v2 requirements.
    db.reconcile_runbook(&task_id, md_v2, None).unwrap();

    // Old definition run_step must be rejected.
    let old_err = runner
        .run_step(
            &def_v1,
            RunCheckRequest::builder()
                .work_item_id(&task_id)
                .step_id("signing-files")
                .reason(CheckTriggerReason::OnOpen)
                .build(),
        )
        .await;
    assert!(old_err.is_err());

    // Old definition signing submission must be rejected.
    let now_ms = boss_engine_utils::epoch_time::now_epoch_ms() as i64;
    let facts = valid_signing_facts(now_ms);
    let old_sign_err = runner
        .record_local_signing_check(&def_v1, &task_id, "signing-files", facts, now_ms)
        .await;
    assert!(old_sign_err.is_err());

    // New definition OnOpen inside v1's 30s window must NOT hit the stale freshness cache.
    let r2 = runner
        .run_step(
            &def_v2,
            RunCheckRequest::builder()
                .work_item_id(&task_id)
                .step_id("signing-files")
                .reason(CheckTriggerReason::OnOpen)
                .build(),
        )
        .await
        .unwrap();
    assert!(!r2.skipped_fresh);
}

#[tokio::test]
async fn runbook_surface_disabled_mid_sequence_stops_second_request_and_arms_no_poll() {
    let (_dir, db) = open_db();
    let task_id = create_human_task(&db, "Surface mid-seq");
    let md = r#"---
kind: runbook
---
- [ ] App record and group {#asc-app who=either after=none}

  Create app record and beta group.

  ```runbook-check
  kind: asc_api
  steps:
    - endpoint: /v1/apps?filter[bundleId]=dev.spinyfin.bossios
      expect:
        exact_field:
          where:
            bundleId: dev.spinyfin.bossios
    - endpoint: /v1/apps/{{id}}/betaGroups
      expect:
        exact_field:
          where:
            name: Boss Internal
  ```
"#;
    let def = parse_runbook(md);
    db.reconcile_runbook(&task_id, md, None).unwrap();

    let calls = Arc::new(AtomicUsize::new(0));
    let client = Arc::new(SurfaceToggleAscClient {
        db: db.clone(),
        calls: calls.clone(),
        step1_body: json!({
            "data": [{
                "id": "6739000001",
                "attributes": { "bundleId": "dev.spinyfin.bossios" }
            }]
        })
        .to_string(),
    });
    let poller = ActiveBuildPoller::default();
    let runner = CheckRunner::new(
        db.clone(),
        CheckRunnerConfig::default(),
        Some(client),
        None,
        poller.clone(),
    );
    let resp = runner
        .run_step(
            &def,
            RunCheckRequest::builder()
                .work_item_id(&task_id)
                .step_id("asc-app")
                .reason(CheckTriggerReason::Explicit)
                .build(),
        )
        .await
        .unwrap();
    assert!(resp.skipped_disabled);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(poller.armed_count().await, 0);
}

#[tokio::test]
async fn explicit_joining_passive_missing_secret_marks_failed() {
    let (_dir, db) = open_db();
    let task_id = create_human_task(&db, "Joined Explicit");
    let md = asc_profile_md();
    let def = parse_runbook(md);
    db.reconcile_runbook(&task_id, md, None).unwrap();

    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let client = Arc::new(
        GateAscClient::builder()
            .started(started.clone())
            .release(release.clone())
            .calls(calls.clone())
            .status(403)
            .body(
                json!({
                    "errors": [{
                        "code": "FORBIDDEN.REQUIRED_AGREEMENTS_MISSING_OR_EXPIRED",
                        "detail": "PLA Update available"
                    }]
                })
                .to_string(),
            )
            .build(),
    );
    let runner = Arc::new(CheckRunner::new(
        db.clone(),
        CheckRunnerConfig::default(),
        Some(client),
        None,
        ActiveBuildPoller::default(),
    ));

    let r1 = runner.clone();
    let d1 = def.clone();
    let t1 = task_id.clone();
    let passive = tokio::spawn(async move {
        r1.run_step(
            &d1,
            RunCheckRequest::builder()
                .work_item_id(t1)
                .step_id("agreements")
                .reason(CheckTriggerReason::OnOpen)
                .build(),
        )
        .await
    });
    started.notified().await;

    let r2 = runner.clone();
    let d2 = def.clone();
    let t2 = task_id.clone();
    let explicit = tokio::spawn(async move {
        r2.run_step(
            &d2,
            RunCheckRequest::builder()
                .work_item_id(t2)
                .step_id("agreements")
                .reason(CheckTriggerReason::Explicit)
                .build(),
        )
        .await
    });
    tokio::task::yield_now().await;
    release.notify_waiters();

    let _ = passive.await.unwrap().unwrap();
    let _ = explicit.await.unwrap().unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(step_state(&db, &task_id, "agreements").state, StepState::Failed);
}

#[tokio::test]
async fn action_triggered_waiter_upgrades_armed_poll_on_in_flight_build() {
    let (_dir, db) = open_db();
    let task_id = create_human_task(&db, "Action poll upgrade");
    let md = r#"---
kind: runbook
---
- [ ] Switch on TestFlight {#enable-and-build who=agent after=none}

  Enable.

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
"#;
    let def = parse_runbook(md);
    let run_id = db.reconcile_runbook(&task_id, md, None).unwrap();

    let bk_server = MockServer::start().await;
    let asc_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v2/organizations/flunge/pipelines/mono-boss-ios-release"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(80))
                .set_body_json(json!({
                    "slug": "mono-boss-ios-release",
                    "env": { "BOSS_IOS_TESTFLIGHT_ENABLED": "1" }
                })),
        )
        .mount(&bk_server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v2/organizations/flunge/pipelines/mono-boss-ios-release/builds"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            { "number": 99, "state": "running", "branch": "main" }
        ])))
        .mount(&bk_server)
        .await;
    Mock::given(method("GET"))
        .and(path("/builds"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": [] })))
        .mount(&asc_server)
        .await;

    let poller = ActiveBuildPoller::default();
    let runner = Arc::new(CheckRunner::new(
        db,
        CheckRunnerConfig::default(),
        Some(Arc::new(
            HttpAscClient::with_base_url(asc_server.uri(), Arc::new(StaticJwt)).unwrap(),
        )),
        Some(Arc::new(
            HttpBuildkiteClient::with_base_url(bk_server.uri(), "bkua_token_123456789012345").unwrap(),
        )),
        poller.clone(),
    ));

    let r1 = runner.clone();
    let d1 = def.clone();
    let t1 = task_id.clone();
    let r2 = runner.clone();
    let d2 = def;
    let t2 = task_id;
    let (res1, res2) = tokio::join!(
        async move {
            r1.run_step(
                &d1,
                RunCheckRequest::builder()
                    .work_item_id(t1)
                    .step_id("enable-and-build")
                    .reason(CheckTriggerReason::OnOpen)
                    .action_triggered(false)
                    .build(),
            )
            .await
        },
        async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            r2.run_step(
                &d2,
                RunCheckRequest::builder()
                    .work_item_id(t2)
                    .step_id("enable-and-build")
                    .reason(CheckTriggerReason::Explicit)
                    .action_triggered(true)
                    .build(),
            )
            .await
        }
    );
    assert_eq!(res1.unwrap().poll_hints.len(), 1);
    assert_eq!(res2.unwrap().poll_hints.len(), 1);
    let target = poller
        .get(&run_id, "enable-and-build")
        .await
        .expect("poll must be armed");
    assert!(
        target.action_triggered,
        "joined action_triggered waiter must upgrade poll"
    );
}

#[tokio::test]
async fn per_run_concurrency_cap_clamped_to_three_across_run_all_and_run_step() {
    let (_dir, db) = open_db();
    let task_id = create_human_task(&db, "Concurrency cap");
    let md = r#"---
kind: runbook
---
- [ ] Step 1 {#s1 who=person after=none}

  S1.

  ```runbook-check
  kind: asc_api
  endpoint: /v1/profiles?limit=1
  ```

- [ ] Step 2 {#s2 who=person after=none}

  S2.

  ```runbook-check
  kind: asc_api
  endpoint: /v1/profiles?limit=2
  ```

- [ ] Step 3 {#s3 who=person after=none}

  S3.

  ```runbook-check
  kind: asc_api
  endpoint: /v1/profiles?limit=3
  ```

- [ ] Step 4 {#s4 who=person after=none}

  S4.

  ```runbook-check
  kind: asc_api
  endpoint: /v1/profiles?limit=4
  ```

- [ ] Step 5 {#s5 who=person after=none}

  S5.

  ```runbook-check
  kind: asc_api
  endpoint: /v1/profiles?limit=5
  ```
"#;
    let def = parse_runbook(md);
    db.reconcile_runbook(&task_id, md, None).unwrap();

    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let client = Arc::new(
        GateAscClient::builder()
            .started(started.clone())
            .release(release.clone())
            .calls(Arc::new(AtomicUsize::new(0)))
            .status(200)
            .body(json!({ "data": [] }).to_string())
            .active(active.clone())
            .peak(peak.clone())
            .build(),
    );
    let runner = Arc::new(CheckRunner::new(
        db,
        CheckRunnerConfig::builder().max_concurrent_per_run(10).build(),
        Some(client),
        None,
        ActiveBuildPoller::default(),
    ));

    let r_all = runner.clone();
    let d_all = def.clone();
    let t_all = task_id.clone();
    let h_all = tokio::spawn(async move { r_all.run_all(&d_all, &t_all, CheckTriggerReason::Explicit).await });

    let r_s5 = runner.clone();
    let d_s5 = def.clone();
    let t_s5 = task_id.clone();
    let h_s5 = tokio::spawn(async move {
        r_s5.run_step(
            &d_s5,
            RunCheckRequest::builder()
                .work_item_id(t_s5)
                .step_id("s5")
                .reason(CheckTriggerReason::Explicit)
                .build(),
        )
        .await
    });

    // Wait briefly for permits to saturate.
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(
        peak.load(Ordering::SeqCst) <= 3,
        "peak was {}",
        peak.load(Ordering::SeqCst)
    );
    for _ in 0..5 {
        release.notify_waiters();
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    let _ = h_all.await.unwrap().unwrap();
    let _ = h_s5.await.unwrap().unwrap();
    assert!(peak.load(Ordering::SeqCst) <= 3);
}

#[tokio::test]
async fn asc_expect_rejects_empty_unknown_and_mismatched_status_and_double_brace_substitutes_cleanly() {
    let (_dir, db) = open_db();
    let task_id = create_human_task(&db, "ASC expect & subst");
    let asc_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/apps"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{ "id": "6739000001", "attributes": { "bundleId": "dev.spinyfin.bossios" } }]
        })))
        .mount(&asc_server)
        .await;
    Mock::given(method("GET"))
        .and(path("/apps/6739000001/betaGroups"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{ "id": "bg1", "attributes": { "name": "Boss Internal" } }]
        })))
        .mount(&asc_server)
        .await;

    let runner = CheckRunner::new(
        db.clone(),
        CheckRunnerConfig::default(),
        Some(Arc::new(
            HttpAscClient::with_base_url(asc_server.uri(), Arc::new(StaticJwt)).unwrap(),
        )),
        None,
        ActiveBuildPoller::default(),
    );

    // Mismatched http_status
    let md_status = r#"---
kind: runbook
---
- [ ] Bad status {#bad-status who=person after=none}

  Check.

  ```runbook-check
  kind: asc_api
  endpoint: /v1/apps
  expect:
    http_status: 201
  ```
"#;
    let def_status = parse_runbook(md_status);
    db.reconcile_runbook(&task_id, md_status, None).unwrap();
    let resp = runner
        .run_step(
            &def_status,
            RunCheckRequest::builder()
                .work_item_id(&task_id)
                .step_id("bad-status")
                .reason(CheckTriggerReason::Explicit)
                .build(),
        )
        .await
        .unwrap();
    assert_eq!(resp.outcome, Some(CheckOutcome::FailMalformed));

    // Empty expect object
    let task_empty = create_human_task(&db, "Empty expect");
    let md_empty = r#"---
kind: runbook
---
- [ ] Empty {#empty who=person after=none}

  Check.

  ```runbook-check
  kind: asc_api
  endpoint: /v1/apps
  expect: {}
  ```
"#;
    let def_empty = parse_runbook(md_empty);
    db.reconcile_runbook(&task_empty, md_empty, None).unwrap();
    let resp = runner
        .run_step(
            &def_empty,
            RunCheckRequest::builder()
                .work_item_id(&task_empty)
                .step_id("empty")
                .reason(CheckTriggerReason::Explicit)
                .build(),
        )
        .await
        .unwrap();
    assert_eq!(resp.outcome, Some(CheckOutcome::FailMalformed));

    // Unknown key in expect
    let task2 = create_human_task(&db, "Unknown expect");
    let md_unk = r#"---
kind: runbook
---
- [ ] Unknown {#unk who=person after=none}

  Check.

  ```runbook-check
  kind: asc_api
  endpoint: /v1/apps
  expect:
    exact_feild:
      where:
        bundleId: dev.spinyfin.bossios
  ```
"#;
    let def_unk = parse_runbook(md_unk);
    db.reconcile_runbook(&task2, md_unk, None).unwrap();
    let resp = runner
        .run_step(
            &def_unk,
            RunCheckRequest::builder()
                .work_item_id(&task2)
                .step_id("unk")
                .reason(CheckTriggerReason::Explicit)
                .build(),
        )
        .await
        .unwrap();
    assert_eq!(resp.outcome, Some(CheckOutcome::FailMalformed));

    // Double-brace {{id}} substitution leaves no stray braces
    let task3 = create_human_task(&db, "Double brace");
    let md_sub = r#"---
kind: runbook
---
- [ ] Sub {#sub who=person after=none}

  Check.

  ```runbook-check
  kind: asc_api
  steps:
    - endpoint: /v1/apps
      expect:
        exact_field:
          where:
            bundleId: dev.spinyfin.bossios
    - endpoint: /v1/apps/{{id}}/betaGroups
      expect:
        exact_field:
          where:
            name: Boss Internal
  ```
"#;
    let def_sub = parse_runbook(md_sub);
    db.reconcile_runbook(&task3, md_sub, None).unwrap();
    let resp = runner
        .run_step(
            &def_sub,
            RunCheckRequest::builder()
                .work_item_id(&task3)
                .step_id("sub")
                .reason(CheckTriggerReason::Explicit)
                .build(),
        )
        .await
        .unwrap();
    assert_eq!(resp.outcome, Some(CheckOutcome::Pass));
}

#[tokio::test]
async fn buildkite_secret_policy_and_pagination() {
    // Branch constraints also accept list values.
    assert_eq!(
        secret_policy_admits_pipeline(
            Some("- pipeline_slug: mono-boss-ios-release\n  build_branch: develop\n"),
            "mono-boss-ios-release"
        ),
        SecretPolicyStatus::NotAdmitted
    );
    assert_eq!(
        secret_policy_admits_pipeline(
            Some("- pipeline_slug:\n    - other\n    - mono-boss-ios-release\n"),
            "mono-boss-ios-release"
        ),
        SecretPolicyStatus::Admitted
    );
    assert_eq!(
        secret_policy_admits_pipeline(
            Some("- pipeline_slug: mono-boss-ios-release\n  build_branch:\n    - develop\n    - main\n"),
            "mono-boss-ios-release"
        ),
        SecretPolicyStatus::Admitted
    );
    assert_eq!(
        secret_policy_admits_pipeline(
            Some("- pipeline_slug: mono-boss-ios-release\n  build_branch:\n    - develop\n    - staging\n"),
            "mono-boss-ios-release"
        ),
        SecretPolicyStatus::NotAdmitted
    );

    // C10: pagination for clusters and secrets
    let bk_server = MockServer::start().await;
    let clusters_p1: Vec<_> = (0..100)
        .map(|i| json!({ "id": format!("c-{i}"), "name": format!("cluster-{i}") }))
        .collect();
    let clusters_p2 = json!([{ "id": "c-target", "name": "ios-target" }]);
    Mock::given(method("GET"))
        .and(path("/v2/organizations/flunge/clusters"))
        .and(query_param("per_page", "100"))
        .and(query_param("page", "1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(clusters_p1))
        .mount(&bk_server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v2/organizations/flunge/clusters"))
        .and(query_param("per_page", "100"))
        .and(query_param("page", "2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(clusters_p2))
        .mount(&bk_server)
        .await;

    let secrets_p1: Vec<_> = (0..100)
        .map(|i| json!({ "key": format!("OTHER_{i}"), "policy": "- pipeline_slug: other\n" }))
        .collect();
    let secrets_p2 = json!([{
        "key": "BOSS_DEVELOPER_TEAM_ID",
        "policy": "- pipeline_slug: mono-boss-ios-release\n"
    }]);
    Mock::given(method("GET"))
        .and(path("/v2/organizations/flunge/clusters/c-target/secrets"))
        .and(query_param("per_page", "100"))
        .and(query_param("page", "1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(secrets_p1))
        .mount(&bk_server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v2/organizations/flunge/clusters/c-target/secrets"))
        .and(query_param("per_page", "100"))
        .and(query_param("page", "2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(secrets_p2))
        .mount(&bk_server)
        .await;

    let bk_client: Arc<dyn BuildkiteClient> =
        Arc::new(HttpBuildkiteClient::with_base_url(bk_server.uri(), "bkua_token_123456789012345").unwrap());
    let adapter = BuildkiteApiAdapter::new(bk_client);
    let eval = adapter
        .check_cluster_secrets(
            "flunge",
            Some("ios-target"),
            "mono-boss-ios-release",
            &["BOSS_DEVELOPER_TEAM_ID".to_owned()],
        )
        .await
        .unwrap();
    assert_eq!(eval.outcome, CheckOutcome::Pass);
}

#[tokio::test]
async fn stale_registered_run_does_not_block_valid_s8_wake() {
    let (_dir, db) = open_db();
    let task_id = create_human_task(&db, "Valid S8");
    let md = r#"---
kind: runbook
---
- [ ] Switch on TestFlight {#enable-and-build who=agent after=none}

  Enable.

  ```runbook-check
  kind: buildkite_api
  org: flunge
  pipeline: mono-boss-ios-release
  ```

- [ ] Install on iPhone {#phone-connect who=person after=enable-and-build}

  Open TestFlight build.

  ```runbook-check
  kind: engine_state
  query: paired_device_connected
  from_step_evidence: enable-and-build
  ```
"#;
    let def = parse_runbook(md);
    let run_id = db.reconcile_runbook(&task_id, md, None).unwrap();

    let s7_fp = step_state(&db, &task_id, "enable-and-build").check_fingerprint_sha256;
    db.record_runbook_check(
        &run_id,
        "enable-and-build",
        &RunbookCheckResult::builder()
            .check_fingerprint_sha256(s7_fp)
            .outcome(CheckOutcome::Pass)
            .reason(CheckReason::Explicit)
            .summary("passed")
            .detail(StepEvidenceDetail {
                signing: None,
                verified_build: Some(VerifiedBuild {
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

    let mut secret = [1u8; 32];
    secret[0] = 77;
    let mut token = [2u8; 32];
    token[0] = 88;
    db.create_paired_client_invite(
        &CreatePairedClientInviteInput::builder()
            .invite_id("inv_valid")
            .label("iPhone")
            .secret_sha256(secret)
            .created_at(100)
            .expires_at(s7_satisfied + 1000)
            .build(),
    )
    .unwrap();
    db.redeem_paired_client_invite(
        &RedeemPairedClientInviteInput::builder()
            .secret_sha256(secret)
            .device_id("dev_valid")
            .device_name("iPhone")
            .platform("ios")
            .client_version("1.0.0 (42)".to_owned())
            .token_sha256(token)
            .now_epoch_s(s7_satisfied + 20)
            .max_failed_attempts(5)
            .build(),
    )
    .unwrap();

    let runner = CheckRunner::new(
        db.clone(),
        CheckRunnerConfig::default(),
        None,
        None,
        ActiveBuildPoller::default(),
    );
    runner.register_run("stale-nonexistent-work-item", def.clone()).await;
    runner.register_run(&task_id, def).await;

    let resps = runner.notify_paired_device_event().await.unwrap();
    assert_eq!(resps.len(), 1);
    assert_eq!(step_state(&db, &task_id, "phone-connect").state, StepState::Checked);
}

/// First request blocks on `release` and reports the agreement as missing;
/// every later request passes at once.
struct SlowFirstAscClient {
    started: Arc<Notify>,
    release: Arc<Notify>,
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl AscClient for SlowFirstAscClient {
    async fn get(&self, _path_and_query: &str) -> Result<AscResponse> {
        if self.calls.fetch_add(1, Ordering::SeqCst) > 0 {
            return Ok(AscResponse {
                status: 200,
                body: json!({ "data": [] }).to_string(),
            });
        }
        self.started.notify_one();
        self.release.notified().await;
        Ok(AscResponse {
            status: 403,
            body: json!({ "errors": [{ "code": "FORBIDDEN.REQUIRED_AGREEMENTS_MISSING_OR_EXPIRED" }] }).to_string(),
        })
    }
}

/// Start an on-open check that blocks on HTTP, queue `later` requests for the
/// same step behind it, then let it finish. Returns the later responses, the
/// number of HTTP requests issued, and the final step state.
async fn overlap_slow_on_open_check(later: &[CheckTriggerReason]) -> (Vec<RunCheckResponse>, usize, StepState) {
    let (_dir, db) = open_db();
    let task_id = create_human_task(&db, "Overlap");
    let md = asc_profile_md();
    let def = parse_runbook(md);
    db.reconcile_runbook(&task_id, md, None).unwrap();

    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let runner = Arc::new(CheckRunner::new(
        db.clone(),
        CheckRunnerConfig::default(),
        Some(Arc::new(SlowFirstAscClient {
            started: started.clone(),
            release: release.clone(),
            calls: calls.clone(),
        })),
        None,
        ActiveBuildPoller::default(),
    ));
    let spawn = |reason| {
        let (runner, def, task_id) = (runner.clone(), def.clone(), task_id.clone());
        tokio::spawn(async move {
            let request = RunCheckRequest::builder()
                .work_item_id(task_id)
                .step_id("agreements")
                .reason(reason)
                .build();
            runner.run_step(&def, request).await.unwrap()
        })
    };

    let older = spawn(CheckTriggerReason::OnOpen);
    started.notified().await;
    let mut handles = Vec::new();
    for reason in later {
        handles.push(spawn(*reason));
        // Let the request run until it blocks (or, if unordered, completes).
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    release.notify_one();

    older.await.unwrap();
    let mut responses = Vec::new();
    for handle in handles {
        responses.push(handle.await.unwrap());
    }
    let state = step_state(&db, &task_id, "agreements").state;
    (responses, calls.load(Ordering::SeqCst), state)
}

#[tokio::test]
async fn checks_following_an_action_take_a_new_observation_after_the_older_one() {
    for reason in [
        CheckTriggerReason::PostAction,
        CheckTriggerReason::TerminalCommandFinished,
        CheckTriggerReason::Refocus,
    ] {
        let (responses, calls, state) = overlap_slow_on_open_check(&[reason]).await;
        assert_eq!(calls, 2, "{reason:?}");
        assert_eq!(responses[0].outcome, Some(CheckOutcome::Pass), "{reason:?}");
        assert_eq!(state, StepState::Checked, "{reason:?}");
    }
}

#[tokio::test]
async fn joined_waiter_does_not_write_a_superseded_observation() {
    let (responses, calls, state) =
        overlap_slow_on_open_check(&[CheckTriggerReason::Explicit, CheckTriggerReason::PostAction]).await;
    assert_eq!(calls, 3);
    assert_eq!(responses[0].outcome, Some(CheckOutcome::Pass));
    assert_eq!(state, StepState::Checked);
}

#[tokio::test]
async fn queued_passive_signing_check_does_not_overwrite_submitted_facts() {
    let (_dir, db) = open_db();
    let task_id = create_human_task(&db, "Queued signing");
    let asc_step = |n: u8| {
        format!(
            "- [ ] Step {n} {{#s{n} who=person after=none}}\n\n  S{n}.\n\n  ```runbook-check\n  kind: asc_api\n  endpoint: /v1/profiles?limit={n}\n  ```\n\n"
        )
    };
    let md = format!(
        "---\nkind: runbook\n---\n{}{}{}- [ ] Export signing files {{#signing-files who=person after=none}}\n\n  Select files.\n\n  ```runbook-check\n  kind: apple_signing_files\n  team_id: 6ZYE3S7J62\n  app_id: 6ZYE3S7J62.dev.spinyfin.bossios\n  ```\n",
        asc_step(1),
        asc_step(2),
        asc_step(3),
    );
    let def = parse_runbook(&md);
    db.reconcile_runbook(&task_id, &md, None).unwrap();

    let release = Arc::new(Notify::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let client = GateAscClient::builder()
        .started(Arc::new(Notify::new()))
        .release(release.clone())
        .calls(calls.clone())
        .status(200)
        .body(json!({ "data": [] }).to_string())
        .active(Arc::new(AtomicUsize::new(0)))
        .peak(Arc::new(AtomicUsize::new(0)))
        .build();
    let runner = Arc::new(CheckRunner::new(
        db.clone(),
        CheckRunnerConfig::default(),
        Some(Arc::new(client)),
        None,
        ActiveBuildPoller::default(),
    ));
    let spawn = |step: &'static str| {
        let (runner, def, task_id) = (runner.clone(), def.clone(), task_id.clone());
        tokio::spawn(async move {
            let request = RunCheckRequest::builder()
                .work_item_id(task_id)
                .step_id(step)
                .reason(CheckTriggerReason::OnOpen)
                .build();
            runner.run_step(&def, request).await.unwrap()
        })
    };

    // Hold all three of the run's permits, then queue the passive signing check.
    let network: Vec<_> = ["s1", "s2", "s3"].into_iter().map(spawn).collect();
    while calls.load(Ordering::SeqCst) < 3 {
        tokio::task::yield_now().await;
    }
    let passive = spawn("signing-files");
    tokio::time::sleep(Duration::from_millis(20)).await;

    let now_ms = boss_engine_utils::epoch_time::now_epoch_ms() as i64;
    let submitted = runner
        .record_local_signing_check(&def, &task_id, "signing-files", valid_signing_facts(now_ms), now_ms)
        .await
        .unwrap();
    assert_eq!(submitted.outcome, Some(CheckOutcome::Pass));

    release.notify_waiters();
    for handle in network {
        handle.await.unwrap();
    }
    assert_eq!(passive.await.unwrap().outcome, Some(CheckOutcome::Pass));
    assert_eq!(step_state(&db, &task_id, "signing-files").state, StepState::Checked);
}
