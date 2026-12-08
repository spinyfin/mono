//! Payload validation for the mediated worker→engine proposal API.
//!
//! Sits between the `SubmitProposal` RPC and the `worker_proposals` ingress
//! ledger. Every check here is pure: nothing is read from or written to the
//! database, and nothing here consults the caller's identity. The engine
//! handler layers attribution and rate caps on top.
//!
//! ## Why field-level errors, and why a hand-rolled reader
//!
//! The design's central claim is that a malformed submission must produce an
//! *immediate, typed, actionable* error the worker can fix mid-run — the one
//! property the marker/parse-at-a-distance seams structurally cannot offer
//! (design §"Failure semantics"). Plain `serde_json::from_value` into the
//! payload structs would validate the same shapes, but it fails on the first
//! problem with a positional message (`missing field `reason` at line 1
//! column 34`) rather than a per-field list, and it silently *ignores*
//! unknown keys — so `--resaon` typo'd into the payload would submit a row
//! with an empty reason instead of telling the worker what it got wrong.
//!
//! So the readers below accumulate one [`ProposalFieldError`] per offending
//! key, report unknown keys explicitly, and only then re-serialise through
//! the protocol payload structs — which is what makes the stored
//! `payload_json` canonical (trimmed values, absent optionals omitted, keys
//! in struct order) and therefore a stable basis for the content-hash
//! idempotency key.
//!
//! Design: `tools/boss/docs/designs/worker-proposal-api-replace-fragile-worker-to-engine-seams.md`
//! §"CLI surface" (validation + idempotency) and §"Transport and authn"
//! (rate limits).

pub mod human_setup;

use std::collections::BTreeSet;
use std::str::FromStr;

pub use boss_engine_planner_validation::validate_project_plan;
use boss_protocol::{
    ArchiveRevisionProposalPayload, AttentionProposalPayload, AutomationOutcomeProposalPayload, BlockedProposalPayload,
    CLEARABLE_BLOCK_REASONS, ClearSignalProposalPayload, DeferredScopeBlockerKind, DeferredScopeCategory,
    DeferredScopeProposalPayload, DependProposalPayload, DesignQuestionProposalPayload,
    EffortEscalationProposalPayload, FindingDecisionEntry, FindingDecisionProposalPayload, FindingDisposition,
    FindingDispositionProposalPayload, FollowupTaskProposalPayload, MergeIntentReviewDecision,
    MergeIntentReviewDifference, MergeIntentReviewProposalPayload, PROPOSAL_CAP_PER_KIND_PER_EXECUTION,
    PROPOSAL_CAP_TOTAL_PER_EXECUTION, PlanEntryContinuation, PrCreatedProposalPayload, PrecursorProposalPayload,
    ProgressionQuestionCriterion, ProjectPlan, ProjectPlanProposalPayload, ProjectPlanValidationContext,
    ProposalErrorCode, ProposalFieldError, ProposalKind, ProposalSubmissionError, RedispatchProposalPayload,
    ReviewReportProposalPayload, ReviewVerdictProposalPayload, ReviseProposalPayload, RunDoneOutcome,
    RunDoneProposalPayload, UnblockProposalPayload, UndependProposalPayload, WAIT_MAX_DURATION_SECS,
    WaitProposalPayload,
};
use serde_json::Value;
use sha2::{Digest, Sha256};

// ---------------------------------------------------------------------------
// Limits
// ---------------------------------------------------------------------------

/// Character ceiling for single-line-ish fields (titles, reasons, summaries,
/// names, ids, URLs, branch names).
///
/// Not a style rule — a bound on what one runaway worker can write into
/// `payload_json`. Generous enough that no honest submission approaches it:
/// the longest real `[blocked] reason="…"` markers in the corpus are a few
/// hundred characters.
pub const MAX_SHORT_FIELD_CHARS: usize = 4_096;

pub use boss_protocol::{MAX_LONG_FIELD_CHARS, MAX_PREREQUISITE_NAME_CHARS};

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// A payload that passed validation, re-serialised canonically.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedPayload {
    /// The payload as it should be stored in `worker_proposals.payload_json`:
    /// the protocol payload struct for `kind`, serialised. Values are
    /// trimmed and absent optionals are omitted, so two submissions that
    /// differ only in incidental whitespace hash to the same idempotency key.
    pub canonical_json: String,
}

