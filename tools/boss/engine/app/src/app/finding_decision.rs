//! Background prose generation, separate from question answer effects and DB locks.
use super::*;

pub(super) fn spawn(state: Arc<ServerState>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(5));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut discover = true;
        loop {
            interval.tick().await;
            // Scan for pre-upgrade questions once; later passes only read queued rows.
            if let Err(err) = prepare(&state, discover).await {
                tracing::warn!(%err, "finding decision preparation failed; retrying next pass");
            } else {
                discover = false;
            }
        }
    })
}

pub(super) async fn prepare(state: &ServerState, discover: bool) -> anyhow::Result<()> {
    let deadline = std::time::Duration::from_secs(boss_work_db::finding_decision::EXPLAIN_DEADLINE_SECS as u64);
    let queue = if discover {
        state.work_db.prepare_finding_decisions()?
    } else {
        state.work_db.prepare_queued_finding_decisions()?
    };
    for mut pending in queue {
        let result = tokio::time::timeout(deadline, explain(state, &mut pending)).await;
        let question = match result {
            Ok(Ok(question)) => question,
            Ok(Err(err)) => {
                tracing::warn!(question_id = %pending.question_id, %err, "finding decision: falling back to original wording after explanation failure");
                pending.original.clone()
            }
            Err(_) => {
                tracing::warn!(question_id = %pending.question_id, "finding decision: falling back to original wording after explanation deadline");
                pending.original.clone()
            }
        };
        if state.work_db.finish_finding_decision(&pending, &question)? {
            publish_work_invalidation(
                state,
                "",
                "",
                vec![work_product_topic(&pending.product_id)],
                "finding_decision_explained",
                Some(pending.product_id),
                vec![pending.work_item_id],
            )
            .await;
        }
    }
    Ok(())
}

async fn explain(
    state: &ServerState,
    pending: &mut boss_work_db::finding_decision::PendingDecision,
) -> anyhow::Result<boss_protocol::OperatorQuestion> {
    fill_pr_snapshot(pending).await;
    boss_finding_decision::explain(state.utility_model.as_ref(), &pending.original, &pending.context).await
}

async fn fill_pr_snapshot(pending: &mut boss_work_db::finding_decision::PendingDecision) {
    if !pending.context["pr_title"].is_null() && !pending.context["pr_description"].is_null() {
        return;
    }
    let Some(url) = pending.context["pr_url"]
        .as_str()
        .filter(|url| !url.is_empty())
        .map(str::to_owned)
    else {
        tracing::warn!(
            question_id = %pending.question_id,
            "finding decision: PR snapshot unavailable; explaining with available context"
        );
        return;
    };
    match tokio::time::timeout(
        std::time::Duration::from_secs(30),
        boss_github::pr_files::fetch_pr_view_json(&url, "title,body"),
    )
    .await
    {
        Ok(Ok(metadata)) if metadata["title"].is_string() && metadata["body"].is_string() => {
            pending.context["pr_title"] = metadata["title"].clone();
            pending.context["pr_description"] = metadata["body"].clone();
        }
        Ok(Ok(_)) => tracing::warn!(
            question_id = %pending.question_id,
            "finding decision: PR metadata incomplete; explaining with available context"
        ),
        Ok(Err(err)) => tracing::warn!(
            question_id = %pending.question_id,
            %err,
            "finding decision: PR metadata fetch failed; explaining with available context"
        ),
        Err(_) => tracing::warn!(
            question_id = %pending.question_id,
            "finding decision: PR metadata fetch timed out; explaining with available context"
        ),
    }
}
