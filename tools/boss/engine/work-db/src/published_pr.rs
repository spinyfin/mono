//! Bind publication evidence without completing the worker or starting review.
use super::*;
use crate::gatekeeper_guard::{GatekeeperBinding, scoped_task};
use rusqlite::Transaction;

/// Live GitHub evidence, constructed by the engine rather than an RPC caller.
pub struct VerifiedPublishedPr {
    task_id: String,
    pr_url: String,
    head: String,
    exact_boss_branch: bool,
}

fn validate_owner(conn: &Connection, proof: &VerifiedPublishedPr) -> Result<Task> {
    let task = query_task(conn, &proof.task_id)?.context("PR owner is unavailable")?;
    anyhow::ensure!(
        task.deleted_at.is_none() && task.kind != TaskKind::Revision,
        "PR owner must be a live primary work item"
    );
    let product = query_product(conn, &task.product_id)?.context("Product is unavailable")?;
    let repo = task
        .repo_remote_url
        .as_deref()
        .or(product.repo_remote_url.as_deref())
        .context("Work item has no repository")?;
    boss_github::pr_url::validate_pr_url(&proof.pr_url, repo).map_err(anyhow::Error::msg)?;
    if proof.exact_boss_branch {
        let id = proof
            .head
            .strip_prefix("boss/exec_")
            .map(|suffix| format!("exec_{suffix}"))
            .context("PR head must be boss/<execution id>")?;
        let execution = query_execution(conn, &id)?.context("PR head does not name a recorded execution")?;
        anyhow::ensure!(
            execution.work_item_id == task.id,
            "PR execution belongs to another work item"
        );
        boss_github::pr_url::validate_pr_url(&proof.pr_url, &execution.repo_remote_url).map_err(anyhow::Error::msg)?;
    }
    let branches = crate::pr_binding::query_primary_execution_branches(conn, &task.id)?;
    anyhow::ensure!(
        boss_engine_storage_values::branch_identity::head_identifies_any_branch(&proof.head, &branches),
        "PR head is not an implementation branch owned by this work item"
    );
    anyhow::ensure!(
        task.pr_url
            .as_deref()
            .filter(|url| !url.is_empty())
            .is_none_or(|url| boss_github::pr_url::same_pr(url, &proof.pr_url)),
        "Work item is already bound to a different PR"
    );
    anyhow::ensure!(
        crate::pr_binding::query_other_work_item_bound_to_pr(conn, &proof.pr_url, &task.id)?.is_none(),
        "PR is already bound to another work item"
    );
    Ok(task)
}

fn bind_in_tx(
    tx: &Transaction<'_>,
    pending: &mut PendingEvents,
    proof: &VerifiedPublishedPr,
    execution_id: Option<&str>,
) -> Result<WorkItem> {
    validate_owner(tx, proof)?;
    tx.execute(
        "UPDATE tasks SET pr_url = ?2, updated_at = ?3 WHERE id = ?1 AND (pr_url IS NULL OR pr_url = '')",
        params![proof.task_id, proof.pr_url, now_string()],
    )?;
    if let Some(exec_id) = execution_id {
        tx.execute(
            "UPDATE work_executions SET pr_url = ?2 \
             WHERE id = ?1 AND work_item_id = ?3 AND (pr_url IS NULL OR pr_url = '')",
            params![exec_id, proof.pr_url, proof.task_id],
        )?;
    }
    crate::board_notifications::stage_task_board_change(pending, tx, &proof.task_id)?;
    Ok(task_to_item(
        query_task(tx, &proof.task_id)?.context("PR owner disappeared")?,
    ))
}