/// Validate `payload` against `kind`'s schema.
///
/// On success returns the canonical re-serialisation to store. On failure
/// returns every field-scoped complaint at once — the caller wraps them with
/// [`ProposalSubmissionError::validation`] so the worker can fix all of them
/// in a single retry rather than discovering them one round-trip at a time.
pub fn validate_payload(kind: ProposalKind, payload: &Value) -> Result<ValidatedPayload, Vec<ProposalFieldError>> {
    let Some(object) = payload.as_object() else {
        return Err(vec![ProposalFieldError::new(
            "payload",
            format!(
                "expected a JSON object of the `{kind}` payload fields, got {}",
                json_type_name(payload)
            ),
        )]);
    };

    let mut reader = PayloadReader::new(kind, object);
    // Each arm reads its kind's fields (registering them as known), then
    // builds the typed struct. `reader.finish` is what reports missing,
    // malformed, and unknown keys — so the `unwrap_or_default`s below only
    // ever produce placeholder values for a payload that is already failing,
    // and the struct they build is discarded.
    let canonical_json = match kind {
        ProposalKind::Attention => {
            let title = reader.required_text("title", MAX_SHORT_FIELD_CHARS);
            let body_markdown = reader.required_text("body_markdown", MAX_LONG_FIELD_CHARS);
            let attention_kind = reader.optional_text("attention_kind", MAX_SHORT_FIELD_CHARS);
            if let Some(kind) = attention_kind.as_deref()
                && RESERVED_ATTENTION_KINDS.contains(&kind)
            {
                reader.error(
                    "attention_kind",
                    format!(
                        "`{kind}` is reserved for the engine's own proposal kinds ({}); a plain \
                         `attention` proposal may not claim it, since `work_attention_items.kind` \
                         drives engine behaviour (auto-nudge pausing, deferred-scope task \
                         conversion) keyed on these exact values",
                        RESERVED_ATTENTION_KINDS.join(", ")
                    ),
                );
            }
            reader.finish()?;
            to_json(&AttentionProposalPayload {
                body_markdown: body_markdown.unwrap_or_default(),
                title: title.unwrap_or_default(),
                attention_kind,
            })
        }
        ProposalKind::EffortEscalation => {
            let requested_level = reader.required_enum("requested_level");
            let reason = reader.required_text("reason", MAX_SHORT_FIELD_CHARS);
            reader.finish()?;
            to_json(&EffortEscalationProposalPayload {
                reason: reason.unwrap_or_default(),
                requested_level: requested_level.unwrap_or(boss_protocol::EffortLevel::Medium),
            })
        }
        ProposalKind::Blocked => {
            let reason = reader.required_text("reason", MAX_SHORT_FIELD_CHARS);
            reader.finish()?;
            to_json(&BlockedProposalPayload {
                reason: reason.unwrap_or_default(),
            })
        }
        ProposalKind::DeferredScope => {
            let category = reader.required_enum::<DeferredScopeCategory>("category");
            let reason = reader.required_text("reason", MAX_SHORT_FIELD_CHARS);
            let summary = reader.required_text("summary", MAX_SHORT_FIELD_CHARS);
            let finding = reader.optional_text("finding", MAX_SHORT_FIELD_CHARS);
            let human_setup = match reader.raw("human_setup").cloned() {
                None | Some(Value::Null) => None,
                Some(value) => match serde_json::from_value::<boss_protocol::RequiredHumanSetup>(value) {
                    Ok(setup) => {
                        if let Err(error) = setup.validate() {
                            reader.error("human_setup", error);
                        }
                        Some(setup)
                    }
                    Err(error) => {
                        reader.error("human_setup", error.to_string());
                        None
                    }
                },
            };
            let (blocker_kind, unblock_condition, question) = match category {
                None => {
                    reader.claim("blocker_kind");
                    reader.claim("unblock_condition");
                    reader.claim("question");
                    reader.claim("proposed_outcome");
                    (None, None, None)
                }
                Some(DeferredScopeCategory::Later) => {
                    if reader.raw("blocker_kind").is_some() {
                        reader.error("blocker_kind", "only valid when `category` is `blocked`");
                    }
                    if reader.raw("unblock_condition").is_some() {
                        reader.error("unblock_condition", "only valid when `category` is `blocked`");
                    }
                    if reader.raw("question").is_some() {
                        reader.error(
                            "question",
                            "only valid when `category` is `blocked` and `blocker_kind` is `owner_decision`",
                        );
                    }
                    (None, None, None)
                }
                Some(DeferredScopeCategory::Blocked) => {
                    let blocker_kind = reader.required_enum::<DeferredScopeBlockerKind>("blocker_kind");
                    let unblock_condition = reader.required_text("unblock_condition", MAX_SHORT_FIELD_CHARS);
                    let question = match blocker_kind {
                        None => {
                            reader.claim("question");
                            None
                        }
                        Some(DeferredScopeBlockerKind::OwnerDecision) => reader.required_deferred_scope_question(),
                        Some(_) => {
                            if reader.raw("question").is_some() {
                                reader.error("question", "only `owner_decision` blockers take a decision question");
                            }
                            None
                        }
                    };
                    (blocker_kind, unblock_condition, question)
                }
            };
            if human_setup.is_some()
                && (category != Some(DeferredScopeCategory::Blocked)
                    || blocker_kind == Some(DeferredScopeBlockerKind::OwnerDecision))
            {
                reader.error(
                    "human_setup",
                    "requires a blocked capability gap, not an owner decision",
                );
            }
            for (field, value) in [
                ("summary", &summary),
                ("reason", &reason),
                ("finding", &finding),
                ("unblock_condition", &unblock_condition),
            ] {
                if let Some(text) = value
                    && let Some(problem) = quoted_marker_field_problem(text)
                {
                    reader.error(field, problem);
                }
            }
            let proposed_outcome = match category {
                Some(DeferredScopeCategory::Later) => reader.proposed_outcome("proposed_outcome"),
                Some(DeferredScopeCategory::Blocked) => {
                    if reader.raw("proposed_outcome").is_some() {
                        reader.error("proposed_outcome", "only valid when `category` is `later`");
                    }
                    None
                }
                None => None,
            };
            reader.finish()?;
            to_json(&DeferredScopeProposalPayload {
                human_setup,
                category,
                proposed_outcome,
                blocker_kind,
                finding,
                question,
                reason: reason.unwrap_or_default(),
                summary: summary.unwrap_or_default(),
                unblock_condition,
            })
        }
        ProposalKind::FollowupTask => {
            let proposed_description = reader.required_text("proposed_description", MAX_LONG_FIELD_CHARS);
            let proposed_name = reader.required_text("proposed_name", MAX_SHORT_FIELD_CHARS);
            let rationale = reader.required_text("rationale", MAX_SHORT_FIELD_CHARS);
            let proposed_effort = reader.optional_enum("proposed_effort");
            let proposed_work_kind = reader.optional_one_of("proposed_work_kind", PROPOSED_WORK_KINDS);
            reader.finish()?;
            to_json(&FollowupTaskProposalPayload {
                proposed_description: proposed_description.unwrap_or_default(),
                proposed_name: proposed_name.unwrap_or_default(),
                rationale: rationale.unwrap_or_default(),
                proposed_effort,
                proposed_work_kind,
            })
        }
        ProposalKind::DesignQuestion => {
            let question_type = reader.required_one_of("question_type", &["yes_no", "multiple_choice", "prompt"]);
            let prompt = reader.required_text("prompt", MAX_LONG_FIELD_CHARS);
            let heading = reader.required_text("heading", MAX_SHORT_FIELD_CHARS);
            let recommendation = reader.required_text("recommendation", MAX_LONG_FIELD_CHARS);
            let choices = match reader.raw("choices") {
                None => Vec::new(),
                Some(Value::Array(items)) => {
                    let mut out = Vec::new();
                    for (index, item) in items.iter().enumerate() {
                        match item.as_str() {
                            Some(choice) => out.push(choice.to_owned()),
                            None => {
                                reader.error("choices", format!("choice {} must be a string", index + 1));
                            }
                        }
                    }
                    out
                }
                Some(_) => {
                    reader.error("choices", "must be an array of strings");
                    Vec::new()
                }
            };
            match question_type.as_deref() {
                Some("multiple_choice") => {
                    if let Err(message) = boss_protocol::OperatorAnswerType::validate_choices(&choices) {
                        reader.error("choices", message);
                    }
                }
                Some("yes_no" | "prompt") if !choices.is_empty() => {
                    reader.error("choices", "choices are only valid for multiple-choice questions");
                }
                _ => {}
            }
            reader.finish()?;
            to_json(&DesignQuestionProposalPayload {
                question_type: question_type.unwrap_or_default(),
                prompt: prompt.unwrap_or_default(),
                heading: heading.unwrap_or_default(),
                recommendation: recommendation.unwrap_or_default(),
                choices,
            })
        }
        ProposalKind::AutomationOutcome => {
            let payload = read_automation_outcome(&mut reader);
            reader.finish()?;
            to_json(&payload.unwrap_or(AutomationOutcomeProposalPayload::Skip { reason: String::new() }))
        }
        ProposalKind::PrCreated => {
            let pr_url = reader.required_pr_url("pr_url");
            let branch = reader.optional_text("branch", MAX_SHORT_FIELD_CHARS);
            reader.finish()?;
            to_json(&PrCreatedProposalPayload {
                pr_url: pr_url.unwrap_or_default(),
                branch,
            })
        }
        ProposalKind::ReviewGuide => {
            let body_markdown = reader.required_text("body_markdown", MAX_LONG_FIELD_CHARS);
            reader.finish()?;
            to_json(&boss_protocol::ReviewGuideProposalPayload {
                body_markdown: body_markdown.unwrap_or_default(),
            })
        }
        ProposalKind::ReviewReport => {
            let batch_id = reader.required_text("batch_id", MAX_SHORT_FIELD_CHARS);
            let target_sha = reader.required_text("target_sha", MAX_SHORT_FIELD_CHARS);
            let report = reader.required_json_object("report", MAX_LONG_FIELD_CHARS);
            if let Some(report) = report.as_ref() {
                match serde_json::from_value::<boss_pr_review::ReviewerReport>(report.clone()) {
                    Ok(parsed) => {
                        if let Some(batch_id) = batch_id.as_deref()
                            && parsed.batch_id != batch_id
                        {
                            reader.error("report.batch_id", "must match `batch_id`");
                        }
                        if let Some(target_sha) = target_sha.as_deref()
                            && parsed.target_sha != target_sha
                        {
                            reader.error("report.target_sha", "must match `target_sha`");
                        }
                    }
                    Err(err) => reader.error("report", format!("does not match the reviewer report schema: {err}")),
                }
            }
            reader.finish()?;
            to_json(&ReviewReportProposalPayload {
                batch_id: batch_id.unwrap_or_default(),
                target_sha: target_sha.unwrap_or_default(),
                report: report.unwrap_or_default(),
            })
        }
        ProposalKind::ReviewOutcomes => {
            let parsed: boss_protocol::ReviewOutcomesProposalPayload = serde_json::from_value(payload.clone())
                .map_err(|err| vec![ProposalFieldError::new("outcomes", err.to_string())])?;
            parsed
                .validate()
                .map_err(|err| vec![ProposalFieldError::new("outcomes", err)])?;
            if payload.to_string().len() > MAX_LONG_FIELD_CHARS {
                return Err(vec![ProposalFieldError::new("outcomes", "outcome set is too large")]);
            }
            to_json(&parsed)
        }
        ProposalKind::ReviewVerdict => {
            let batch_id = reader.required_text("batch_id", MAX_SHORT_FIELD_CHARS);
            let verdict = reader.required_json_object("verdict", MAX_LONG_FIELD_CHARS);
            if let Some(verdict) = verdict.as_ref() {
                match serde_json::from_value::<boss_pr_review::SupervisorVerdict>(verdict.clone()) {
                    Ok(parsed) => {
                        if let Some(batch_id) = batch_id.as_deref()
                            && parsed.batch_id != batch_id
                        {
                            reader.error("verdict.batch_id", "must match `batch_id`");
                        }
                        // Ids, citations and `rejected` shape. Whether the cited leaf
                        // ids exist, and whether every leaf finding is accounted for,
                        // needs the batch's accepted reports and is checked by the
                        // applier inside the submission transaction.
                        for error in parsed.structural_errors() {
                            reader.error(&format!("verdict.{}", error.path), error.message);
                        }
                        for (index, contradiction) in parsed.contradictions.iter().enumerate() {
                            // Grok stays readable for historical batches. The applier
                            // checks citations against this batch's accepted reports.
                            if let Some(role) = contradiction.resolved_in_favor_of
                                && !contradiction.positions.iter().any(|position| position.role == role)
                            {
                                reader.error(
                                    &format!("verdict.contradictions[{index}].resolved_in_favor_of"),
                                    "must name a role represented in positions",
                                );
                            }
                            if contradiction.positions.len() < 2 {
                                reader.error(
                                    &format!("verdict.contradictions[{index}].positions"),
                                    "must name at least two positions; a contradiction requires more than one side",
                                );
                            }
                        }
                    }
                    Err(err) => reader.error(
                        "verdict",
                        format!("does not match the supervisor verdict schema: {err}"),
                    ),
                }
            }
            reader.finish()?;
            to_json(&ReviewVerdictProposalPayload {
                batch_id: batch_id.unwrap_or_default(),
                verdict: verdict.unwrap_or_default(),
            })
        }
        ProposalKind::FindingDisposition => {
            let finding_id = reader.required_text("finding_id", MAX_SHORT_FIELD_CHARS);
            let disposition = reader.required_enum::<FindingDisposition>("disposition");
            let evidence = reader.required_text("evidence", MAX_LONG_FIELD_CHARS);
            if let Some(evidence) = evidence.as_deref()
                && !evidence_cites_checkable_fact(evidence)
            {
                reader.error(
                    "evidence",
                    "evidence must cite something checkable: a `file:line` reference, a \
                     backticked test/command/symbol (e.g. `` `fn foo` `` or `` `bazel test ...` ``), \
                     or a quoted passage from the task description (\"...\")",
                );
            }
            reader.finish()?;
            to_json(&FindingDispositionProposalPayload {
                finding_id: finding_id.unwrap_or_default(),
                disposition: disposition.unwrap_or(FindingDisposition::RejectedPremise),
                evidence: evidence.unwrap_or_default(),
            })
        }
        ProposalKind::FindingDecision => {
            let question_id = reader.required_text("question_id", MAX_SHORT_FIELD_CHARS);
            let decisions = read_finding_decisions(&mut reader);
            reader.finish()?;
            to_json(&FindingDecisionProposalPayload {
                question_id: question_id.unwrap_or_default(),
                decisions,
            })
        }
        ProposalKind::MergeIntentReview => {
            let approved_head = reader.required_text("approved_head", MAX_SHORT_FIELD_CHARS);
            let repaired_head = reader.required_text("repaired_head", MAX_SHORT_FIELD_CHARS);
            let comparison_digest = reader.required_text("comparison_digest", MAX_SHORT_FIELD_CHARS);
            let decision = reader.required_enum::<MergeIntentReviewDecision>("decision");
            let verdict = reader.required_text("verdict", MAX_SHORT_FIELD_CHARS);
            let differences = read_review_differences(&mut reader);
            let primary_concern = read_primary_concern(&mut reader);
            let files = read_review_files(&mut reader);
            reader.finish()?;
            to_json(&MergeIntentReviewProposalPayload {
                approved_head: approved_head.unwrap_or_default(),
                repaired_head: repaired_head.unwrap_or_default(),
                comparison_digest: comparison_digest.unwrap_or_default(),
                decision: decision.unwrap_or(MergeIntentReviewDecision::NeedsReview),
                verdict: verdict.unwrap_or_default(),
                differences,
                primary_concern,
                files,
            })
        }
        ProposalKind::RunDone => {
            let outcome = reader.required_enum::<RunDoneOutcome>("outcome");
            let summary = reader.required_text("summary", MAX_SHORT_FIELD_CHARS);
            let question = reader.operator_question(outcome);
            let same_as = reader.optional_text("same_as", MAX_SHORT_FIELD_CHARS);
            if same_as.is_some() && question.is_none() {
                reader.error("same_as", "reusing an open question requires a question");
            }
            let criterion = reader.optional_enum::<ProgressionQuestionCriterion>("criterion");
            if criterion.is_some() && question.is_none() {
                reader.error(
                    "criterion",
                    "a criterion only accompanies a question: it says which of the numbered reasons for \
                     asking the owner this question meets",
                );
            }
            let answer_actions = reader.answer_actions(question.as_ref());
            let queue_ci_evidence = reader.raw("queue_ci_evidence").and_then(|value| {
                match serde_json::from_value::<boss_protocol::QueueCiEvidence>(value.clone()) {
                    Ok(evidence) => Some(evidence),
                    Err(err) => {
                        reader.error("queue_ci_evidence", err.to_string());
                        None
                    }
                }
            });
            let blocked_command_evidence = reader.raw("blocked_command_evidence").cloned();
            if let Some(value) = &blocked_command_evidence {
                match serde_json::from_value::<boss_protocol::BlockedCommandEvidence>(value.clone()) {
                    Ok(evidence) => {
                        if let Err(err) = evidence.validate() {
                            reader.error("blocked_command_evidence", err);
                        }
                        let command_len = evidence.command.chars().count();
                        if command_len > MAX_SHORT_FIELD_CHARS {
                            reader.error(
                                "blocked_command_evidence.command",
                                format!(
                                    "is {command_len} characters, over the {MAX_SHORT_FIELD_CHARS}-character limit for this field"
                                ),
                            );
                        }
                        let output_len = evidence.output.chars().count();
                        if output_len > MAX_LONG_FIELD_CHARS {
                            reader.error(
                                "blocked_command_evidence.output",
                                format!(
                                    "is {output_len} characters, over the {MAX_LONG_FIELD_CHARS}-character limit for this field"
                                ),
                            );
                        }
                    }
                    Err(err) => reader.error("blocked_command_evidence", err.to_string()),
                }
                if outcome != Some(RunDoneOutcome::Blocked) {
                    reader.error(
                        "blocked_command_evidence",
                        "only a blocked outcome can report a failed command",
                    );
                }
            }
            let superseded_by = reader.optional_text("superseded_by", MAX_SHORT_FIELD_CHARS);
            if let Some(ref pr) = superseded_by {
                let is_blocked_yes_no = outcome == Some(RunDoneOutcome::Blocked)
                    && question
                        .as_ref()
                        .is_some_and(|q| matches!(q.answer_type, boss_protocol::OperatorAnswerType::YesNo));
                if outcome != Some(RunDoneOutcome::Delivered) && !is_blocked_yes_no {
                    reader.error(
                        "superseded_by",
                        "superseded_by is only meaningful on a delivered declaration or a blocked yes-no approval question",
                    );
                } else if pr.contains(['\n', '\r']) || !boss_github::pr_url::is_pr_reference(pr) {
                    reader.error(
                        "superseded_by",
                        format!(
                            "`{pr}` is not a PR reference; expected a GitHub PR URL, owner/repo#N, #N, or PR number"
                        ),
                    );
                }
            }
            let main_red = reader.raw(boss_protocol::RUN_DONE_MAIN_RED_KEY).and_then(|value| {
                match serde_json::from_value::<boss_protocol::MainRedClaim>(value.clone()) {
                    Ok(mut claim) => {
                        claim.main_commit = claim.main_commit.trim().to_owned();
                        claim.check_name = claim.check_name.trim().to_owned();
                        let mut valid = true;
                        if outcome != Some(RunDoneOutcome::Blocked) {
                            reader.error("main_red", "main_red claim is only valid with outcome `blocked`");
                            valid = false;
                        }
                        if question.is_some() {
                            reader.error("main_red", "main_red claim cannot be combined with an owner question");
                            valid = false;
                        }
                        if !(7..=64).contains(&claim.main_commit.len())
                            || !claim.main_commit.bytes().all(|b| b.is_ascii_hexdigit())
                        {
                            reader.error(
                                "main_red.main_commit",
                                "main_commit must be a 7-to-64 character hexadecimal commit SHA",
                            );
                            valid = false;
                        }
                        if claim.check_name.is_empty()
                            || claim.check_name.chars().count() > MAX_SHORT_FIELD_CHARS
                            || claim.check_name.contains(['\n', '\r'])
                        {
                            reader.error(
                                "main_red.check_name",
                                "check_name must be a non-empty single-line check name",
                            );
                            valid = false;
                        }
                        valid.then_some(claim)
                    }
                    Err(err) => {
                        reader.error("main_red", err.to_string());
                        None
                    }
                }
            });
            reader.finish()?;
            let canonical = to_json(&RunDoneProposalPayload {
                outcome: outcome.unwrap_or(RunDoneOutcome::Blocked),
                summary: summary.unwrap_or_default(),
                question,
                queue_ci_evidence,
                superseded_by,
            });
            let canonical = with_side_key(canonical, "blocked_command_evidence", blocked_command_evidence);
            let canonical = with_side_key(canonical, "same_as", same_as.map(Value::String));
            let canonical = with_side_key(
                canonical,
                "criterion",
                criterion.map(|criterion| Value::String(criterion.as_str().to_owned())),
            );
            let canonical = with_side_key(
                canonical,
                boss_protocol::ANSWER_ACTIONS_KEY,
                (!answer_actions.is_empty()).then(|| serde_json::json!(answer_actions)),
            );
            with_side_key(
                canonical,
                boss_protocol::RUN_DONE_MAIN_RED_KEY,
                main_red.and_then(|c| serde_json::to_value(c).ok()),
            )
        }
        ProposalKind::Wait => {
            let duration_secs = reader.required_u64("duration_secs", 1, WAIT_MAX_DURATION_SECS);
            let reason = reader.required_text("reason", MAX_SHORT_FIELD_CHARS);
            let waiting_on = reader.optional_text("waiting_on", MAX_SHORT_FIELD_CHARS);
            reader.finish()?;
            to_json(&WaitProposalPayload {
                duration_secs: duration_secs.unwrap_or(1),
                reason: reason.unwrap_or_default(),
                waiting_on,
            })
        }
        ProposalKind::SupersedeRevision => {
            let revision = reader.required_text("revision", MAX_LONG_FIELD_CHARS);
            let reason = reader.required_text("reason", MAX_LONG_FIELD_CHARS);
            reader.finish()?;
            to_json(&boss_protocol::SupersedeRevisionProposalPayload {
                revision: revision.unwrap_or_default(),
                reason: reason.unwrap_or_default(),
            })
        }
        ProposalKind::Revise => {
            let brief = reader.required_text("brief", MAX_LONG_FIELD_CHARS);
            reader.finish()?;
            to_json(&ReviseProposalPayload {
                brief: brief.unwrap_or_default(),
            })
        }
        ProposalKind::Precursor => {
            let name = reader.required_text("name", MAX_PREREQUISITE_NAME_CHARS);
            if let Some(name) = name.as_deref()
                && name.contains(['\n', '\r'])
            {
                reader.error("name", "must be a single line");
            }
            let brief = reader.required_text("brief", MAX_LONG_FIELD_CHARS);
            reader.finish()?;
            to_json(&PrecursorProposalPayload {
                name: name.unwrap_or_default(),
                brief: brief.unwrap_or_default(),
            })
        }
        ProposalKind::Depend => {
            let on = reader.required_work_item_ref("on");
            reader.finish()?;
            to_json(&DependProposalPayload {
                on: on.unwrap_or_default(),
            })
        }
        ProposalKind::Undepend => {
            let on = reader.required_work_item_ref("on");
            reader.finish()?;
            to_json(&UndependProposalPayload {
                on: on.unwrap_or_default(),
            })
        }
        ProposalKind::Redispatch => {
            let brief_addendum = reader.optional_text("brief_addendum", MAX_LONG_FIELD_CHARS);
            reader.finish()?;
            to_json(&RedispatchProposalPayload { brief_addendum })
        }
        ProposalKind::ClearSignal => {
            let reason = reader.required_one_of("reason", CLEARABLE_BLOCK_REASONS);
            reader.finish()?;
            to_json(&ClearSignalProposalPayload {
                reason: reason.unwrap_or_default(),
            })
        }
        ProposalKind::ArchiveRevision => {
            let revision = reader.required_work_item_ref("revision");
            let reason = reader.required_text("reason", MAX_SHORT_FIELD_CHARS);
            reader.finish()?;
            to_json(&ArchiveRevisionProposalPayload {
                revision: revision.unwrap_or_default(),
                reason: reason.unwrap_or_default(),
            })
        }
        ProposalKind::Unblock => {
            reader.finish()?;
            to_json(&UnblockProposalPayload {})
        }
        ProposalKind::ProjectPlan => {
            let (plan, continues) = decode_project_plan(payload)?;
            let mut canonical = to_json(&plan);
            // `continues` rides beside the plan: dropping it here would lose it
            // for callers that submit the canonical form.
            if !continues.is_empty() {
                let mut value: Value = serde_json::from_str(&canonical)
                    .map_err(|err| vec![ProposalFieldError::new("payload", err.to_string())])?;
                value["continues"] = serde_json::json!(continues);
                canonical = value.to_string();
            }
            canonical
        }
    };

    Ok(ValidatedPayload { canonical_json })
}

