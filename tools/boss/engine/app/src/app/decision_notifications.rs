//! Compact global decision feed. Reuses the work mutation publishers so
//! every question producer and every withdrawal path share the same channel.
use super::*;
use boss_engine_storage_values::progression::{DEFAULT_REMIND_AFTER_SECS, METADATA_KEY_REMIND_AFTER_SECS};
use boss_protocol::OperatorDecisionNotification;

pub(super) use boss_rpc_session_queue::session_queue::DECISION_TOPIC as TOPIC;

fn snapshot(db: &WorkDb) -> anyhow::Result<Vec<OperatorDecisionNotification>> {
    let remind_after_secs =
        db.progression_limit(METADATA_KEY_REMIND_AFTER_SECS, u64::from(DEFAULT_REMIND_AFTER_SECS))?;
    let conn = db.connect()?;
    let mut stmt = conn.prepare(
        "SELECT q.id, json_extract(q.question_json, '$.text'), t.id, t.product_id,
                CASE WHEN t.short_id IS NULL THEN t.name
                     ELSE '#' || t.short_id || ': ' || t.name END
         FROM operator_questions q JOIN tasks t ON t.id = q.work_item_id
         WHERE q.status = 'open' AND t.deleted_at IS NULL
           AND (
             (t.status = 'blocked' AND t.blocked_reason = 'awaiting_operator_answer')
             OR COALESCE(q.question_kind, 'worker') IN ('candidate_review', 'origin_gap', 'design')
           )
         ORDER BY q.id",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(OperatorDecisionNotification {
            remind_after_secs: Some(remind_after_secs),
            question_id: row.get(0)?,
            text: row.get(1)?,
            work_item_id: row.get(2)?,
            product_id: row.get(3)?,
            label: row.get(4)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

#[tokio::test]
async fn in_review_design_card_is_in_decision_snapshot() {
    use boss_work_db::WorkDbTestCreators;

    let (state, _dir) = crate::app::tests::test_server_state();
    let db = &state.work_db;
    let product = db
        .create_product(
            boss_protocol::CreateProductInput::builder()
                .name("Decisions")
                .repo_remote_url("https://github.com/spinyfin/mono")
                .build(),
        )
        .unwrap();
    let project = db
        .create_project(
            boss_protocol::CreateProjectInput::builder()
                .product_id(&product.id)
                .name("Design")
                .build(),
        )
        .unwrap();
    let design = db
        .list_tasks(&product.id, Some(&project.id), None, false)
        .unwrap()
        .into_iter()
        .find(|task| task.kind == boss_protocol::TaskKind::Design)
        .unwrap();
    db.update_work_item(
        &design.id,
        boss_protocol::WorkItemPatch {
            status: Some("in_review".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let execution = db
        .create_execution(
            boss_protocol::CreateExecutionInput::builder()
                .work_item_id(&design.id)
                .kind(boss_protocol::ExecutionKind::ProjectDesign)
                .status(boss_protocol::ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    let payload = boss_protocol::DesignQuestionProposalPayload {
        question_type: "yes_no".into(),
        prompt: "Use a flag?".into(),
        heading: "rollout".into(),
        recommendation: "Yes.".into(),
        choices: vec![],
    };
    db.submit_worker_proposal(boss_work_db::SubmitWorkerProposalInput {
        execution_id: &execution.id,
        work_item_id: &design.id,
        kind: boss_protocol::ProposalKind::DesignQuestion,
        payload_json: &serde_json::to_string(&payload).unwrap(),
        idempotency_key: "decision",
    })
    .unwrap()
    .unwrap();
    let notifications = snapshot(db).unwrap();
    assert!(
        notifications
            .iter()
            .any(|notification| notification.work_item_id == design.id && notification.text == "Use a flag?")
    );
}

/// The database-backed publisher belongs to app, above the queue owner.
pub(super) trait DecisionNotifications {
    fn refresh_decisions(&self, db: &WorkDb, force: bool) -> impl Future<Output = ()> + Send;
}

impl DecisionNotifications for TopicBroker {
    async fn refresh_decisions(&self, db: &WorkDb, force: bool) {
        // Serialize reads with publication: an older snapshot must never land
        // after a newer one and resurrect a closed question's reminder.
        let mut previous = self.decision_snapshot.lock().await;
        if !self.inner.lock().await.sessions_by_topic.contains_key(TOPIC) {
            return;
        }
        let questions = match snapshot(db) {
            Ok(questions) => questions,
            Err(err) => {
                tracing::error!(?err, "failed to refresh decision notifications");
                return;
            }
        };
        if !force && previous.as_ref() == Some(&questions) {
            return;
        }
        *previous = Some(questions.clone());
        self.publish(
            TOPIC,
            FrontendEventEnvelope::push(FrontendEvent::OperatorDecisionSnapshot { questions }),
        )
        .await;
    }
}
