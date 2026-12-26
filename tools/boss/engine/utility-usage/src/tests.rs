//! A response served to a metered call, through the real transport, lands in
//! the ledger the cost reports read.

use std::sync::Arc;
use std::time::Duration;

use boss_engine_utility_model::{
    AnthropicUtilityModel, PREVIOUS_HAIKU_MODEL, PREVIOUS_SONNET_MODEL, UtilityAttribution, UtilityModel,
    UtilityModelFamily, UtilityTask,
};
use boss_feature_flags::{
    FeatureFlagsStore, UTILITY_CALL_USAGE_RECORDING_FLAG, UTILITY_HAIKU_5_5_FLAG, UTILITY_SONNET_5_6_FLAG,
};
use boss_protocol::{CreateChoreInput, CreateProductInput};
use boss_work_db::WorkDb;
use boss_work_db_fixtures::WorkDbFixtures;
use tempfile::TempDir;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::{ReportedUsage, metered, record_propose_agent_usage};

struct Fixture {
    _dir: TempDir,
    db: Arc<WorkDb>,
    flags: Arc<FeatureFlagsStore>,
    utility: Arc<dyn UtilityModel>,
    server: MockServer,
}

async fn fixture() -> Fixture {
    let dir = TempDir::new().unwrap();
    let db = Arc::new(WorkDb::open(dir.path().join("state.db")).unwrap());
    let flags = Arc::new(FeatureFlagsStore::new(dir.path().join("flags.toml")));
    flags.load().unwrap();
    let server = MockServer::start().await;
    let provider = AnthropicUtilityModel::from_lookup(Some("test-key".to_owned()), |_| None)
        .with_endpoint(format!("{}/v1/messages", server.uri()));
    let utility = metered(Arc::new(provider), db.clone(), flags.clone());
    Fixture {
        _dir: dir,
        db,
        flags,
        utility,
        server,
    }
}

impl Fixture {
    /// One call whose response the provider identifies as `response_id`.
    async fn call(&self, response_id: &str, attribution: UtilityAttribution) {
        self.server.reset().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": response_id,
                "model": "claude-test",
                "content": [{"type": "text", "text": "ok"}],
                "usage": {
                    "input_tokens": 100,
                    "output_tokens": 20,
                    "cache_read_input_tokens": 1000,
                    "cache_creation_input_tokens": 300,
                },
            })))
            .mount(&self.server)
            .await;
        let call = self.utility.resolve(UtilityTask::ReviewGuide).unwrap();
        boss_claude_client::send_messages_raw(
            &call.api_key,
            &serde_json::json!({"model": call.model}),
            &call.config(Duration::from_secs(30), attribution),
        )
        .await
        .unwrap();
    }

    /// How many calls the window report would count.
    fn recorded(&self) -> usize {
        self.db.cost_records_for_window(0, i64::MAX).unwrap().len()
    }

    /// The rows counted toward `task_id`.
    fn task_records(&self, task_id: &str) -> usize {
        let (records, _) = self.db.cost_records_for_work_item_with_revisions(task_id).unwrap();
        records.len()
    }

    fn chore(&self, pr_url: Option<&str>) -> String {
        let product = self
            .db
            .create_product(
                CreateProductInput::builder()
                    .name("product")
                    .repo_remote_url("https://github.com/org/repo")
                    .build(),
            )
            .unwrap();
        let chore = self
            .db
            .fixture_chore(CreateChoreInput::builder().product_id(product.id).name("chore").build())
            .unwrap();
        if let Some(pr_url) = pr_url {
            assert!(self.db.reconciler_attach_pr_url(&chore.id, pr_url).unwrap());
        }
        chore.id
    }
}

#[tokio::test]
async fn a_served_call_is_recorded_once_with_its_usage_and_task() {
    let fixture = fixture().await;
    let task = fixture.chore(None);

    fixture.call("msg_1", UtilityAttribution::for_task(&task)).await;
    // The same response seen again is the same spend.
    fixture.call("msg_1", UtilityAttribution::for_task(&task)).await;

    let records = fixture.db.cost_records_for_window(0, i64::MAX).unwrap();
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert_eq!(record.execution_kind, "utility:review_guide");
    assert_eq!(record.input_tokens, Some(100));
    assert_eq!(record.output_tokens, Some(20));
    assert_eq!(record.cache_read_tokens, Some(1_000));
    assert_eq!(record.cache_creation_tokens, Some(300));
    assert_eq!(fixture.task_records(&task), 1);
}

#[tokio::test]
async fn a_call_that_names_only_a_pr_counts_toward_the_task_owning_it() {
    let fixture = fixture().await;
    let pr_url = "https://github.com/org/repo/pull/7";
    let task = fixture.chore(Some(pr_url));

    fixture.call("msg_1", UtilityAttribution::for_pr(pr_url)).await;

    assert_eq!(fixture.task_records(&task), 1);
}

#[tokio::test]
async fn turning_the_flag_off_stops_recording_without_a_restart() {
    let fixture = fixture().await;
    fixture.call("msg_1", UtilityAttribution::unattributed()).await;

    fixture.flags.set(UTILITY_CALL_USAGE_RECORDING_FLAG, false).unwrap();
    fixture.call("msg_2", UtilityAttribution::unattributed()).await;
    assert_eq!(fixture.recorded(), 1);

    fixture.flags.set(UTILITY_CALL_USAGE_RECORDING_FLAG, true).unwrap();
    fixture.call("msg_3", UtilityAttribution::unattributed()).await;
    assert_eq!(fixture.recorded(), 2);
}