/// Decode a project plan with the same schema error shape as the other
/// proposal kinds: a field-scoped message the CLI can print directly.
///
/// `continues` is a sibling of the plan fields on the worker JSON, not a
/// [`ProjectPlan`] field (`deny_unknown_fields`). Take it off before decoding
/// the plan so a correction mapping does not look like an unknown key.
fn decode_project_plan(payload: &Value) -> Result<(ProjectPlan, Vec<PlanEntryContinuation>), Vec<ProposalFieldError>> {
    let mut object = payload.as_object().cloned().ok_or_else(|| {
        vec![ProposalFieldError::new(
            "payload",
            format!(
                "invalid project plan: expected a JSON object, got {}",
                json_type_name(payload)
            ),
        )]
    })?;
    let continues = match object.remove("continues") {
        None | Some(Value::Null) => Vec::new(),
        Some(value) => serde_json::from_value(value).map_err(|err| {
            vec![ProposalFieldError::new(
                "continues",
                format!("invalid continues mapping: {err}"),
            )]
        })?,
    };
    let plan = serde_json::from_value(Value::Object(object)).map_err(|err| {
        vec![ProposalFieldError::new(
            "payload",
            format!("invalid project plan: {err}"),
        )]
    })?;
    Ok((plan, continues))
}

/// Validate a raw `project-plan` payload against the plan contract and the
/// engine-derived submission context, returning the canonical envelope to
/// persist. Semantic validation runs after schema decoding so every rule
/// violation is reported together.
///
/// The caller (the engine app handler) supplies the context resolved from
/// the attributed design-task execution. This keeps the DB reads out of the
/// pure validator while ensuring the worker cannot claim a different design
/// task, PR URL, or PR head.
pub fn validate_project_plan_payload(
    payload: &Value,
    context: &ProjectPlanValidationContext,
    execution_id: &str,
) -> Result<ValidatedPayload, Vec<ProposalFieldError>> {
    let (plan, continues) = decode_project_plan(payload)?;
    let errors = validate_project_plan(&plan, context);
    if !errors.is_empty() {
        return Err(errors);
    }
    Ok(ValidatedPayload {
        canonical_json: to_json(&ProjectPlanProposalPayload {
            design_task_id: context.design_task_id.clone(),
            submitted_execution_id: execution_id.to_owned(),
            pr_url: context.pr_url.clone(),
            pr_head_sha: context.pr_head_sha.clone(),
            plan,
            continues,
        }),
    })
}

/// Observed proposal counts for one execution, as read inside the
/// submission transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProposalCounts {
    /// Rows this execution already has, across every kind.
    pub total: usize,
    /// Rows this execution already has of the kind now being submitted.
    pub for_kind: usize,
}

/// Enforce the per-execution rate caps.
///
/// Callers must apply this only to submissions that will actually insert a
/// row: an idempotent replay returns an existing row and must not be charged
/// against the cap, or a worker that retries a `boss propose` command after a
/// dropped connection could rate-limit itself out of its own budget.
pub fn check_rate_caps(kind: ProposalKind, counts: ProposalCounts) -> Result<(), ProposalSubmissionError> {
    if counts.total >= PROPOSAL_CAP_TOTAL_PER_EXECUTION {
        return Err(ProposalSubmissionError::new(
            ProposalErrorCode::RateLimited,
            format!(
                "this execution has already submitted {} proposals, the per-execution cap across \
                 all kinds ({PROPOSAL_CAP_TOTAL_PER_EXECUTION}). The cap is runaway-loop \
                 protection, not scarcity — hitting it means something is re-proposing in a loop.",
                counts.total
            ),
        ));
    }
    if counts.for_kind >= PROPOSAL_CAP_PER_KIND_PER_EXECUTION {
        return Err(ProposalSubmissionError::new(
            ProposalErrorCode::RateLimited,
            format!(
                "this execution has already submitted {} `{kind}` proposals, the per-execution \
                 per-kind cap ({PROPOSAL_CAP_PER_KIND_PER_EXECUTION}). The cap is runaway-loop \
                 protection, not scarcity — hitting it means something is re-proposing in a loop.",
                counts.for_kind
            ),
        ));
    }
    Ok(())
}

/// Derive the idempotency key for a submission that did not supply one.
///
/// Per design §"CLI surface" the key is "execution id + kind + content
/// hash". The CLI derives it so a retried command replays instead of
/// duplicating; the engine derives the identical key when the field is
/// absent, so an ad-hoc caller gets replay safety for free. Keeping the
/// function here — rather than in either caller — is what guarantees the two
/// sides agree.
///
/// The `auto:` prefix keeps derived keys in a namespace of their own, and
/// [`validate_caller_idempotency_key`] is what actually enforces that a
/// caller-supplied key cannot land in it.
pub fn derive_idempotency_key(execution_id: &str, kind: ProposalKind, canonical_json: &str) -> String {
    let mut hasher = Sha256::new();
    // Length-prefix each component so distinct field splits cannot produce
    // the same digest input.
    for part in [execution_id, kind.as_str(), canonical_json] {
        hasher.update(part.len().to_le_bytes());
        hasher.update(part.as_bytes());
    }
    let digest = hasher.finalize();
    let hex: String = digest.iter().take(16).map(|b| format!("{b:02x}")).collect();
    format!("auto:{kind}:{hex}")
}

/// The key of attempt `generation` (1 or later) at re-submitting the derived
/// key `base` after a retryable refusal. The spoke gateway mints these and the
/// hub accepts them, so both sides use this pair.
pub fn retry_idempotency_key(base: &str, generation: u64) -> String {
    format!("{base}{RETRY_KEY_SEPARATOR}{generation}")
}

/// The generation of `key` if it is a retry of `base`, as
/// [`retry_idempotency_key`] writes it.
pub fn retry_key_generation(key: &str, base: &str) -> Option<u64> {
    let digits = key.strip_prefix(base)?.strip_prefix(RETRY_KEY_SEPARATOR)?;
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok().filter(|generation| *generation > 0)
}

const RETRY_KEY_SEPARATOR: &str = ":retry:";

/// Choose the idempotency key for a submission: the one policy shared by the
/// engine and any spoke-local gateway.
///
/// A caller-supplied key (blank counts as absent, since an unset shell variable
/// expands to an empty string) is validated and replays. Keyless waits and project
/// plans get a fresh identity from `unique` so re-running renews the deadline or
/// replaces the current plan instead of replaying an older row. Other submissions derive their
/// key from the content, so a retried command is replay-safe.
pub fn select_idempotency_key(
    execution_id: &str,
    kind: ProposalKind,
    canonical_json: &str,
    supplied: Option<&str>,
    unique: u128,
) -> Result<String, ProposalFieldError> {
    match supplied.map(str::trim).filter(|key| !key.is_empty()) {
        Some(key) => validate_caller_idempotency_key(key).map(|()| key.to_owned()),
        None if matches!(kind, ProposalKind::Wait | ProposalKind::ProjectPlan) => {
            Ok(format!("auto:{kind}:{execution_id}:{unique}"))
        }
        None => Ok(derive_idempotency_key(execution_id, kind, canonical_json)),
    }
}

/// The prefix [`derive_idempotency_key`] reserves for keys it derives itself.
pub const DERIVED_IDEMPOTENCY_KEY_PREFIX: &str = "auto:";

