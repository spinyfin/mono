//! Owner-approved re-run of one failed CI check.
//!
//! A CI-fix revision can ask the repo owner to approve re-running the check it
//! was created for (typically because the failure looks like an unrelated
//! flake). The worker has no Buildkite credentials, and the background
//! coordinator is allowed to retry only infrastructure-classified failures, so
//! the engine must carry out the approved re-run itself.
//!
//! The approval is deliberately narrow: it is bound to the revision's
//! structured CI-fix target head and to one job recorded on that head. A card
//! that cannot be resolved to exactly one such job keeps the ordinary
//! answer/restart behaviour.

use rusqlite::OptionalExtension;
use serde_json::json;

use super::*;
use boss_protocol::{OperatorAnswer, OperatorAnswerType, OperatorQuestionRecord};

/// The exact check/head an owner approved re-running, plus the audit context
/// needed to execute it through the engine's existing CI retry path.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct OwnerCiRetryPlan {
    /// Gatekeeper action row reserved in the answer transaction.
    pub action_id: String,
    pub gatekeeper_event_id: String,
    pub question_id: String,
    pub work_item_id: String,
    pub product_id: String,
    pub pr_url: String,
    pub head_sha: String,
    pub job_id: String,
    pub job_key: String,
    pub job_name: String,
    pub build_id: Option<String>,
    pub provider_url: String,
    pub verdict: String,
    pub matched_signature: Option<String>,
    pub signal_label: Option<String>,
    pub evidence: Option<String>,
    pub reason: String,
}

impl OwnerCiRetryPlan {
    /// Pending `gatekeeper_actions.detail_json` written atomically with the
    /// owner's answer, before the provider call is made.
    pub fn pending_detail(&self) -> serde_json::Value {
        json!({
            "status": "pending",
            "approved_by": "owner",
            "question_id": self.question_id,
            "pr_url": self.pr_url,
            "head_sha": self.head_sha,
            "job_key": self.job_key.trim().to_ascii_lowercase(),
            "job_name": self.job_name,
            "job_id": self.job_id,
            "build_id": self.build_id,
            "verdict": self.verdict,
            "classification_source": "stored",
            "matched_signature": self.matched_signature,
            "signal_label": self.signal_label,
            "evidence": self.evidence,
            "reason": self.reason,
        })
    }
}

#[derive(Debug, Clone)]
struct CiFixTarget {
    ci_fix_intent: bool,
    target_head_sha: Option<String>,
    target_attempt_id: Option<String>,
}

#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
struct Candidate {
    check_name: String,
    job_id: String,
    build_id: Option<String>,
    verdict: String,
    decision: String,
    matched_signature: Option<String>,
    signal_label: Option<String>,
    log_excerpt: Option<String>,
    provider_url: Option<String>,
}

fn load_ci_fix_target(conn: &Connection, work_item_id: &str) -> Result<Option<CiFixTarget>> {
    if !crate::schema_init::table_has_column(conn, "tasks", "ci_fix_target_head_sha")? {
        return Ok(None);
    }
    Ok(conn
        .query_row(
            "SELECT ci_fix_intent, NULLIF(TRIM(ci_fix_target_head_sha), ''),
                    NULLIF(TRIM(ci_fix_target_attempt_id), '')
               FROM tasks WHERE id = ?1",
            [work_item_id],
            |row| {
                Ok(CiFixTarget {
                    ci_fix_intent: row.get::<_, i64>(0)? != 0,
                    target_head_sha: row.get(1)?,
                    target_attempt_id: row.get(2)?,
                })
            },
        )
        .optional()?)
}