impl WorkDb {
    /// Network reads run outside the DB lock. Recheck ownership in the write
    /// transaction so a concurrent owner edit cannot be overwritten.
    pub async fn verify_published_pr(
        &self,
        task_id: &str,
        pr_url: &str,
        exact_boss_branch: bool,
        checker: Arc<dyn PrStateChecker>,
    ) -> Result<VerifiedPublishedPr> {
        let url = boss_github::pr_url::canonical_pr_url(pr_url).context("Invalid GitHub PR URL")?;
        let query_url = url.clone();
        let inspect_checker = checker.clone();
        let inspect = tokio::time::timeout(
            PR_QUERY_TIMEOUT,
            tokio::task::spawn_blocking(move || inspect_checker.inspect(&query_url)),
        )
        .await
        .context("PR inspection timed out")???;
        anyhow::ensure!(inspect.open_state == PrOpenState::Open, "Only an open PR may be bound");
        let proof = VerifiedPublishedPr {
            task_id: task_id.to_owned(),
            pr_url: url,
            head: inspect
                .head_ref_name
                .context("GitHub did not return a PR head branch")?,
            exact_boss_branch,
        };
        validate_owner(&*self.connect()?, &proof)?;
        if let PrBaseVerdict::Refused(reason) = bounded_base_verdict(checker, &proof.pr_url, PR_QUERY_TIMEOUT).await? {
            bail!("PR base refused: {reason}");
        }
        Ok(proof)
    }

    pub fn bind_published_pr(&self, proof: &VerifiedPublishedPr) -> Result<WorkItem> {
        self.bind_published_pr_inner(proof, None)
    }

    pub fn bind_published_pr_for_execution(&self, proof: &VerifiedPublishedPr, execution_id: &str) -> Result<WorkItem> {
        self.bind_published_pr_inner(proof, Some(execution_id))
    }