/// Validate a caller-supplied (non-empty, already-trimmed) idempotency key.
///
/// The column has no other bound, unlike every payload field
/// ([`MAX_SHORT_FIELD_CHARS`]), so a runaway worker could otherwise write
/// arbitrarily large keys into it. It is also the only thing standing between
/// a caller-chosen key and the `auto:` namespace [`derive_idempotency_key`]
/// reserves for itself: without this check a worker could pre-claim a key
/// the engine would later derive for a different submission.
pub fn validate_caller_idempotency_key(key: &str) -> Result<(), ProposalFieldError> {
    if key.len() > MAX_SHORT_FIELD_CHARS {
        return Err(ProposalFieldError::new(
            "idempotency_key",
            format!(
                "idempotency_key is {} characters, over the {MAX_SHORT_FIELD_CHARS}-character limit",
                key.len()
            ),
        ));
    }
    if key.starts_with(DERIVED_IDEMPOTENCY_KEY_PREFIX) {
        return Err(ProposalFieldError::new(
            "idempotency_key",
            format!(
                "idempotency_key may not start with `{DERIVED_IDEMPOTENCY_KEY_PREFIX}` — that \
                 prefix is reserved for keys the engine derives itself"
            ),
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Internals
// ---------------------------------------------------------------------------

/// Accepted values for `followup_task.proposed_work_kind`. Mirrors the
/// work-kind vocabulary the human batch-accept gesture can create.
const PROPOSED_WORK_KINDS: &[&str] = &["task", "chore", "project"];

/// Accepted values for `automation_outcome.outcome` — the serde tag of
/// [`AutomationOutcomeProposalPayload`].
const AUTOMATION_OUTCOMES: &[&str] = &["produced_task", "skip"];

/// `work_attention_items.kind` values the engine itself relies on for
/// behaviour — `unresolved_worker_signal_reason` pauses the auto-nudge loop
/// for an unresolved `worker_escalation`/`worker_blocked` row, and
/// `deferred_scope` rows are the only ones
/// `WorkDb::create_task_from_deferred_scope_attention` accepts. A plain
/// `attention` proposal must not be able to reach those paths just by
/// setting `attention_kind` to one of these strings — the dedicated
/// `effort_escalation`/`blocked`/`deferred_scope` proposal kinds are the only
/// sanctioned way in. Kept as literal strings (mirroring
/// `AUTOMATION_OUTCOMES`/`PROPOSED_WORK_KINDS` above) rather than importing
/// the engine crate's constants, since this crate is a standalone,
/// engine-independent payload validator; keep this list in sync with
/// `crate::worker_escalation::{WORKER_ESCALATION_ATTENTION_KIND,
/// WORKER_BLOCKED_ATTENTION_KIND}` and
/// `crate::deferred_scope::DEFERRED_SCOPE_ATTENTION_KIND` in
/// `boss-engine-core`.
const RESERVED_ATTENTION_KINDS: &[&str] = &["worker_escalation", "worker_blocked", "deferred_scope"];

/// `deferred_scope`'s `summary`/`reason` are embedded verbatim inside a
/// double-quoted `[deferred-scope] summary="…" reason="…"` marker line
/// (`crate::deferred_scope` in `boss-engine-core`) that downstream consumers
/// parse by scanning for a quoted `key="value"` pair on a single line. An
/// embedded `"` would prematurely close the quoted value (corrupting the
/// parse of both this field and whatever follows it on the line) and an
/// embedded newline would split the marker across lines entirely, so both
/// are rejected here rather than silently producing an unparseable marker.
fn quoted_marker_field_problem(text: &str) -> Option<String> {
    if text.contains('"') {
        return Some(
            "must not contain a double-quote character — this field is embedded in a \
             double-quoted `key=\"value\"` marker line"
                .to_owned(),
        );
    }
    if text.contains('\n') || text.contains('\r') {
        return Some("must not contain a newline — this field is embedded in a single-line marker".to_owned());
    }
    None
}

/// Returns `true` when `evidence` cites at least one concrete, checkable fact:
/// - a `file:line` reference (e.g. `src/lib.rs:42` or `a/b/foo:12`),
/// - a non-empty backticked test, command, or symbol (`` `...` ``), or
/// - a quoted passage from the task description (`"..."` or `“...”`).
fn evidence_cites_checkable_fact(evidence: &str) -> bool {
    has_file_line_reference(evidence) || has_backticked_citation(evidence) || has_quoted_passage(evidence)
}

fn has_file_line_reference(text: &str) -> bool {
    !boss_pr_review::file_line_citations(text).is_empty()
}

fn has_backticked_citation(text: &str) -> bool {
    let mut rest = text;
    while let Some(open) = rest.find('`') {
        let after_open = &rest[open + 1..];
        let Some(close) = after_open.find('`') else {
            break;
        };
        let inner = after_open[..close].trim();
        if !inner.is_empty() && inner.chars().any(|c| c.is_ascii_alphanumeric()) {
            return true;
        }
        rest = &after_open[close + 1..];
    }
    false
}

fn has_quoted_passage(text: &str) -> bool {
    fn has_delimited_quote(text: &str, open_ch: char, close_ch: char) -> bool {
        let mut rest = text;
        while let Some(open) = rest.find(open_ch) {
            let after_open = &rest[open + open_ch.len_utf8()..];
            let Some(close) = after_open.find(close_ch) else {
                break;
            };
            let inner = after_open[..close].trim();
            if inner.chars().count() >= 4 && inner.chars().any(|c| c.is_alphanumeric()) {
                return true;
            }
            rest = &after_open[close + close_ch.len_utf8()..];
        }
        false
    }
    has_delimited_quote(text, '"', '"') || has_delimited_quote(text, '\u{201c}', '\u{201d}')
}

fn json_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

/// Serialise a payload struct to its canonical stored form.
///
/// Infallible in practice: every payload struct is a plain `Serialize` of
/// owned `String`s and enums with no map keys that could fail. The fallback
/// keeps the signature total rather than panicking inside an RPC handler.
fn to_json<T: serde::Serialize>(payload: &T) -> String {
    serde_json::to_string(payload).unwrap_or_else(|_| "{}".to_owned())
}

/// Add a key that rides beside the typed `run_done` payload to its canonical
/// form: the progression question `criterion` (see
/// [`boss_protocol::run_done_question_criterion`]) and the changes bound to the
/// question's answers (see [`boss_protocol::run_done_answer_actions`]). Being
/// part of the canonical form, each is part of the idempotency hash: re-asking
/// the same question under a different criterion, or with a different change
/// bound to an answer, is a different submission.
fn with_side_key(canonical: String, key: &str, value: Option<Value>) -> String {
    let Some(value) = value else {
        return canonical;
    };
    match serde_json::from_str::<Value>(&canonical) {
        Ok(Value::Object(mut object)) => {
            object.insert(key.to_owned(), value);
            Value::Object(object).to_string()
        }
        _ => canonical,
    }
}

/// Why `text` is not a work-item id, or `None` when it is one.
fn work_item_ref_problem(text: &str) -> Option<String> {
    let short = text
        .strip_prefix(['T', 't'])
        .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()));
    if (text.starts_with("task_") || short) && !text.contains(char::is_whitespace) {
        return None;
    }
    Some(format!(
        "`{text}` is not a work-item id; expected a `task_…` id or a short `T<n>` id"
    ))
}

/// Read `automation_outcome`'s tag-dependent field set.
///
/// The payload is an internally-tagged enum, so which fields are required
/// depends on `outcome`. Reading it by hand (rather than deferring to serde)
/// keeps the "you sent `skip` but supplied `task_id`" case reportable as an
/// unknown field on the arm the worker actually chose.
fn read_automation_outcome(reader: &mut PayloadReader<'_>) -> Option<AutomationOutcomeProposalPayload> {
    let Some(outcome) = reader.required_one_of("outcome", AUTOMATION_OUTCOMES) else {
        // The tag is unreadable, so we cannot tell which arm's fields the
        // worker meant to send. Claim both arms' keys so `finish` reports
        // only the real problem (the bad tag) instead of burying it under
        // spurious "unknown field `task_id`" noise.
        reader.claim("task_id");
        reader.claim("reason");
        return None;
    };
    match outcome.as_str() {
        "produced_task" => {
            let task_id = reader.required_text("task_id", MAX_SHORT_FIELD_CHARS)?;
            Some(AutomationOutcomeProposalPayload::ProducedTask { task_id })
        }
        // `required_one_of` already rejected anything outside the list.
        _ => {
            let reason = reader.required_text("reason", MAX_SHORT_FIELD_CHARS)?;
            Some(AutomationOutcomeProposalPayload::Skip { reason })
        }
    }
}

fn read_finding_decisions(reader: &mut PayloadReader<'_>) -> Vec<FindingDecisionEntry> {
    const ENTRY_FIELDS: &[(&str, usize)] = &[
        ("id", MAX_SHORT_FIELD_CHARS),
        ("title", MAX_SHORT_FIELD_CHARS),
        ("asking", MAX_LONG_FIELD_CHARS),
        ("wants", MAX_LONG_FIELD_CHARS),
        ("increase", MAX_LONG_FIELD_CHARS),
        ("drop", MAX_LONG_FIELD_CHARS),
        ("choice", MAX_SHORT_FIELD_CHARS),
        ("reason", MAX_LONG_FIELD_CHARS),
    ];
    let Some(raw) = reader.raw("decisions") else {
        reader.error("decisions", "required field is missing");
        return Vec::new();
    };
    let Some(items) = raw.as_array() else {
        reader.error(
            "decisions",
            format!("expected an array of decision objects, got {}", json_type_name(raw)),
        );
        return Vec::new();
    };
    if items.is_empty() {
        reader.error("decisions", "must list at least one decision");
        return Vec::new();
    }
    let mut seen_ids = BTreeSet::new();
    let mut out = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let Some(object) = item.as_object() else {
            reader.error(
                &format!("decisions[{index}]"),
                format!("expected a JSON object, got {}", json_type_name(item)),
            );
            continue;
        };
        for key in object.keys() {
            if !ENTRY_FIELDS.iter().any(|(known, _)| *known == key.as_str()) {
                reader.error(
                    &format!("decisions[{index}].{key}"),
                    "unknown field for a finding decision entry",
                );
            }
        }
        let mut values = Vec::with_capacity(ENTRY_FIELDS.len());
        for &(field, max_chars) in ENTRY_FIELDS {
            let path = format!("decisions[{index}].{field}");
            let parsed = match object.get(field).filter(|v| !v.is_null()) {
                Some(value) => reader.text_from(&path, value, max_chars),
                None => {
                    reader.error(&path, "required field is missing");
                    None
                }
            };
            values.push(parsed.unwrap_or_default());
        }
        let id = values[0].clone();
        if !id.is_empty() && !seen_ids.insert(id.clone()) {
            reader.error(
                &format!("decisions[{index}].id"),
                format!("duplicate decision id `{id}`; return every decision once"),
            );
        }
        out.push(FindingDecisionEntry {
            id,
            title: values[1].clone(),
            asking: values[2].clone(),
            wants: values[3].clone(),
            increase: values[4].clone(),
            drop: values[5].clone(),
            choice: values[6].clone(),
            reason: values[7].clone(),
        });
    }
    out
}

/// The `differences` array of a merge-intent review: may be empty, and every
/// entry must be exactly one typed difference.
fn read_review_differences(reader: &mut PayloadReader<'_>) -> Vec<MergeIntentReviewDifference> {
    let Some(items) = required_array(reader, "differences", "difference objects") else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        match serde_json::from_value::<MergeIntentReviewDifference>(item.clone()) {
            Ok(difference) => out.push(difference),
            Err(err) => reader.error(&format!("differences[{index}]"), err.to_string()),
        }
    }
    out
}

/// The primary concern is always present, and empty when there is none.
fn read_primary_concern(reader: &mut PayloadReader<'_>) -> String {
    let Some(raw) = reader.raw("primary_concern") else {
        reader.error(
            "primary_concern",
            "required field is missing; pass \"\" when there is none",
        );
        return String::new();
    };
    let Some(text) = raw.as_str() else {
        reader.error(
            "primary_concern",
            format!("expected a string, got {}", json_type_name(raw)),
        );
        return String::new();
    };
    if text.chars().count() > MAX_LONG_FIELD_CHARS {
        reader.error(
            "primary_concern",
            format!("exceeds the {MAX_LONG_FIELD_CHARS} character limit"),
        );
    }
    text.to_owned()
}

/// The files a merge-intent review names. Which paths are acceptable depends on
/// the comparison under review, so the engine checks that where it holds it.
fn read_review_files(reader: &mut PayloadReader<'_>) -> Vec<String> {
    let Some(items) = required_array(reader, "files", "file paths") else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        match item.as_str() {
            Some(path) => out.push(path.to_owned()),
            None => reader.error(
                &format!("files[{index}]"),
                format!("expected a string, got {}", json_type_name(item)),
            ),
        }
    }
    out
}

fn required_array<'a>(reader: &mut PayloadReader<'a>, field: &'static str, what: &str) -> Option<&'a Vec<Value>> {
    let Some(raw) = reader.raw(field) else {
        reader.error(field, "required field is missing");
        return None;
    };
    let items = raw.as_array();
    if items.is_none() {
        reader.error(
            field,
            format!("expected an array of {what}, got {}", json_type_name(raw)),
        );
    }
    items
}

/// Field-by-field reader over one payload object.
///
/// Tracks which keys a kind's arm consumed so [`PayloadReader::finish`] can
/// report the rest as unknown, and accumulates complaints rather than
/// short-circuiting so one round trip reports every problem.
struct PayloadReader<'a> {
    kind: ProposalKind,
    object: &'a serde_json::Map<String, Value>,
    known: BTreeSet<&'static str>,
    errors: Vec<ProposalFieldError>,
}

impl<'a> PayloadReader<'a> {
    fn new(kind: ProposalKind, object: &'a serde_json::Map<String, Value>) -> Self {
        Self {
            kind,
            object,
            known: BTreeSet::new(),
            errors: Vec::new(),
        }
    }