fn classification_candidates(conn: &Connection, work_item_id: &str, head_sha: &str) -> Result<Vec<Candidate>> {
    let mut stmt = conn.prepare(
        "SELECT check_name, job_id, build_id, verdict, decision,
                matched_signature, signal_label, log_excerpt, provider_url
           FROM ci_failure_classifications
          WHERE work_item_id = ?1 AND head_sha = ?2
          ORDER BY created_at DESC, id DESC",
    )?;
    let rows = stmt.query_map(params![work_item_id, head_sha], |row| {
        Ok(Candidate {
            check_name: row.get(0)?,
            job_id: row.get(1)?,
            build_id: row.get(2)?,
            verdict: row.get(3)?,
            decision: row.get(4)?,
            matched_signature: row.get(5)?,
            signal_label: row.get(6)?,
            log_excerpt: row.get(7)?,
            provider_url: row.get(8)?,
        })
    })?;
    collect_rows(rows)
}

fn failed_check_matches(candidate: &Candidate, failed_checks: &[serde_json::Value]) -> bool {
    failed_checks.is_empty()
        || failed_checks.iter().any(|failure| {
            failure.get("provider_job_id").and_then(serde_json::Value::as_str) == Some(candidate.job_id.as_str())
                || failure.get("name").and_then(serde_json::Value::as_str) == Some(candidate.check_name.as_str())
        })
}

fn failed_check_field<'a>(failed_checks: &'a [serde_json::Value], candidate: &Candidate, key: &str) -> Option<&'a str> {
    failed_checks
        .iter()
        .find(|failure| {
            failure.get("provider_job_id").and_then(serde_json::Value::as_str) == Some(candidate.job_id.as_str())
                || failure.get("name").and_then(serde_json::Value::as_str) == Some(candidate.check_name.as_str())
        })
        .and_then(|failure| failure.get(key).and_then(serde_json::Value::as_str))
        .filter(|value| !value.trim().is_empty())
}

fn actionable(candidate: &Candidate) -> bool {
    candidate.verdict != "infra"
        && !candidate.job_id.trim().is_empty()
        && !candidate.job_id.contains(':')
        && !matches!(candidate.decision.as_str(), "attempt_refunded" | "attempt_not_refunded")
}