    fn bind_published_pr_inner(&self, proof: &VerifiedPublishedPr, execution_id: Option<&str>) -> Result<WorkItem> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut pending = PendingEvents::new();
        let item = bind_in_tx(&tx, &mut pending, proof, execution_id)?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(item)
    }

    /// Recovery retains the active-event fence and audit transaction. A
    /// generic UpdateWorkItem never gains permission to write PR ownership.
    pub fn bind_gatekeeper_pr(&self, binding: &GatekeeperBinding, proof: &VerifiedPublishedPr) -> Result<WorkItem> {
        anyhow::ensure!(proof.exact_boss_branch, "Recovery requires an exact execution branch");
        self.gatekeeper_transaction(binding, |tx, pending, event| {
            anyhow::ensure!(
                !event.trigger_kind.is_ci_judgement(),
                "CI judgement events cannot bind PRs"
            );
            scoped_task(tx, event, &proof.task_id)?;
            let item = bind_in_tx(tx, pending, proof, None)?;
            Ok((
                item,
                boss_protocol::GatekeeperActionKind::BindPr,
                proof.task_id.clone(),
                serde_json::json!({"pr_url": proof.pr_url, "head_branch": proof.head}),
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{create_ready_chore_execution, create_test_chore, create_test_product, open_db};

    const URL: &str = "https://github.com/spinyfin/mono/pull/42";

    #[tokio::test]
    async fn recovery_requires_an_open_pr_on_the_items_exact_execution_branch() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let task = create_test_chore(&db, &product.id, "Remediation");
        let execution = create_ready_chore_execution(&db, &task.id);
        let other = create_test_chore(&db, &product.id, "Other work");
        let other_execution = create_ready_chore_execution(&db, &other.id);
        let own_head = format!("boss/{}", execution.id);
        for (url, head, state, error) in [
            (
                URL,
                format!("boss/{}", other_execution.id),
                PrOpenState::Open,
                "another work item",
            ),
            (
                URL,
                "feature/remediation".into(),
                PrOpenState::Open,
                "boss/<execution id>",
            ),
            (
                URL,
                format!("other/{}", execution.id),
                PrOpenState::Open,
                "boss/<execution id>",
            ),
            (URL, own_head.clone(), PrOpenState::ClosedUnmerged, "open PR"),
            (URL, own_head.clone(), PrOpenState::Merged, "open PR"),
            (
                "https://github.com/other/repo/pull/42",
                own_head.clone(),
                PrOpenState::Open,
                "repo",
            ),
        ] {
            let checker = Arc::new(FakePrStateChecker::always(state).with_head_ref_name(head));
            let result = db.verify_published_pr(&task.id, url, true, checker).await;
            assert!(result.is_err());
            assert!(result.err().unwrap().to_string().contains(error), "expected {error}");
            assert!(
                query_task(&db.connect().unwrap(), &task.id)
                    .unwrap()
                    .unwrap()
                    .pr_url
                    .is_none()
            );
        }
        let checker = Arc::new(FakePrStateChecker::always(PrOpenState::Open).with_head_ref_name(own_head));
        let proof = db.verify_published_pr(&task.id, URL, true, checker).await.unwrap();
        // A real blocked event supplies the transaction's scope and session fence.
        db.submit_worker_proposal_with_apply_flags(
            SubmitWorkerProposalInput {
                execution_id: &execution.id,
                work_item_id: &task.id,
                kind: boss_protocol::ProposalKind::Blocked,
                payload_json: r#"{"reason":"Published PR needs binding"}"#,
                idempotency_key: "missing-link",
            },
            ProposalApplyFlags {
                background_coordinator: true,
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
        let event = db.list_gatekeeper_events_for_item(&task.id).unwrap().remove(0);
        db.mark_gatekeeper_event_evaluating(&event.id, Some("coordinator"))
            .unwrap()
            .unwrap();
        let binding = GatekeeperBinding {
            event_id: event.id,
            spawn_token: "coordinator".into(),
        };
        db.bind_gatekeeper_pr(&binding, &proof).unwrap();
        assert_eq!(
            query_task(&db.connect().unwrap(), &task.id)
                .unwrap()
                .unwrap()
                .pr_url
                .as_deref(),
            Some(URL)
        );
        let detail = db.gatekeeper_event_detail(&binding.event_id).unwrap();
        assert!(
            detail
                .actions
                .iter()
                .any(|a| a.action_kind == boss_protocol::GatekeeperActionKind::BindPr)
        );
        let wrong_binding = GatekeeperBinding {
            spawn_token: "retired".into(),
            ..binding
        };
        assert!(db.bind_gatekeeper_pr(&wrong_binding, &proof).is_err());
    }

    #[tokio::test]
    async fn publication_preserves_a_concurrent_owner_binding() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let task = create_test_chore(&db, &product.id, "Remediation");
        let execution = create_ready_chore_execution(&db, &task.id);
        let checker = Arc::new(
            FakePrStateChecker::always(PrOpenState::Open).with_head_ref_name(format!("boss/{}", execution.id)),
        );
        let proof = db.verify_published_pr(&task.id, URL, true, checker).await.unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_url = 'https://github.com/spinyfin/mono/pull/99' WHERE id = ?1",
                [&task.id],
            )
            .unwrap();
        assert!(db.bind_published_pr(&proof).is_err());
        assert_eq!(
            query_task(&db.connect().unwrap(), &task.id)
                .unwrap()
                .unwrap()
                .pr_url
                .as_deref(),
            Some("https://github.com/spinyfin/mono/pull/99")
        );
    }

    #[tokio::test]
    async fn bind_published_pr_for_execution_records_execution_pr_url() {
        let (_dir, db) = open_db();
        let product = create_test_product(&db);
        let task = create_test_chore(&db, &product.id, "Publication");
        let execution = create_ready_chore_execution(&db, &task.id);
        let checker = Arc::new(
            FakePrStateChecker::always(PrOpenState::Open).with_head_ref_name(format!("boss/{}", execution.id)),
        );
        let proof = db.verify_published_pr(&task.id, URL, true, checker).await.unwrap();
        db.bind_published_pr_for_execution(&proof, &execution.id).unwrap();
        assert_eq!(db.get_execution(&execution.id).unwrap().pr_url.as_deref(), Some(URL));
    }
}