    fn error(&mut self, field: &str, message: impl Into<String>) {
        self.errors.push(ProposalFieldError::new(field, message));
    }

    /// Register `field` as a key this kind knows about without reading it.
    /// Used where a tag-dependent field set cannot be resolved.
    fn claim(&mut self, field: &'static str) {
        self.known.insert(field);
    }

    /// Fetch `field`'s raw value, registering it as a key this kind knows
    /// about. `None` covers both "absent" and "explicitly null" — a JSON
    /// null is how a CLI renders an unset optional flag, so the two are the
    /// same thing to every caller.
    fn raw(&mut self, field: &'static str) -> Option<&'a Value> {
        self.known.insert(field);
        self.object.get(field).filter(|v| !v.is_null())
    }

    /// Read `field` as a required integer in `[min, max]` inclusive.
    fn required_u64(&mut self, field: &'static str, min: u64, max: u64) -> Option<u64> {
        let Some(value) = self.raw(field) else {
            self.error(field, "required field is missing");
            return None;
        };
        let Some(n) = value.as_u64() else {
            self.error(
                field,
                format!("expected a non-negative integer, got {}", json_type_name(value)),
            );
            return None;
        };
        if n < min || n > max {
            self.error(field, format!("must be between {min} and {max} seconds inclusive"));
            return None;
        }
        Some(n)
    }

    /// Read `field` as a present, non-empty, length-bounded string.
    fn required_text(&mut self, field: &'static str, max_chars: usize) -> Option<String> {
        let Some(value) = self.raw(field) else {
            self.error(field, "required field is missing");
            return None;
        };
        self.text_from(field, value, max_chars)
    }

    fn operator_question(&mut self, outcome: Option<RunDoneOutcome>) -> Option<boss_protocol::OperatorQuestion> {
        let value = self.raw("question")?;
        if outcome != Some(RunDoneOutcome::Blocked) {
            self.error("question", "a question is only meaningful on a blocked declaration");
        }
        if let Some(kind) = value.pointer("/answer_type/kind").and_then(Value::as_str)
            && !matches!(
                kind,
                "yes_no" | "yes_no_wait" | "create_prerequisite_task" | "link_prerequisite_task" | "multiple_choice"
            )
        {
            self.error("question.answer_type.kind", format!("unsupported answer type: {kind}"));
            return None;
        }
        let mut question = self.read_question(value)?;
        if let boss_protocol::OperatorAnswerType::CreatePrerequisiteTask {
            name,
            brief,
            file_count_bypass,
            option_labels: _,
            existing_id,
            existing_pr,
        } = question.answer_type
        {
            if let Some(spec) = &file_count_bypass
                && let Err(message) = spec.validate()
            {
                self.error("question.answer_type.file_count_bypass", message);
            }
            let no_split = file_count_bypass.is_some() && name.trim().is_empty() && brief.trim().is_empty();
            let (name, brief) = if no_split {
                (String::new(), String::new())
            } else if file_count_bypass.is_some() && (name.trim().is_empty() || brief.trim().is_empty()) {
                self.error(
                    "question.answer_type.name",
                    "an over-limit split needs both a prerequisite name and brief, or neither when no coherent split exists",
                );
                return None;
            } else {
                let name = self.text_from(
                    "question.answer_type.name",
                    &Value::String(name),
                    MAX_PREREQUISITE_NAME_CHARS,
                );
                let brief = self.text_from(
                    "question.answer_type.brief",
                    &Value::String(brief),
                    MAX_LONG_FIELD_CHARS,
                );
                (name?, brief?)
            };
            if name.contains(['\n', '\r']) {
                self.error("question.answer_type.name", "must be a single line");
            }
            // The engine owns the wording so the card always reads the same;
            // whatever the worker sent as `text` is replaced.
            question.text = match &file_count_bypass {
                Some(spec) if no_split => boss_protocol::OperatorAnswerType::no_coherent_split_question_text(spec),
                Some(spec) => boss_protocol::OperatorAnswerType::file_count_split_question_text(&name, spec),
                None => boss_protocol::OperatorAnswerType::prerequisite_question_text(&name),
            };
            // Ordinary prerequisite: Yes/No. Near-limit + clunky: Split /
            // Bypass limit. Auto-split and no-coherent-split: no option
            // labels (no-split is a genuine Yes/No).
            let option_labels = file_count_bypass
                .as_ref()
                .is_some_and(boss_protocol::FileCountBypassSpec::asks_bypass)
                .then(boss_protocol::AnswerOptionLabels::split_or_bypass);
            let existing_id = existing_id.and_then(|value| {
                self.text_from(
                    "question.answer_type.existing_id",
                    &Value::String(value),
                    MAX_SHORT_FIELD_CHARS,
                )
            });
            let existing_pr = existing_pr.and_then(|value| {
                self.text_from(
                    "question.answer_type.existing_pr",
                    &Value::String(value),
                    MAX_SHORT_FIELD_CHARS,
                )
            });
            if file_count_bypass.is_some() && (existing_id.is_some() || existing_pr.is_some()) {
                self.error(
                    "question.answer_type.existing_pr",
                    "an over-limit split cannot also name existing work to wait for",
                );
            }
            question.answer_type = boss_protocol::OperatorAnswerType::CreatePrerequisiteTask {
                name,
                brief,
                file_count_bypass,
                option_labels,
                existing_id,
                existing_pr,
            };
        } else if let boss_protocol::OperatorAnswerType::LinkPrerequisiteTask {
            existing_id,
            existing_pr,
            work_item_id,
            name,
            pr_url,
        } = question.answer_type
        {
            let existing_id = existing_id.and_then(|value| {
                self.text_from(
                    "question.answer_type.existing_id",
                    &Value::String(value),
                    MAX_SHORT_FIELD_CHARS,
                )
            });
            let existing_pr = existing_pr.and_then(|value| {
                self.text_from(
                    "question.answer_type.existing_pr",
                    &Value::String(value),
                    MAX_SHORT_FIELD_CHARS,
                )
            });
            let work_item_id = if work_item_id.trim().is_empty() {
                String::new()
            } else {
                self.text_from(
                    "question.answer_type.work_item_id",
                    &Value::String(work_item_id),
                    MAX_SHORT_FIELD_CHARS,
                )
                .unwrap_or_default()
            };
            let name = if name.trim().is_empty() {
                String::new()
            } else {
                self.text_from(
                    "question.answer_type.name",
                    &Value::String(name),
                    MAX_PREREQUISITE_NAME_CHARS,
                )
                .unwrap_or_default()
            };
            let pr_url = pr_url.and_then(|value| {
                self.text_from(
                    "question.answer_type.pr_url",
                    &Value::String(value),
                    MAX_SHORT_FIELD_CHARS,
                )
            });
            if existing_id.is_none() && existing_pr.is_none() && work_item_id.is_empty() {
                self.error(
                    "question.answer_type.existing_id",
                    "a link question must name an existing task id or pull request",
                );
            }
            question.text = if name.is_empty() {
                boss_protocol::OperatorAnswerType::link_prerequisite_unresolved_question_text()
            } else {
                let pr_label = pr_url.as_deref().and_then(boss_github::pr_url::compact_pr_label);
                boss_protocol::OperatorAnswerType::link_prerequisite_question_text(&name, pr_label.as_deref())
            };
            question.answer_type = boss_protocol::OperatorAnswerType::LinkPrerequisiteTask {
                existing_id,
                existing_pr,
                work_item_id,
                name,
                pr_url,
            };
        } else {
            return self.normalize_worker_question(question);
        }
        self.normalize_question_tail(question)
    }

    fn normalize_worker_question(
        &mut self,
        mut question: boss_protocol::OperatorQuestion,
    ) -> Option<boss_protocol::OperatorQuestion> {
        if let boss_protocol::OperatorAnswerType::YesNoWait { name, brief } = &mut question.answer_type {
            *name = self.text_from(
                "question.answer_type.name",
                &Value::String(name.clone()),
                MAX_PREREQUISITE_NAME_CHARS,
            )?;
            *brief = self.text_from(
                "question.answer_type.brief",
                &Value::String(brief.clone()),
                MAX_LONG_FIELD_CHARS,
            )?;
            if name.contains(['\n', '\r']) {
                self.error("question.answer_type.name", "must be a single line");
            }
        }
        self.normalize_multiple_choice(&mut question)?;
        question.text = self.text_from("question.text", &Value::String(question.text), 500)?;
        if question.text.contains(['\n', '\r']) {
            self.error("question.text", "must be a single line");
        }
        self.normalize_question_tail(question)
    }

    fn read_question(&mut self, value: &Value) -> Option<boss_protocol::OperatorQuestion> {
        let mut question_value = value.clone();
        if question_value.pointer("/answer_type/kind").and_then(Value::as_str) == Some("multiple_choice") {
            let Some(raw_options) = question_value.pointer("/answer_type/options").and_then(Value::as_array) else {
                self.error(
                    "question.answer_type.options",
                    "every multiple-choice option must declare an explicit executable disposition",
                );
                return None;
            };
            if raw_options.is_empty() {
                self.error(
                    "question.answer_type.options",
                    "every multiple-choice option must declare an explicit executable disposition",
                );
                return None;
            }
            if question_value
                .pointer("/answer_type/choices")
                .is_none_or(Value::is_null)
            {
                let derived: Vec<Value> = raw_options
                    .iter()
                    .filter_map(|item| item.get("label").cloned())
                    .collect();
                if let Some(answer_type) = question_value.get_mut("answer_type").and_then(Value::as_object_mut) {
                    answer_type.insert("choices".to_owned(), Value::Array(derived));
                }
            }
        }
        let question = match serde_json::from_value::<boss_protocol::OperatorQuestion>(question_value) {
            Ok(question) => question,
            Err(err) => {
                self.error("question", format!("unsupported or invalid question: {err}"));
                return None;
            }
        };
        Some(question)
    }

    fn normalize_multiple_choice(&mut self, question: &mut boss_protocol::OperatorQuestion) -> Option<()> {
        if let boss_protocol::OperatorAnswerType::MultipleChoice {
            choices,
            options,
            scope_deferral,
        } = question.answer_type.clone()
        {
            if scope_deferral.is_some() {
                self.error(
                    "question.answer_type.scope_deferral",
                    "`scope_deferral` is resolved by the engine and cannot be set by a worker",
                );
                return None;
            }
            let mut canonical_options = Vec::with_capacity(options.len());
            for (idx, mut option) in options.into_iter().enumerate() {
                option.label = option.label.trim().to_owned();
                if let Some(addendum) = option.addendum {
                    let trimmed = addendum.trim();
                    if trimmed.is_empty() {
                        self.error(
                            "question.answer_type.options",
                            format!("choice {} addendum must not be empty", idx + 1),
                        );
                        return None;
                    }
                    option.addendum = Some(trimmed.to_owned());
                }
                if let Some(target) = option.target {
                    let trimmed = target.trim();
                    option.target = if trimmed.is_empty() {
                        None
                    } else {
                        Some(trimmed.to_owned())
                    };
                }
                canonical_options.push(option);
            }
            let trimmed_choices: Vec<String> = choices.into_iter().map(|c| c.trim().to_owned()).collect();
            if trimmed_choices.len() != canonical_options.len()
                || trimmed_choices
                    .iter()
                    .zip(&canonical_options)
                    .any(|(choice, option)| choice != &option.label)
            {
                self.error(
                    "question.answer_type.choices",
                    "multiple-choice `choices` must match `options` labels in order",
                );
                return None;
            }
            if let Err(message) = boss_protocol::OperatorAnswerType::validate_worker_options(&canonical_options) {
                self.error("question.answer_type.options", message);
                return None;
            }
            // An option names what happens when it is picked. One that
            // speaks as the person answering ("I will delete the row")
            // leaves the work to them, and no engine or worker acts on it.
            if let Some(choice) = trimmed_choices
                .iter()
                .find(|choice| boss_protocol::owner_voiced_label(choice).is_some())
            {
                self.error(
                    "question.answer_type.choices",
                    format!(
                        "`{choice}` speaks as the person answering; an option names what the engine or the \
                             next worker does when it is picked, never something the repo owner promises to do"
                    ),
                );
                return None;
            }
            question.answer_type = boss_protocol::OperatorAnswerType::multiple_choice(canonical_options);
        }
        Some(())
    }

    fn normalize_question_tail(
        &mut self,
        mut question: boss_protocol::OperatorQuestion,
    ) -> Option<boss_protocol::OperatorQuestion> {
        question.explanation = self.text_from(
            "question.explanation",
            &Value::String(question.explanation),
            MAX_LONG_FIELD_CHARS,
        )?;
        if question.answer_type.no_coherent_split().is_some()
            && boss_protocol::explanation_section(&question.explanation, "Why no split:").is_none()
        {
            self.error(
                "question.explanation",
                "a no-coherent-split question must include a nonempty Why no split: section saying why no split exists",
            );
        }
        if let Some((field, message)) = boss_protocol::question_internal_id_error(&question) {
            self.error(field, message);
            return None;
        }
        if let Err(message) = question.validate_no_cli_instructions() {
            self.error("question", message);
            return None;
        }
        Some(question)
    }

    fn required_deferred_scope_question(&mut self) -> Option<boss_protocol::OperatorQuestion> {
        let Some(value) = self.raw("question") else {
            self.error(
                "question",
                "required field is missing (`owner_decision` blockers require a structured yes/no or multiple-choice decision)",
            );
            return None;
        };
        if let Some(kind) = value.pointer("/answer_type/kind").and_then(Value::as_str)
            && !matches!(kind, "yes_no" | "multiple_choice")
        {
            self.error(
                "question.answer_type.kind",
                format!("unsupported answer type `{kind}`; an owner-decision deferral requires `yes_no` or `multiple_choice`"),
            );
            return None;
        }
        let question = self.read_question(value)?;
        if !matches!(
            question.answer_type,
            boss_protocol::OperatorAnswerType::YesNo | boss_protocol::OperatorAnswerType::MultipleChoice { .. }
        ) {
            self.error(
                "question.answer_type.kind",
                "an owner-decision deferral requires `yes_no` or `multiple_choice`",
            );
            return None;
        }
        let question = self.normalize_worker_question(question)?;
        if let Err(message) = boss_protocol::validate_gatekeeper_card(&question) {
            self.error("question", message);
            return None;
        }
        Some(question)
    }

    /// Read `field` as an optional non-empty, length-bounded string. An
    /// absent (or null) key is fine; a present-but-blank one is not — a
    /// worker that passes `--branch ""` meant to pass nothing, and silently
    /// storing an empty string would hide that.
    fn optional_text(&mut self, field: &'static str, max_chars: usize) -> Option<String> {
        let value = self.raw(field)?;
        self.text_from(field, value, max_chars)
    }

    /// Whether left-out `later` work should be filed or dropped.
    fn proposed_outcome(&mut self, field: &'static str) -> Option<boss_protocol::ProposedOutcome> {
        let value = self.raw(field)?;
        let outcome = match serde_json::from_value::<boss_protocol::ProposedOutcome>(value.clone()) {
            Ok(outcome) => outcome,
            Err(err) => {
                self.error(field, format!("expected a `file` or `drop` outcome: {err}"));
                return None;
            }
        };
        if let Err(problem) = outcome.validate() {
            self.error(field, problem);
            return None;
        }
        let too_long = match &outcome {
            boss_protocol::ProposedOutcome::File { parts } => parts.iter().any(|part| {
                part.title.chars().count() > MAX_SHORT_FIELD_CHARS || part.brief.chars().count() > MAX_LONG_FIELD_CHARS
            }),
            boss_protocol::ProposedOutcome::Drop { reason } => reason.chars().count() > MAX_SHORT_FIELD_CHARS,
        };
        if too_long {
            self.error(field, "a title, brief or reason is too long");
            return None;
        }
        Some(outcome)
    }

    fn text_from(&mut self, field: &str, value: &Value, max_chars: usize) -> Option<String> {
        let Some(text) = value.as_str() else {
            self.error(field, format!("expected a string, got {}", json_type_name(value)));
            return None;
        };
        let trimmed = text.trim();
        if trimmed.is_empty() {
            self.error(field, "must not be empty");
            return None;
        }
        let len = trimmed.chars().count();
        if len > max_chars {
            self.error(
                field,
                format!("is {len} characters, over the {max_chars}-character limit for this field"),
            );
            return None;
        }
        Some(trimmed.to_owned())
    }

    /// Read a nested, structured review payload. The proposal envelope owns
    /// identifiers and transport validation, while the report/verdict body is
    /// deliberately preserved as an object for the role-specific consumer.
    fn required_json_object(&mut self, field: &'static str, max_chars: usize) -> Option<Value> {
        let Some(value) = self.raw(field) else {
            self.error(field, "required field is missing");
            return None;
        };
        if !value.is_object() {
            self.error(field, format!("expected a JSON object, got {}", json_type_name(value)));
            return None;
        }
        let serialized = value.to_string();
        let len = serialized.chars().count();
        if len > max_chars {
            self.error(
                field,
                format!("is {len} characters, over the {max_chars}-character limit for this field"),
            );
            return None;
        }
        Some(value.clone())
    }

    /// Read `field` as a required value of a protocol enum, using the
    /// enum's own `FromStr` so the rejection message lists the accepted
    /// values verbatim from the type rather than a copy that can drift.
    fn required_enum<T: FromStr<Err = String>>(&mut self, field: &'static str) -> Option<T> {
        let text = self.required_text(field, MAX_SHORT_FIELD_CHARS)?;
        self.parse_enum(field, &text)
    }

    fn optional_enum<T: FromStr<Err = String>>(&mut self, field: &'static str) -> Option<T> {
        let text = self.optional_text(field, MAX_SHORT_FIELD_CHARS)?;
        self.parse_enum(field, &text)
    }

    fn parse_enum<T: FromStr<Err = String>>(&mut self, field: &str, text: &str) -> Option<T> {
        match text.parse::<T>() {
            Ok(parsed) => Some(parsed),
            Err(message) => {
                self.error(field, message);
                None
            }
        }
    }

    /// Read `field` as a required string constrained to `allowed`. Used for
    /// vocabularies that have no protocol enum of their own.
    fn required_one_of(&mut self, field: &'static str, allowed: &[&str]) -> Option<String> {
        let text = self.required_text(field, MAX_SHORT_FIELD_CHARS)?;
        self.check_one_of(field, text, allowed)
    }

    fn optional_one_of(&mut self, field: &'static str, allowed: &[&str]) -> Option<String> {
        let text = self.optional_text(field, MAX_SHORT_FIELD_CHARS)?;
        self.check_one_of(field, text, allowed)
    }

    fn check_one_of(&mut self, field: &str, text: String, allowed: &[&str]) -> Option<String> {
        if allowed.contains(&text.as_str()) {
            return Some(text);
        }
        self.error(
            field,
            format!("unknown value `{text}`; expected one of: {}", allowed.join(", ")),
        );
        None
    }

    /// Read `field` as a work-item reference: a `task_…` id or a short `T<n>` id.
    /// Shape only; the engine resolves it and checks it against the run's
    /// neighbourhood.
    fn required_work_item_ref(&mut self, field: &'static str) -> Option<String> {
        let text = self.required_text(field, MAX_SHORT_FIELD_CHARS)?;
        if let Some(problem) = work_item_ref_problem(&text) {
            self.error(field, problem);
            return None;
        }
        Some(text)
    }

    /// Read the changes bound to the question's answers (see
    /// [`boss_protocol::AnswerAction`]). Absent is the common case. Present,
    /// they need a question to belong to, each must name one of its answers,
    /// and every id must be a work-item id. `yes` / `no` are stored lowercase
    /// so one question has one canonical form.
    fn answer_actions(
        &mut self,
        question: Option<&boss_protocol::OperatorQuestion>,
    ) -> Vec<boss_protocol::AnswerAction> {
        let key = boss_protocol::ANSWER_ACTIONS_KEY;
        let Some(value) = self.raw(key) else {
            return Vec::new();
        };
        let mut actions = match serde_json::from_value::<Vec<boss_protocol::AnswerAction>>(value.clone()) {
            Ok(actions) => actions,
            Err(err) => {
                self.error(key, format!("not a list of changes bound to answers: {err}"));
                return Vec::new();
            }
        };
        if actions.is_empty() {
            return actions;
        }
        let Some(question) = question else {
            self.error(key, "a change is bound to an answer, so it only accompanies a question");
            return Vec::new();
        };
        if let Err(message) = boss_protocol::validate_answer_actions(&question.answer_type, &actions) {
            self.error(key, message);
            return Vec::new();
        }
        let mut valid = true;
        for bound in &mut actions {
            if question.answer_type == boss_protocol::OperatorAnswerType::YesNo {
                bound.answer = bound.answer.to_ascii_lowercase();
            }
            for problem in bound.action.targets().into_iter().filter_map(work_item_ref_problem) {
                self.error(key, problem);
                valid = false;
            }
        }
        if valid { actions } else { Vec::new() }
    }

    /// Read `field` as a canonical GitHub PR URL.
    ///
    /// Shape validation only — the product-repo-slug and branch-match checks
    /// the design pairs with it belong to the `pr_created` applier, which
    /// has the execution row in hand and lands with the apply pipeline.
    /// Here it catches the shapes a worker can get wrong while typing the
    /// command: a `/files` suffix, an `issues/` path, an enterprise host.
    fn required_pr_url(&mut self, field: &'static str) -> Option<String> {
        let text = self.required_text(field, MAX_SHORT_FIELD_CHARS)?;
        if boss_github::pr_url::parse_pr_url_parts(&text).is_none() {
            self.error(
                field,
                format!(
                    "`{text}` is not a canonical GitHub pull-request URL; expected exactly \
                     https://github.com/<owner>/<repo>/pull/<number>"
                ),
            );
            return None;
        }
        Some(text)
    }

    /// Report any key the kind's arm did not read, then yield the accumulated
    /// errors.
    ///
    /// Unknown keys are errors rather than ignored input: a misspelled field
    /// is precisely the failure class this API exists to make visible, and
    /// serde's default "skip what you don't recognise" would turn
    /// `--resaon foo` into a submission with a missing reason.
    fn finish(&mut self) -> Result<(), Vec<ProposalFieldError>> {
        let expected = self.known.iter().copied().collect::<Vec<_>>().join(", ");
        let unknown: Vec<String> = self
            .object
            .keys()
            .filter(|key| !self.known.contains(key.as_str()))
            .cloned()
            .collect();
        for key in unknown {
            let message = format!(
                "unknown field for proposal kind `{}`; expected one of: {expected}",
                self.kind
            );
            self.error(&key, message);
        }
        if self.errors.is_empty() {
            return Ok(());
        }
        Err(std::mem::take(&mut self.errors))
    }
}

/// Bound a structured proposed edit (an answer's optional revision proposal)
/// and require unambiguous repository-relative replacement paths. Shared by the
/// spoke gateway (reject before journaling) and the hub's reply apply, so a
/// proposal accepted on the wire is one the hub will also store.
pub fn validate_proposed_edit(proposal: &boss_protocol::ProposedEditInput) -> Result<(), String> {
    fn ensure(cond: bool, msg: &str) -> Result<(), String> {
        if cond { Ok(()) } else { Err(msg.to_string()) }
    }

    ensure(proposal.version == 1, "unsupported proposed edit version")?;
    ensure(
        !proposal.title.trim().is_empty() && !proposal.instruction.trim().is_empty(),
        "proposal title and instruction must not be empty",
    )?;
    ensure(
        proposal.title.len() <= MAX_SHORT_FIELD_CHARS && proposal.instruction.len() <= MAX_LONG_FIELD_CHARS,
        "proposal title or instruction exceeds size limit",
    )?;
    ensure(proposal.replacements.len() <= 100, "too many replacements")?;
    let mut seen = std::collections::HashSet::new();
    let mut total = proposal.title.len() + proposal.instruction.len();
    for replacement in &proposal.replacements {
        let path = &replacement.path;
        ensure(
            !path.trim().is_empty()
                && path.len() <= MAX_SHORT_FIELD_CHARS
                && !path.contains(['\\', ':', '\0'])
                && path.split('/').all(|part| !matches!(part, "" | "." | "..")),
            "replacement path must be a relative repository file path",
        )?;
        ensure(
            !replacement.old_text.is_empty(),
            "replacement old text must not be empty",
        )?;
        ensure(
            replacement.old_text.len() <= MAX_LONG_FIELD_CHARS && replacement.new_text.len() <= MAX_LONG_FIELD_CHARS,
            "replacement text exceeds size limit",
        )?;
        ensure(
            seen.insert((path, &replacement.old_text)),
            "duplicate replacement for the same path and old text",
        )?;
        total += path.len() + replacement.old_text.len() + replacement.new_text.len();
        ensure(total <= 1024 * 1024, "proposal exceeds total size limit")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod operator_question_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn human_wait_requires_explicit_valid_gate_and_rejects_bound_actions() {
        let valid = json!({"outcome":"blocked", "summary":"Window not confirmed", "question":{
            "text":"Proceed now?", "answer_type":{"kind":"yes_no_wait", "name":"Confirm the window", "brief":"A person confirms the maintenance window is open."},
            "explanation":"Yes proceeds; No waits for the confirmation."
        }});
        assert!(validate_payload(ProposalKind::RunDone, &valid).is_ok());
        for (field, value) in [
            ("name", json!("")),
            ("name", json!("two\nlines")),
            ("brief", json!(" ")),
        ] {
            let mut invalid = valid.clone();
            invalid["question"]["answer_type"][field] = value;
            assert!(validate_payload(ProposalKind::RunDone, &invalid).is_err());
        }
        let mut missing = valid.clone();
        missing["question"]["answer_type"]
            .as_object_mut()
            .unwrap()
            .remove("brief");
        assert!(validate_payload(ProposalKind::RunDone, &missing).is_err());
        let mut bound = valid;
        bound["answer_actions"] = json!([{"answer":"no", "action":{"kind":"start", "item":"task_example"}}]);
        assert!(validate_payload(ProposalKind::RunDone, &bound).is_err());
        let legacy: boss_protocol::OperatorAnswerType = serde_json::from_value(json!({"kind":"yes_no"})).unwrap();
        assert_eq!(legacy, boss_protocol::OperatorAnswerType::YesNo);
    }

    #[test]
    fn blocked_question_validation_and_canonicalization() {
        let valid = json!({"outcome":"blocked", "summary":"Needs approval", "question":{
            "text":"  Approve 48 files against the limit of 30?  ",
            "answer_type":{"kind":"yes_no"}, "explanation":"  All files are required.  "
        }});
        let canonical = validate_payload(ProposalKind::RunDone, &valid).unwrap();
        let parsed: RunDoneProposalPayload = serde_json::from_str(&canonical.canonical_json).unwrap();
        let question = parsed.question.unwrap();
        assert_eq!(question.text, "Approve 48 files against the limit of 30?");
        assert_eq!(question.explanation, "All files are required.");
        for outcome in ["delivered", "no_changes_needed"] {
            let mut invalid = valid.clone();
            invalid["outcome"] = json!(outcome);
            assert!(validate_payload(ProposalKind::RunDone, &invalid).is_err());
        }
        for kind in ["prompt", "unknown"] {
            let mut invalid = valid.clone();
            invalid["question"]["answer_type"]["kind"] = json!(kind);
            assert!(validate_payload(ProposalKind::RunDone, &invalid).is_err());
        }
        for text in [
            String::new(),
            " ".into(),
            "first\nsecond".into(),
            "first\rsecond".into(),
            "é".repeat(501),
        ] {
            let mut invalid = valid.clone();
            invalid["question"]["text"] = json!(text);
            assert!(validate_payload(ProposalKind::RunDone, &invalid).is_err());
        }
        for explanation in [String::new(), "x".repeat(MAX_LONG_FIELD_CHARS + 1)] {
            let mut invalid = valid.clone();
            invalid["question"]["explanation"] = json!(explanation);
            assert!(validate_payload(ProposalKind::RunDone, &invalid).is_err());
        }
        let mut boundary = valid;
        boundary["question"]["text"] = json!("é".repeat(500));
        boundary["question"]["explanation"] = json!("x".repeat(MAX_LONG_FIELD_CHARS));
        assert!(validate_payload(ProposalKind::RunDone, &boundary).is_ok());
    }

    fn prerequisite_payload() -> serde_json::Value {
        json!({"outcome":"blocked", "summary":"CI needs another fix first", "question":{
            "answer_type":{"kind":"create_prerequisite_task",
                "name":"  Fix the retention-cleanup fixture race  ",
                "brief":"  A stand-alone brief.  "},
            "explanation":"  CI cannot go green until the fixture is fixed on main.  "
        }})
    }

    fn multiple_choice_payload(options: serde_json::Value) -> serde_json::Value {
        let choices = options
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.get("label").cloned())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        json!({"outcome":"blocked", "summary":"Needs a decision", "question":{
            "text":"  Which rollout should I use?  ",
            "answer_type":{"kind":"multiple_choice", "choices": choices, "options": options},
            "explanation":"The brief allows both."
        }})
    }

    fn resume_options(labels: &[&str]) -> serde_json::Value {
        json!(
            labels
                .iter()
                .map(|label| json!({"label": label, "disposition": "resume"}))
                .collect::<Vec<_>>()
        )
    }

    #[test]
    fn multiple_choice_question_is_accepted_with_two_to_six_distinct_choices() {
        let canonical = validate_payload(
            ProposalKind::RunDone,
            &multiple_choice_payload(json!([
                {"label": "  Gradual  ", "disposition": "resume"},
                {"label": "Chore is obsolete, archive it", "disposition": "archive"}
            ])),
        )
        .unwrap();
        let parsed: RunDoneProposalPayload = serde_json::from_str(&canonical.canonical_json).unwrap();
        let question = parsed.question.unwrap();
        assert_eq!(question.text, "Which rollout should I use?");
        assert_eq!(
            question.answer_type,
            boss_protocol::OperatorAnswerType::multiple_choice(vec![
                boss_protocol::OperatorChoiceOption::resume("Gradual"),
                boss_protocol::OperatorChoiceOption::archive("Chore is obsolete, archive it"),
            ])
        );
        // Omitting redundant `choices` when `options` is provided canonicalizes cleanly.
        let mut options_only = multiple_choice_payload(resume_options(&["Gradual", "All at once"]));
        options_only["question"]["answer_type"]
            .as_object_mut()
            .unwrap()
            .remove("choices");
        assert!(validate_payload(ProposalKind::RunDone, &options_only).is_ok());

        let six = resume_options(&["a", "b", "c", "d", "e", "f"]);
        assert!(validate_payload(ProposalKind::RunDone, &multiple_choice_payload(six)).is_ok());
        for bad_options in [
            json!([]),
            resume_options(&["only one"]),
            resume_options(&["a", "b", "c", "d", "e", "f", "g"]),
            resume_options(&["a", ""]),
            resume_options(&["a", "   "]),
            resume_options(&["a", "a"]),
            resume_options(&["a", "two\nlines"]),
            json!([{"label": "a", "disposition": "resume"}, {"label": 7, "disposition": "resume"}]),
            // Missing or non-executable dispositions are rejected at card creation.
            json!([{"label": "a"}, {"label": "b", "disposition": "resume"}]),
            json!([{"label": "a", "disposition": "merge"}, {"label": "b", "disposition": "resume"}]),
            json!([{"label": "a", "disposition": "reap_worker"}, {"label": "b", "disposition": "resume"}]),
            json!([{"label": "a", "disposition": "archive", "addendum": "do something"}, {"label": "b", "disposition": "resume"}]),
        ] {
            assert!(
                validate_payload(ProposalKind::RunDone, &multiple_choice_payload(bad_options.clone())).is_err(),
                "{bad_options}"
            );
        }
        // Choices without structured `options` (missing dispositions) are rejected.
        let legacy_shape = json!({"outcome":"blocked", "summary":"Needs a decision", "question":{
            "text":"Which rollout should I use?",
            "answer_type":{"kind":"multiple_choice", "choices":["a", "b"]},
            "explanation":"The brief allows both."
        }});
        assert!(validate_payload(ProposalKind::RunDone, &legacy_shape).is_err());

        // Mismatched `choices` vs `options` labels is rejected.
        let mut mismatched = multiple_choice_payload(resume_options(&["a", "b"]));
        mismatched["question"]["answer_type"]["choices"] = json!(["a", "different"]);
        assert!(validate_payload(ProposalKind::RunDone, &mismatched).is_err());

        let mut not_blocked = multiple_choice_payload(resume_options(&["a", "b"]));
        not_blocked["outcome"] = json!("delivered");
        assert!(validate_payload(ProposalKind::RunDone, &not_blocked).is_err());

        let with_target = json!([
            {"label": "Remove the wait and start the worker", "disposition": "remove_dependency", "target": "task_prereq"},
            {"label": "Archive this follow-up", "disposition": "archive"}
        ]);
        assert!(validate_payload(ProposalKind::RunDone, &multiple_choice_payload(with_target)).is_ok());
        let missing_target = json!([
            {"label": "Remove the wait", "disposition": "remove_dependency"},
            {"label": "Archive", "disposition": "archive"}
        ]);
        assert!(validate_payload(ProposalKind::RunDone, &multiple_choice_payload(missing_target)).is_err());
        let mut instruct = multiple_choice_payload(resume_options(&["a", "b"]));
        instruct["question"]["text"] = json!("Run 'boss task depend rm' on it now?");
        assert!(validate_payload(ProposalKind::RunDone, &instruct).is_err());
        let mut jargon = multiple_choice_payload(resume_options(&["a", "b"]));
        jargon["question"]["text"] =
            json!("Cancel exec_18e72f29bd2a5a10_26f, still waiting_dependency, or park PR 3568?");
        assert!(validate_payload(ProposalKind::RunDone, &jargon).is_err());
    }

    #[test]
    fn prerequisite_question_is_canonicalized_and_owns_its_wording() {
        let canonical = validate_payload(ProposalKind::RunDone, &prerequisite_payload()).unwrap();
        let parsed: RunDoneProposalPayload = serde_json::from_str(&canonical.canonical_json).unwrap();
        let question = parsed.question.unwrap();
        assert_eq!(
            question.text,
            "Create prerequisite task 'Fix the retention-cleanup fixture race'? This task will wait for it."
        );
        assert_eq!(
            question.answer_type,
            boss_protocol::OperatorAnswerType::CreatePrerequisiteTask {
                name: "Fix the retention-cleanup fixture race".into(),
                brief: "A stand-alone brief.".into(),
                file_count_bypass: None,
                option_labels: None,
                existing_id: None,
                existing_pr: None,
            }
        );
        assert_eq!(
            question.explanation,
            "CI cannot go green until the fixture is fixed on main."
        );

        // Worker-supplied wording is replaced, not trusted.
        let mut with_text = prerequisite_payload();
        with_text["question"]["text"] = json!("Totally different words?");
        let canonical = validate_payload(ProposalKind::RunDone, &with_text).unwrap();
        assert!(canonical.canonical_json.contains("Create prerequisite task"));
        assert!(!canonical.canonical_json.contains("Totally different"));
    }

    #[test]
    fn prerequisite_question_rejects_incomplete_or_malformed_proposals() {
        for (field, bad) in [
            ("name", json!("")),
            ("name", json!("two\nlines")),
            ("name", json!("n".repeat(MAX_PREREQUISITE_NAME_CHARS + 1))),
            ("brief", json!("   ")),
            ("brief", json!("b".repeat(MAX_LONG_FIELD_CHARS + 1))),
        ] {
            let mut invalid = prerequisite_payload();
            invalid["question"]["answer_type"][field] = bad;
            assert!(validate_payload(ProposalKind::RunDone, &invalid).is_err(), "{field}");
        }
        for missing in ["name", "brief"] {
            let mut invalid = prerequisite_payload();
            invalid["question"]["answer_type"]
                .as_object_mut()
                .unwrap()
                .remove(missing);
            assert!(validate_payload(ProposalKind::RunDone, &invalid).is_err(), "{missing}");
        }
        let mut not_blocked = prerequisite_payload();
        not_blocked["outcome"] = json!("delivered");
        assert!(validate_payload(ProposalKind::RunDone, &not_blocked).is_err());
        let mut no_explanation = prerequisite_payload();
        no_explanation["question"]["explanation"] = json!("");
        assert!(validate_payload(ProposalKind::RunDone, &no_explanation).is_err());
    }

    #[test]
    fn file_count_split_question_is_canonicalized_and_rejects_a_non_over_limit_count() {
        let payload = json!({"outcome":"blocked", "summary":"Over the file-count limit", "question":{
            "text":"Worker wording should be replaced",
            "answer_type":{"kind":"create_prerequisite_task",
                "name":"  Extract the first capability  ",
                "brief":"  Land the first PR.  ",
                "file_count_bypass":{"files":48,"limit":30}},
            "explanation":"  48 files, limit 30.  "
        }});
        let canonical = validate_payload(ProposalKind::RunDone, &payload).unwrap();
        let parsed: RunDoneProposalPayload = serde_json::from_str(&canonical.canonical_json).unwrap();
        let question = parsed.question.unwrap();
        assert_eq!(
            question.text,
            "Split this 48-file change (limit 30) by landing 'Extract the first capability' first."
        );
        assert_eq!(
            question.answer_type,
            boss_protocol::OperatorAnswerType::CreatePrerequisiteTask {
                name: "Extract the first capability".into(),
                brief: "Land the first PR.".into(),
                file_count_bypass: Some(boss_protocol::FileCountBypassSpec::new(48, 30)),
                option_labels: None,
                existing_id: None,
                existing_pr: None,
            }
        );
        assert!(
            question.answer_type.over_limit_split().is_some(),
            "an over-limit split must be recognizable without asking"
        );
        assert!(
            !canonical.canonical_json.contains("Bypass limit"),
            "an over-limit split must not offer a file-count bypass: {}",
            canonical.canonical_json
        );
        // Labels a worker sends on an over-limit split are dropped; an ordinary
        // prerequisite question never gains any.
        let mut spoofed = payload.clone();
        spoofed["question"]["answer_type"]["option_labels"] = json!({"yes": "Split", "no": "Bypass limit"});
        let canonical = validate_payload(ProposalKind::RunDone, &spoofed).unwrap();
        assert!(!canonical.canonical_json.contains("Bypass limit"));
        assert!(!canonical.canonical_json.contains("option_labels"));
        let mut ordinary = prerequisite_payload();
        ordinary["question"]["answer_type"]["option_labels"] = json!({"yes": "Approve", "no": "Reject"});
        let canonical = validate_payload(ProposalKind::RunDone, &ordinary).unwrap();
        assert!(!canonical.canonical_json.contains("option_labels"));
        for spec in [
            json!({"files":30,"limit":30}),
            json!({"files":0,"limit":30}),
            json!({"files":48,"limit":0}),
            json!({"files":29,"limit":30}),
            json!({"files":48,"limit":30,"split_clunky_reason":"generated types"}),
        ] {
            let mut invalid = payload.clone();
            invalid["question"]["answer_type"]["file_count_bypass"] = spec.clone();
            assert!(validate_payload(ProposalKind::RunDone, &invalid).is_err(), "{spec}");
        }
    }

    #[test]
    fn near_limit_clunky_asks_split_or_bypass_and_no_split_requires_why() {
        let clunky = json!({"outcome":"blocked", "summary":"Slightly over the file-count limit", "question":{
            "answer_type":{"kind":"create_prerequisite_task",
                "name":"Extract the first capability",
                "brief":"Land the first PR.",
                "file_count_bypass":{"files":33,"limit":30,"split_clunky_reason":"shared generated types"}},
            "explanation":"Context:\n33 files, limit 30.\nSplit:\nLand the first PR.\nBypass limit:\nKeep one PR.\nRecommendation:\nSplit."
        }});
        let canonical = validate_payload(ProposalKind::RunDone, &clunky).unwrap();
        let forwarded = serde_json::from_str(&canonical.canonical_json).unwrap();
        let hub = validate_payload(ProposalKind::RunDone, &forwarded).unwrap();
        assert_eq!(hub.canonical_json, canonical.canonical_json);
        assert!(
            !canonical
                .canonical_json
                .contains(boss_protocol::RUN_DONE_FILE_COUNT_ALLOWANCE_KEY)
        );
        let parsed: RunDoneProposalPayload = serde_json::from_str(&canonical.canonical_json).unwrap();
        let question = parsed.question.unwrap();
        assert!(question.text.contains("33-file"));
        assert!(question.text.contains("3 files (10%)"));
        assert!(question.text.contains("shared generated types"));
        assert!(question.text.contains("Extract the first capability"));
        assert!(question.answer_type.near_limit_clunky_bypass().is_some());
        assert!(question.answer_type.over_limit_split().is_none());
        assert_eq!(
            question
                .answer_type
                .option_labels()
                .map(|labels| (labels.yes.as_str(), labels.no.as_str())),
            Some(("Split", "Bypass limit"))
        );

        let boundary = json!({"outcome":"blocked", "summary":"At the near-limit band", "question":{
            "answer_type":{"kind":"create_prerequisite_task",
                "name":"Extract the first capability",
                "brief":"Land the first PR.",
                "file_count_bypass":{"files":36,"limit":30,"split_clunky_reason":"shared generated types"}},
            "explanation":"Context:\n36 files, limit 30.\nSplit:\nLand the first PR.\nBypass limit:\nKeep one PR.\nRecommendation:\nSplit."
        }});
        let parsed: RunDoneProposalPayload = serde_json::from_str(
            &validate_payload(ProposalKind::RunDone, &boundary)
                .unwrap()
                .canonical_json,
        )
        .unwrap();
        let question = parsed.question.unwrap();
        assert!(question.answer_type.near_limit_clunky_bypass().is_some());
        assert!(question.text.contains("6 files (20%)"));

        let silent = json!({"outcome":"blocked", "summary":"Slightly over", "question":{
            "answer_type":{"kind":"create_prerequisite_task",
                "name":"Extract the first capability",
                "brief":"Land the first PR.",
                "file_count_bypass":{"files":33,"limit":30}},
            "explanation":"33 files, limit 30."
        }});
        let parsed: RunDoneProposalPayload =
            serde_json::from_str(&validate_payload(ProposalKind::RunDone, &silent).unwrap().canonical_json).unwrap();
        let question = parsed.question.unwrap();
        assert!(question.answer_type.over_limit_split().is_some());
        assert!(question.answer_type.option_labels().is_none());

        let no_split = json!({"outcome":"blocked", "summary":"No coherent split", "question":{
            "answer_type":{"kind":"create_prerequisite_task",
                "name":"",
                "brief":"",
                "file_count_bypass":{"files":48,"limit":30}},
            "explanation":"Context:\nToo tangled.\nWhy no split:\nStorage and protocol share generated types.\nYes:\nKeep one PR.\nNo:\nGo find a split.\nRecommendation:\nYes."
        }});
        let parsed: RunDoneProposalPayload = serde_json::from_str(
            &validate_payload(ProposalKind::RunDone, &no_split)
                .unwrap()
                .canonical_json,
        )
        .unwrap();
        let question = parsed.question.unwrap();
        assert_eq!(
            question.text,
            "This 48-file change (limit 30) has no coherent split. Keep it in one PR?"
        );
        assert!(question.answer_type.no_coherent_split().is_some());
        assert!(question.answer_type.option_labels().is_none());
        let mut missing_why = no_split.clone();
        missing_why["question"]["explanation"] =
            json!("Context:\nToo tangled.\nYes:\nKeep one PR.\nNo:\nFind a split.\nRecommendation:\nYes.");
        assert!(validate_payload(ProposalKind::RunDone, &missing_why).is_err());
    }

    #[test]
    fn create_prerequisite_preserves_explicit_pr_and_accepts_legacy_questions() {
        let mut payload = json!({"outcome":"blocked", "summary":"Need the other PR first", "question":{
            "text":"Create prerequisite",
            "answer_type":{"kind":"create_prerequisite_task", "name":"Different proposed name",
                "brief":"Finish the existing work", "existing_pr":"  https://github.com/acme/widget/pull/9  "},
            "explanation":"The other change is already in review."
        }});
        let canonical = validate_payload(ProposalKind::RunDone, &payload).unwrap();
        let parsed: RunDoneProposalPayload = serde_json::from_str(&canonical.canonical_json).unwrap();
        assert_eq!(
            parsed.question.unwrap().answer_type.existing_prerequisite_refs().1,
            Some("https://github.com/acme/widget/pull/9")
        );
        payload["question"]["answer_type"]["existing_pr"] = json!(" ");
        assert!(validate_payload(ProposalKind::RunDone, &payload).is_err());
        payload["question"]["answer_type"]
            .as_object_mut()
            .unwrap()
            .remove("existing_pr");
        assert!(validate_payload(ProposalKind::RunDone, &payload).is_ok());
    }

    #[test]
    fn link_prerequisite_question_requires_an_id_or_pr_and_owns_its_wording() {
        let payload = json!({"outcome":"blocked", "summary":"Need the other PR first", "question":{
            "text":"Worker wording should be replaced",
            "answer_type":{"kind":"link_prerequisite_task",
                "existing_pr":"  https://github.com/acme/widget/pull/9  "},
            "explanation":"  The other change is already in review.  "
        }});
        let canonical = validate_payload(ProposalKind::RunDone, &payload).unwrap();
        let parsed: RunDoneProposalPayload = serde_json::from_str(&canonical.canonical_json).unwrap();
        let question = parsed.question.unwrap();
        assert_eq!(
            question.text,
            "Wait for the existing work this request names? This task will wait for it."
        );
        assert_eq!(
            question.answer_type,
            boss_protocol::OperatorAnswerType::LinkPrerequisiteTask {
                existing_id: None,
                existing_pr: Some("https://github.com/acme/widget/pull/9".into()),
                work_item_id: String::new(),
                name: String::new(),
                pr_url: None,
            }
        );
        let mut missing = payload.clone();
        missing["question"]["answer_type"]
            .as_object_mut()
            .unwrap()
            .remove("existing_pr");
        assert!(validate_payload(ProposalKind::RunDone, &missing).is_err());
        let resolved = json!({"outcome":"blocked", "summary":"Need the other PR first", "question":{
            "answer_type":{"kind":"link_prerequisite_task",
                "work_item_id":"task_abc",
                "name":"Land the wiring",
                "pr_url":"https://github.com/acme/widget/pull/9"},
            "explanation":"The other change is already in review."
        }});
        let canonical = validate_payload(ProposalKind::RunDone, &resolved).unwrap();
        let parsed: RunDoneProposalPayload = serde_json::from_str(&canonical.canonical_json).unwrap();
        assert_eq!(
            parsed.question.unwrap().text,
            "Wait for 'Land the wiring' (acme/widget#9)? This task will wait for it."
        );
    }

    #[test]
    fn operator_question_rejects_internal_ids_in_user_facing_text() {
        for bad in [
            json!({"outcome":"blocked", "summary":"Needs host update", "question":{
                "text":"Copy script from exec_18ed5ebfcb24f3e8_52 to the Linux hosts?",
                "answer_type":{"kind":"yes_no"},
                "explanation":"Context:\nThe hosts need the script.\nYes:\nResumes.\nNo:\nStops."
            }}),
            json!({"outcome":"blocked", "summary":"Needs host update", "question":{
                "text":"Copy sandbox.sh to the four Linux build hosts?",
                "answer_type":{"kind":"yes_no"},
                "explanation":"Context:\nTask task_abc123 needs the script.\nYes:\nResumes.\nNo:\nStops."
            }}),
            json!({"outcome":"blocked", "summary":"Needs host update", "question":{
                "text":"Copy sandbox.sh to the four Linux build hosts?",
                "answer_type":{"kind":"multiple_choice","choices":["Resume T42","Park it"],"options":[
                    {"label":"Resume T42","disposition":"resume"},
                    {"label":"Park it","disposition":"park"}
                ]},
                "explanation":"Context:\nThe hosts need the script."
            }}),
        ] {
            let err = validate_payload(ProposalKind::RunDone, &bad).unwrap_err();
            assert!(err.iter().any(|e| e.message.contains("internal id")), "{err:?}");
        }

        let with_details = json!({"outcome":"blocked", "summary":"Needs host update", "question":{
            "text":"Copy sandbox.sh to the four Linux build hosts?",
            "answer_type":{"kind":"yes_no"},
            "explanation":"Context:\nThe four Linux build hosts need the sandbox script.\nYes:\nResumes the build.\nNo:\nStops the build.\nRecommendation:\nYes.\nDetails:\nObserved in exec_123 on task_abc (T42)."
        }});
        assert!(validate_payload(ProposalKind::RunDone, &with_details).is_ok());
    }

    #[test]
    fn main_red_claim_validates_shape_and_preserves_canonical_json() {
        let valid = json!({
            "outcome": "blocked",
            "summary": "Reproduces on unmodified main 98d12bff94ab",
            "main_red": {
                "main_commit": "  98d12bff94ab1234  ",
                "check_name": "  bazel-build-test  "
            }
        });
        let canonical = validate_payload(ProposalKind::RunDone, &valid).expect("valid main_red");
        let claim = boss_protocol::run_done_main_red_claim(&canonical.canonical_json).expect("claim preserved");
        assert_eq!(claim.main_commit, "98d12bff94ab1234");
        assert_eq!(claim.check_name, "bazel-build-test");

        // Reject non-blocked outcome, invalid SHA, empty check name, and question combination.
        for bad in [
            json!({
                "outcome": "delivered",
                "summary": "done",
                "main_red": {"main_commit": "98d12bff94ab", "check_name": "bazel-build-test"}
            }),
            json!({
                "outcome": "blocked",
                "summary": "bad sha",
                "main_red": {"main_commit": "not-a-sha", "check_name": "bazel-build-test"}
            }),
            json!({
                "outcome": "blocked",
                "summary": "empty check",
                "main_red": {"main_commit": "98d12bff94ab", "check_name": "   "}
            }),
            json!({
                "outcome": "blocked",
                "summary": "both main_red and question",
                "main_red": {"main_commit": "98d12bff94ab", "check_name": "bazel-build-test"},
                "question": {
                    "text": "Restart?",
                    "answer_type": {"kind": "yes_no"},
                    "explanation": "Context:\nMain is red.\nYes:\nRestart.\nNo:\nStop."
                }
            }),
        ] {
            assert!(
                validate_payload(ProposalKind::RunDone, &bad).is_err(),
                "expected error for {bad}"
            );
        }
    }
}