/// Resolve the one failed check the owner's Yes approves re-running.
///
/// Returns `None` for ordinary yes/no cards, cards without CI-fix target
/// metadata, and ambiguous multi-check approvals. Callers then keep the
/// existing answer/restart behaviour.
pub(crate) fn plan_in_tx(
    tx: &rusqlite::Transaction<'_>,
    task: &Task,
    question: &OperatorQuestionRecord,
    answer: &OperatorAnswer,
) -> Result<Option<OwnerCiRetryPlan>> {
    if !matches!(answer, OperatorAnswer::YesNo { value: true })
        || question.question.answer_type != OperatorAnswerType::YesNo
    {
        return Ok(None);
    }
    let Some(event_id) = question
        .gatekeeper_event_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    else {
        return Ok(None);
    };
    let Some(target) = load_ci_fix_target(tx, &task.id)? else {
        return Ok(None);
    };
    if !target.ci_fix_intent {
        return Ok(None);
    }
    let (Some(head_sha), Some(attempt_id)) = (target.target_head_sha, target.target_attempt_id) else {
        return Ok(None);
    };
    let Some(attempt) = query_ci_remediation(tx, &attempt_id)? else {
        return Ok(None);
    };
    let failed_checks: Vec<serde_json::Value> = serde_json::from_str(&attempt.failed_checks).unwrap_or_default();
    let root_id = crate::chain_helpers::chain_root(tx, &task.id)?;
    let root = query_task(tx, &root_id)?.context("CI-fix chain root missing")?;
    let pr_url = root
        .pr_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            let url = attempt.pr_url.trim();
            (!url.is_empty()).then(|| url.to_owned())
        });
    let Some(pr_url) = pr_url else {
        return Ok(None);
    };
    let pr_url = boss_github::pr_url::canonical_pr_url(&pr_url).unwrap_or(pr_url);

    let mut candidates: Vec<Candidate> = classification_candidates(tx, &root_id, &head_sha)?;
    if root_id != task.id {
        candidates.extend(classification_candidates(tx, &task.id, &head_sha)?);
    }
    candidates.retain(actionable);
    candidates.retain(|candidate| failed_check_matches(candidate, &failed_checks));
    let mut by_job: Vec<Candidate> = Vec::new();
    for candidate in candidates {
        if let Some(existing) = by_job.iter_mut().find(|seen| seen.job_id == candidate.job_id) {
            if existing.provider_url.is_none() {
                existing.provider_url = candidate.provider_url;
            }
            if existing.build_id.is_none() {
                existing.build_id = candidate.build_id;
            }
            continue;
        }
        by_job.push(candidate);
    }

    let candidate = match by_job.len() {
        0 => return Ok(None),
        1 => by_job.remove(0),
        _ => {
            let visible = format!("{}\n{}", question.question.text, question.question.explanation);
            let mut mentioned = by_job.iter().filter(|candidate| {
                visible.contains(&candidate.job_id)
                    || visible.contains(&candidate.check_name)
                    || candidate
                        .check_name
                        .rsplit_once('/')
                        .is_some_and(|(_, suffix)| visible.contains(suffix))
            });
            match (mentioned.next(), mentioned.next()) {
                (Some(candidate), None) => candidate.clone(),
                _ => return Ok(None),
            }
        }
    };

    let job_key = failed_check_field(&failed_checks, &candidate, "job_key")
        .unwrap_or(&candidate.check_name)
        .to_owned();
    let provider_url = candidate
        .provider_url
        .clone()
        .or_else(|| failed_check_field(&failed_checks, &candidate, "target_url").map(str::to_owned))
        .map(|url| url.trim().to_owned())
        .filter(|url| !url.is_empty());
    let Some(provider_url) = provider_url else {
        return Ok(None);
    };
    let evidence = candidate.log_excerpt.clone().or_else(|| candidate.signal_label.clone());
    let reason = format!(
        "Repo owner approved re-running `{}` on `{}` at head `{}` (card `{}`).",
        candidate.check_name, pr_url, head_sha, question.question.id
    );
    Ok(Some(OwnerCiRetryPlan {
        action_id: String::new(),
        gatekeeper_event_id: event_id.to_owned(),
        question_id: question.question.id.clone(),
        work_item_id: task.id.clone(),
        product_id: task.product_id.clone(),
        pr_url,
        head_sha,
        job_id: candidate.job_id,
        job_key,
        job_name: candidate.check_name,
        build_id: candidate.build_id,
        provider_url,
        verdict: candidate.verdict,
        matched_signature: candidate.matched_signature,
        signal_label: candidate.signal_label,
        evidence,
        reason,
    }))
}

impl WorkDb {
    /// Return the PR to review after the owner-approved re-run succeeds. Reuses
    /// the same gatekeeper CI-retry completion path as a coordinator retry so
    /// the revision, its chain root, blocked signals and board projections all
    /// settle identically.
    pub fn finish_owner_ci_retry(&self, plan: &OwnerCiRetryPlan) -> Result<()> {
        let event = self
            .get_gatekeeper_event(&plan.gatekeeper_event_id)?
            .context("owner CI retry gatekeeper event missing")?;
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut pending = crate::event_publish::PendingEvents::new();
        crate::gatekeeper_resolution::finish_ci_retry_gate(&tx, &mut pending, &event, &now_string())?;
        crate::event_publish::commit_and_publish(tx, pending, self.event_bus())?;
        Ok(())
    }

    /// Record a failed owner-approved re-run without dispatching a worker.
    /// The card remains answered, the action records the provider error, and
    /// the revision stays blocked with the failure visible to the owner.
    pub fn fail_owner_ci_retry(&self, plan: &OwnerCiRetryPlan, error: &str) -> Result<()> {
        let completion =
            self.complete_gatekeeper_ci_retry(&plan.action_id, json!({"status": "failed", "error": error}));
        let conn = self.connect()?;
        conn.execute(
            "UPDATE tasks
                SET blocked_detail = ?2, updated_at = ?3
              WHERE id = ?1 AND status = 'blocked'",
            params![plan.work_item_id, error, now_string()],
        )?;
        completion?;
        Ok(())
    }
}