#[test]
fn dropping_the_database_does_not_keep_it_alive_through_the_metered_wrapper() {
    let dir = TempDir::new().unwrap();
    let db = Arc::new(WorkDb::open(dir.path().join("state.db")).unwrap());
    let flags = Arc::new(FeatureFlagsStore::new(dir.path().join("flags.toml")));
    flags.load().unwrap();
    let provider = AnthropicUtilityModel::from_lookup(Some("test-key".to_owned()), |_| None);
    let utility = metered(Arc::new(provider), db.clone(), flags);
    let weak = Arc::downgrade(&db);
    drop(db);
    assert_eq!(weak.strong_count(), 0);
    let _held = utility;
}

#[tokio::test]
async fn the_haiku_flag_moves_an_already_built_provider() {
    let fixture = fixture().await;
    let model = || fixture.utility.resolve(UtilityTask::LiveStatus).unwrap().model;
    assert_eq!(model(), UtilityTask::LiveStatus.default_model());

    fixture.flags.set(UTILITY_HAIKU_5_5_FLAG, false).unwrap();
    assert_eq!(model(), PREVIOUS_HAIKU_MODEL);

    fixture.flags.set(UTILITY_HAIKU_5_5_FLAG, true).unwrap();
    assert_eq!(model(), UtilityTask::LiveStatus.default_model());
}

#[tokio::test]
async fn the_sonnet_flag_moves_only_pane_summary_on_an_already_built_provider() {
    let fixture = fixture().await;
    let model = |task| fixture.utility.resolve(task).unwrap().model;
    let current_sonnet = UtilityModelFamily::Sonnet.current_model();
    assert_eq!(model(UtilityTask::PaneSummary), current_sonnet);
    assert_eq!(model(UtilityTask::ReviewGuide), current_sonnet);

    fixture.flags.set(UTILITY_SONNET_5_6_FLAG, false).unwrap();
    assert_eq!(model(UtilityTask::PaneSummary), PREVIOUS_SONNET_MODEL);
    assert_eq!(
        model(UtilityTask::ReviewGuide),
        current_sonnet,
        "utility_sonnet_5_6 must not move ReviewGuide"
    );

    fixture.flags.set(UTILITY_SONNET_5_6_FLAG, true).unwrap();
    assert_eq!(model(UtilityTask::PaneSummary), current_sonnet);
}

fn propose_usage(response_id: Option<&str>, model: Option<&str>) -> ReportedUsage {
    ReportedUsage {
        response_id: response_id.map(str::to_owned),
        model: model.map(str::to_owned),
        input_tokens: Some(10),
        output_tokens: Some(20),
        cache_read_tokens: Some(30),
        cache_creation_tokens: Some(70),
        cache_creation_5m_tokens: Some(30),
        cache_creation_1h_tokens: Some(40),
    }
}

impl Fixture {
    fn record_propose(&self, owner_task_id: Option<&str>, calls: &[ReportedUsage]) {
        record_propose_agent_usage(
            &self.db,
            &self.flags,
            UtilityTask::FindingDecision,
            owner_task_id,
            calls,
        );
    }
}

#[tokio::test]
async fn propose_agent_usage_follows_the_recording_flag() {
    let fixture = fixture().await;
    let calls = [propose_usage(Some("msg_1"), Some("claude-test"))];

    fixture.flags.set(UTILITY_CALL_USAGE_RECORDING_FLAG, false).unwrap();
    fixture.record_propose(None, &calls);
    assert_eq!(fixture.recorded(), 0);

    fixture.flags.set(UTILITY_CALL_USAGE_RECORDING_FLAG, true).unwrap();
    fixture.record_propose(None, &calls);
    assert_eq!(fixture.recorded(), 1);
}

#[tokio::test]
async fn propose_agent_calls_without_a_response_id_or_model_are_skipped() {
    let fixture = fixture().await;

    fixture.record_propose(
        None,
        &[
            propose_usage(None, Some("claude-test")),
            propose_usage(Some(""), Some("claude-test")),
            propose_usage(Some("msg_no_model"), None),
            propose_usage(Some("msg_empty_model"), Some("")),
            propose_usage(Some("msg_ok"), Some("claude-test")),
        ],
    );

    assert_eq!(fixture.recorded(), 1);
}

#[tokio::test]
async fn propose_agent_usage_counts_toward_the_owner_with_its_cache_split() {
    let fixture = fixture().await;
    let task = fixture.chore(None);

    fixture.record_propose(Some(&task), &[propose_usage(Some("msg_1"), Some("claude-test"))]);

    assert_eq!(fixture.task_records(&task), 1);
    let records = fixture.db.cost_records_for_window(0, i64::MAX).unwrap();
    assert_eq!(records[0].execution_kind, "utility:finding_decision");
    assert_eq!(records[0].cache_creation_tokens, Some(70));
    assert_eq!(records[0].cache_creation_5m_tokens, Some(30));
    assert_eq!(records[0].cache_creation_1h_tokens, Some(40));
}
