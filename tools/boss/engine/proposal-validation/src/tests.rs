//! Tests for per-kind payload validation, rate caps, and idempotency-key
//! derivation.
//!
//! Assertions go payload-in / error-out: what a worker sent and what the
//! engine told it back. Nothing here pins which reader method an arm called
//! or in what order — that is the implementation of a kind's schema, not the
//! contract it owes the worker.

use super::*;
use serde_json::json;

// ── Helpers ─────────────────────────────────────────────────────────────────

fn ok(kind: ProposalKind, payload: Value) -> String {
    match validate_payload(kind, &payload) {
        Ok(validated) => validated.canonical_json,
        Err(errors) => panic!("expected `{kind}` payload to validate, got {errors:?}"),
    }
}

fn errs(kind: ProposalKind, payload: Value) -> Vec<ProposalFieldError> {
    match validate_payload(kind, &payload) {
        Ok(validated) => panic!("expected `{kind}` payload to be rejected, it produced {validated:?}"),
        Err(errors) => errors,
    }
}

/// The message reported for `field`, or a panic naming what was reported
/// instead — so a miss reads as "expected an error on X, got errors on Y"
/// rather than an opaque `None.unwrap()`.
fn message_for(errors: &[ProposalFieldError], field: &str) -> String {
    match errors.iter().find(|e| e.field == field) {
        Some(found) => found.message.clone(),
        None => {
            let reported: Vec<&str> = errors.iter().map(|e| e.field.as_str()).collect();
            panic!("expected a field error on `{field}`, got errors on {reported:?}")
        }
    }
}

fn fields(errors: &[ProposalFieldError]) -> Vec<&str> {
    errors.iter().map(|e| e.field.as_str()).collect()
}

fn valid_payload_for(kind: ProposalKind) -> Value {
    match kind {
        ProposalKind::Attention => json!({"title": "Check this", "body_markdown": "Body."}),
        ProposalKind::EffortEscalation => json!({"requested_level": "large", "reason": "multi-subsystem"}),
        ProposalKind::Blocked => json!({"reason": "bazel E0583 survives clean --expunge"}),
        ProposalKind::DeferredScope => {
            json!({"category": "later", "summary": "third data source", "reason": "needs a pipeline"})
        }
        ProposalKind::FollowupTask => json!({
            "proposed_name": "Add retry to the X client",
            "proposed_description": "Bounded retry with jitter.",
            "rationale": "Observed flakes.",
        }),
        ProposalKind::DesignQuestion => json!({
            "question_type": "yes_no",
            "prompt": "Gate extraction behind a flag?",
            "heading": "rollout",
            "recommendation": "Yes, so the change can be turned off.",
        }),
        ProposalKind::AutomationOutcome => json!({"outcome": "skip", "reason": "repo is clean"}),
        ProposalKind::PrCreated => json!({"pr_url": "https://github.com/o/r/pull/123"}),
        ProposalKind::ProjectPlan => json!({
            "entries": [{
                "title": "Add the storage contract",
                "kind": "project_task",
                "deliverables": ["Persist the validated plan."],
                "likely_changed_files": ["src/storage.rs"],
                "estimated_changed_files": 2,
                "estimated_changed_lines": 200,
                "effort": "small",
                "reasoning": "One reviewable storage seam.",
                "description": "Add the validated plan table.",
            }],
            "edges": [],
        }),
        ProposalKind::ReviewGuide => json!({"body_markdown": "# Guide"}),
        ProposalKind::ReviewReport => json!({
            "batch_id": "rvb_123",
            "target_sha": "head_123",
            "report": {
                "batch_id": "rvb_123",
                "pr_url": "https://github.com/o/r/pull/123",
                "target_sha": "head_123",
                "phase": "pre_merge",
                "summary": "Clean.",
                "coverage": {"files_inspected": [], "files_omitted": [], "limitations": []},
                "findings": [],
            },
        }),
        ProposalKind::ReviewOutcomes => {
            json!({"outcomes":[{"finding_id":"C1","outcome":"not_fixed","reason":"Needs a product decision"}]})
        }
        ProposalKind::ReviewVerdict => json!({
            "batch_id": "rvb_123",
            "verdict": {
                "batch_id": "rvb_123",
                "pr_url": "https://github.com/o/r/pull/123",
                "target_sha": "head_123",
                "phase": "pre_merge",
                "summary": "Clean.",
                "revision_warranted": false,
                "findings": [],
                "contradictions": [],
            },
        }),
        ProposalKind::FindingDisposition => json!({
            "finding_id": "f_1",
            "disposition": "rejected_premise",
            "evidence": "src/lib.rs:42 already guards null",
        }),
        ProposalKind::FindingDecision => json!({
            "question_id": "oq_1",
            "decisions": [{
                "id": "confirmation",
                "title": "Clean up the old revision order?",
                "asking": "PR #4253 makes queued fixes run first come, first served.",
                "wants": "Apply the new order to fixes already queued at upgrade time.",
                "increase": "A one-time cleanup of saved wait links and an upgrade test.",
                "drop": "Only PRs mid-queue during upgrade keep the old order briefly.",
                "choice": "Out of scope: drop",
                "reason": "A temporary ordering difference does not justify rewriting live data.",
            }],
        }),
        ProposalKind::MergeIntentReview => json!({
            "approved_head": "approved",
            "repaired_head": "repaired",
            "comparison_digest": "digest",
            "decision": "needs_review",
            "verdict": "The conflict fix removes a retry.",
            "differences": [{"file": "src/lib.rs", "kind": "behavior_change", "detail": "Removes the retry"}],
            "primary_concern": "The retry is gone.",
            "files": ["src/lib.rs"],
        }),
        ProposalKind::RunDone => json!({"outcome": "delivered", "summary": "opened the PR"}),
        ProposalKind::Wait => json!({"reason": "bazel test still compiling", "duration_secs": 1800}),
        ProposalKind::SupersedeRevision => json!({"revision":"task_revision", "reason":"Unstarted wait"}),
        ProposalKind::Revise => json!({"brief": "Fix the flaky retention fixture"}),
        ProposalKind::Precursor => {
            json!({"name": "Fix the retention fixture on main", "brief": "A stand-alone brief."})
        }
        ProposalKind::Depend | ProposalKind::Undepend => json!({"on": "task_abc123"}),
        ProposalKind::Redispatch => json!({}),
        ProposalKind::ClearSignal => json!({"reason": "merge_conflict"}),
        ProposalKind::ArchiveRevision => json!({"revision": "task_abc123", "reason": "dead; parent PR is green"}),
        ProposalKind::Unblock => json!({}),
    }
}

// ── Every kind has a happy path ─────────────────────────────────────────────

/// Every member of the closed v1 vocabulary must validate from its minimal
/// payload. Driving `ProposalKind::ALL` rather than listing kinds means a
/// newly added kind fails here until it has a schema, instead of silently
/// accepting anything.
#[test]
fn every_kind_validates_its_minimal_payload() {
    for &kind in ProposalKind::ALL {
        let canonical = ok(kind, valid_payload_for(kind));
        assert!(
            serde_json::from_str::<Value>(&canonical).is_ok(),
            "`{kind}` canonical payload must be valid JSON, got {canonical}"
        );
    }
}

/// The canonical form must round-trip back through the kind's payload struct.
/// This is what lets the apply pipeline deserialise a stored row without
/// re-validating it.
#[test]
fn canonical_payloads_deserialize_as_their_payload_struct() {
    let canonical = ok(
        ProposalKind::FollowupTask,
        valid_payload_for(ProposalKind::FollowupTask),
    );
    let parsed: FollowupTaskProposalPayload = serde_json::from_str(&canonical).unwrap();
    assert_eq!(parsed.proposed_name, "Add retry to the X client");
    assert_eq!(parsed.proposed_effort, None);
    assert_eq!(parsed.proposed_work_kind, None);

    let canonical = ok(
        ProposalKind::AutomationOutcome,
        json!({"outcome": "produced_task", "task_id": "task_abc"}),
    );
    let parsed: AutomationOutcomeProposalPayload = serde_json::from_str(&canonical).unwrap();
    assert_eq!(
        parsed,
        AutomationOutcomeProposalPayload::ProducedTask {
            task_id: "task_abc".to_owned()
        }
    );

    let canonical = ok(ProposalKind::ProjectPlan, valid_payload_for(ProposalKind::ProjectPlan));
    let parsed: ProjectPlan = serde_json::from_str(&canonical).unwrap();
    assert_eq!(parsed.entries[0].title, "Add the storage contract");
    assert!(parsed.edges.is_empty());

    let canonical = ok(
        ProposalKind::ReviewReport,
        valid_payload_for(ProposalKind::ReviewReport),
    );
    let parsed: ReviewReportProposalPayload = serde_json::from_str(&canonical).unwrap();
    assert_eq!(parsed.batch_id, "rvb_123");
    assert_eq!(parsed.target_sha, "head_123");
    assert_eq!(parsed.report["batch_id"], "rvb_123");

    let canonical = ok(
        ProposalKind::ReviewVerdict,
        valid_payload_for(ProposalKind::ReviewVerdict),
    );
    let parsed: ReviewVerdictProposalPayload = serde_json::from_str(&canonical).unwrap();
    assert_eq!(parsed.batch_id, "rvb_123");
    assert_eq!(parsed.verdict["batch_id"], "rvb_123");
    assert_eq!(parsed.verdict["revision_warranted"], false);
}

#[test]
fn review_payloads_require_structured_objects() {
    let errors = errs(
        ProposalKind::ReviewReport,
        json!({"batch_id": "rvb_123", "target_sha": "head_123", "report": "not-json"}),
    );
    assert!(message_for(&errors, "report").contains("expected a JSON object"));

    let errors = errs(
        ProposalKind::ReviewVerdict,
        json!({"batch_id": "rvb_123", "verdict": []}),
    );
    assert!(message_for(&errors, "verdict").contains("expected a JSON object"));
}

// ── Shape and unknown-field errors ──────────────────────────────────────────

#[test]
fn non_object_payload_is_rejected_with_a_payload_scoped_error() {
    let errors = errs(ProposalKind::Blocked, json!("just a string"));
    assert!(
        message_for(&errors, "payload").contains("got a string"),
        "the error should name what was sent instead of an object: {errors:?}"
    );
}

/// The typo case the marker seams could not catch: a misspelled field would
/// be silently dropped by serde, producing a row with an empty reason. Here
/// the worker is told both what is missing and what it misspelled.
#[test]
fn misspelled_field_is_reported_as_unknown_alongside_the_missing_one() {
    let errors = errs(ProposalKind::Blocked, json!({"resaon": "typo'd flag"}));
    assert_eq!(message_for(&errors, "reason"), "required field is missing");
    assert!(
        message_for(&errors, "resaon").contains("unknown field for proposal kind `blocked`"),
        "{errors:?}"
    );
}

/// A field that belongs to a *different* kind is unknown here — kinds do not
/// share a payload namespace.
#[test]
fn field_from_another_kind_is_unknown() {
    let errors = errs(
        ProposalKind::Blocked,
        json!({"reason": "stuck", "summary": "belongs to deferred_scope"}),
    );
    assert_eq!(fields(&errors), vec!["summary"]);
}

/// Every complaint arrives in one response, so the worker fixes them all in
/// a single retry rather than one round trip per mistake.
#[test]
fn all_field_errors_are_reported_together() {
    let errors = errs(
        ProposalKind::FollowupTask,
        json!({
            "proposed_name": "",
            "rationale": "why",
            "proposed_effort": "enormous",
            "bogus": 1,
        }),
    );
    let mut reported = fields(&errors);
    reported.sort_unstable();
    assert_eq!(
        reported,
        vec!["bogus", "proposed_description", "proposed_effort", "proposed_name"],
    );
}

#[test]
fn project_plan_rejects_unknown_fields_at_every_level() {
    let mut top = valid_payload_for(ProposalKind::ProjectPlan);
    top["unexpected"] = json!(true);
    assert!(message_for(&errs(ProposalKind::ProjectPlan, top), "payload").contains("unknown field `unexpected`"),);

    let mut entry = valid_payload_for(ProposalKind::ProjectPlan);
    entry["entries"][0]["unexpected"] = json!(true);
    assert!(message_for(&errs(ProposalKind::ProjectPlan, entry), "payload").contains("unknown field `unexpected`"),);

    let mut edge = valid_payload_for(ProposalKind::ProjectPlan);
    edge["edges"] = json!([{"dependent": "A", "prerequisite": "B", "unexpected": true}]);
    assert!(message_for(&errs(ProposalKind::ProjectPlan, edge), "payload").contains("unknown field `unexpected`"),);

    let mut hint = valid_payload_for(ProposalKind::ProjectPlan);
    hint["merge_order_hints"] = json!([{
        "task_a": "A",
        "task_b": "B",
        "reason": "same file",
        "unexpected": true,
    }]);
    assert!(message_for(&errs(ProposalKind::ProjectPlan, hint), "payload").contains("unknown field `unexpected`"),);
}

#[test]
fn project_plan_rejects_missing_required_entry_fields() {
    let mut payload = valid_payload_for(ProposalKind::ProjectPlan);
    payload["entries"][0].as_object_mut().unwrap().remove("reasoning");
    assert!(message_for(&errs(ProposalKind::ProjectPlan, payload), "payload").contains("missing field `reasoning`"),);
}

// ── Per-field rules ─────────────────────────────────────────────────────────

#[test]
fn blank_and_whitespace_only_required_text_is_rejected() {
    assert_eq!(
        message_for(&errs(ProposalKind::Blocked, json!({"reason": "   "})), "reason"),
        "must not be empty"
    );
}

#[test]
fn wrong_json_type_names_the_type_it_got() {
    let errors = errs(ProposalKind::Blocked, json!({"reason": 42}));
    assert_eq!(message_for(&errors, "reason"), "expected a string, got a number");
}

#[test]
fn required_text_over_the_limit_is_rejected() {
    let long = "x".repeat(MAX_SHORT_FIELD_CHARS + 1);
    let errors = errs(ProposalKind::Blocked, json!({"reason": long}));
    assert!(message_for(&errors, "reason").contains("over the"), "{errors:?}");
}

/// Markdown bodies get the looser ceiling — a multi-paragraph attention body
/// well past the short limit must still submit.
#[test]
fn markdown_bodies_use_the_long_limit() {
    let body = "x".repeat(MAX_SHORT_FIELD_CHARS * 2);
    ok(ProposalKind::Attention, json!({"title": "T", "body_markdown": body}));
}

#[test]
fn values_are_trimmed_into_the_canonical_form() {
    let canonical = ok(ProposalKind::Blocked, json!({"reason": "  padded  "}));
    let parsed: BlockedProposalPayload = serde_json::from_str(&canonical).unwrap();
    assert_eq!(parsed.reason, "padded");
}

/// An absent optional and an explicitly-null one are the same thing — a CLI
/// renders an unset flag either way.
#[test]
fn absent_and_null_optionals_are_equivalent() {
    let absent = ok(
        ProposalKind::PrCreated,
        json!({"pr_url": "https://github.com/o/r/pull/1"}),
    );
    let null = ok(
        ProposalKind::PrCreated,
        json!({"pr_url": "https://github.com/o/r/pull/1", "branch": null}),
    );
    assert_eq!(absent, null);
}

/// A blank optional is not the same as an absent one: passing `--branch ""`
/// means the worker meant to say something and got it wrong.
#[test]
fn blank_optional_is_rejected_rather_than_stored_empty() {
    let errors = errs(
        ProposalKind::PrCreated,
        json!({"pr_url": "https://github.com/o/r/pull/1", "branch": "  "}),
    );
    assert_eq!(message_for(&errors, "branch"), "must not be empty");
}

// ── Enum-valued fields ──────────────────────────────────────────────────────

/// The rejection message must list the accepted values, so the worker can
/// fix the call without consulting docs. It comes from `EffortLevel`'s own
/// `FromStr`, so it cannot drift from the type.
#[test]
fn unknown_effort_level_lists_the_accepted_values() {
    let errors = errs(
        ProposalKind::EffortEscalation,
        json!({"requested_level": "enormous", "reason": "why"}),
    );
    let message = message_for(&errors, "requested_level");
    assert!(message.contains("enormous"), "{message}");
    assert!(message.contains("trivial, small, medium, large, max"), "{message}");
}

#[test]
fn every_effort_level_is_accepted_for_escalation() {
    for level in boss_protocol::EffortLevel::ALL {
        ok(
            ProposalKind::EffortEscalation,
            json!({"requested_level": level.as_str(), "reason": "why"}),
        );
    }
}

#[test]
fn unknown_work_kind_lists_the_accepted_values() {
    let mut payload = valid_payload_for(ProposalKind::FollowupTask);
    payload["proposed_work_kind"] = json!("epic");
    let message = message_for(&errs(ProposalKind::FollowupTask, payload), "proposed_work_kind");
    assert!(message.contains("task, chore, project"), "{message}");
}

#[test]
fn design_question_rejects_unknown_type() {
    let mut payload = valid_payload_for(ProposalKind::DesignQuestion);
    payload["question_type"] = json!("maybe");
    let message = message_for(&errs(ProposalKind::DesignQuestion, payload), "question_type");
    assert!(message.contains("yes_no"), "{message}");
}

#[test]
fn design_question_rejects_empty_prompt() {
    let mut payload = valid_payload_for(ProposalKind::DesignQuestion);
    payload["prompt"] = json!("");
    assert_eq!(
        message_for(&errs(ProposalKind::DesignQuestion, payload), "prompt"),
        "must not be empty"
    );
}

#[test]
fn design_question_rejects_multiple_choice_without_choices() {
    let payload = json!({
        "question_type": "multiple_choice",
        "prompt": "One table or two?",
        "heading": "data-model",
        "recommendation": "One table.",
    });
    let message = message_for(&errs(ProposalKind::DesignQuestion, payload), "choices");
    assert!(message.contains("between 2 and 6 choices"), "{message}");
}

#[test]
fn design_question_rejects_prompt_with_choices() {
    let mut payload = valid_payload_for(ProposalKind::DesignQuestion);
    payload["question_type"] = json!("prompt");
    payload["choices"] = json!(["a", "b"]);
    let message = message_for(&errs(ProposalKind::DesignQuestion, payload), "choices");
    assert!(message.contains("only valid for multiple-choice"), "{message}");
}

// ── automation_outcome's tag-dependent field set ────────────────────────────

#[test]
fn automation_outcome_requires_task_id_on_the_produced_task_arm() {
    let errors = errs(ProposalKind::AutomationOutcome, json!({"outcome": "produced_task"}));
    assert_eq!(message_for(&errors, "task_id"), "required field is missing");
}

#[test]
fn automation_outcome_requires_reason_on_the_skip_arm() {
    let errors = errs(ProposalKind::AutomationOutcome, json!({"outcome": "skip"}));
    assert_eq!(message_for(&errors, "reason"), "required field is missing");
}

/// Fields from the arm the worker did *not* choose are unknown — that is how
/// "you said skip but sent a task_id" becomes visible instead of ignored.
#[test]
fn automation_outcome_rejects_the_other_arms_field() {
    let errors = errs(
        ProposalKind::AutomationOutcome,
        json!({"outcome": "skip", "reason": "clean", "task_id": "task_abc"}),
    );
    assert_eq!(fields(&errors), vec!["task_id"]);
}

/// An unreadable tag must report only the tag. Without claiming both arms'
/// keys, the arm-specific fields would pile on as spurious "unknown field"
/// noise and bury the real problem.
#[test]
fn automation_outcome_with_a_bad_tag_reports_only_the_tag() {
    let errors = errs(
        ProposalKind::AutomationOutcome,
        json!({"outcome": "producedtask", "task_id": "task_abc"}),
    );
    assert_eq!(fields(&errors), vec!["outcome"]);
    assert!(
        message_for(&errors, "outcome").contains("produced_task, skip"),
        "{errors:?}"
    );
}

// ── pr_created URL shape ────────────────────────────────────────────────────

#[test]
fn pr_created_rejects_non_canonical_urls() {
    for bad in [
        "https://github.com/o/r/pull/123/files",
        "https://github.com/o/r/issues/123",
        "https://github.example.com/o/r/pull/123",
        "https://github.com/o/r/pull/abc",
        "github.com/o/r/pull/123",
    ] {
        let errors = errs(ProposalKind::PrCreated, json!({"pr_url": bad}));
        assert!(
            message_for(&errors, "pr_url").contains("canonical GitHub pull-request URL"),
            "expected `{bad}` to be rejected for shape, got {errors:?}"
        );
    }
}

#[test]
fn pr_created_accepts_a_canonical_url_with_a_branch() {
    let canonical = ok(
        ProposalKind::PrCreated,
        json!({"pr_url": "https://github.com/spinyfin/mono/pull/1702", "branch": "boss/exec_abc"}),
    );
    let parsed: PrCreatedProposalPayload = serde_json::from_str(&canonical).unwrap();
    assert_eq!(parsed.branch.as_deref(), Some("boss/exec_abc"));
}

// ── attention_kind must not claim an engine-reserved kind ───────────────────

#[test]
fn attention_rejects_engine_reserved_attention_kinds() {
    for reserved in ["worker_escalation", "worker_blocked", "deferred_scope"] {
        let errors = errs(
            ProposalKind::Attention,
            json!({"title": "T", "body_markdown": "B", "attention_kind": reserved}),
        );
        assert!(
            message_for(&errors, "attention_kind").contains(reserved),
            "expected `{reserved}` to be rejected as reserved, got {errors:?}"
        );
    }
}

#[test]
fn attention_accepts_a_non_reserved_attention_kind() {
    let canonical = ok(
        ProposalKind::Attention,
        json!({"title": "T", "body_markdown": "B", "attention_kind": "question"}),
    );
    let parsed: AttentionProposalPayload = serde_json::from_str(&canonical).unwrap();
    assert_eq!(parsed.attention_kind.as_deref(), Some("question"));
}

// ── deferred_scope's summary/reason feed a quoted marker line ───────────────

#[test]
fn deferred_scope_rejects_a_double_quote_in_summary_or_reason() {
    let errors = errs(
        ProposalKind::DeferredScope,
        json!({"category": "later", "summary": "has \"quotes\" in it", "reason": "r"}),
    );
    assert!(message_for(&errors, "summary").contains("double-quote"), "{errors:?}");

    let errors = errs(
        ProposalKind::DeferredScope,
        json!({"category": "later", "summary": "s", "reason": "has \"quotes\" in it"}),
    );
    assert!(message_for(&errors, "reason").contains("double-quote"), "{errors:?}");
}

#[test]
fn deferred_scope_rejects_an_embedded_newline_in_summary_or_reason() {
    let errors = errs(
        ProposalKind::DeferredScope,
        json!({"category": "later", "summary": "line one\nline two", "reason": "r"}),
    );
    assert!(message_for(&errors, "summary").contains("newline"), "{errors:?}");
}

#[test]
fn required_human_setup_requires_blocked_scope_and_complete_instructions() {
    let setup = json!({
        "action": "Enable signing", "nonfunctional_without": "Uploads cannot be signed",
        "human_only_reason": "The account owner exports the key", "steps": ["Export the key"],
        "before_merge": "Export before merge", "completion": "The signing key is configured"
    });
    let mut payload = json!({"category": "blocked", "blocker_kind": "credentials",
        "unblock_condition": "Export signing key", "summary": "Signing setup", "reason": "Owner login required", "human_setup": setup});
    let canonical = ok(ProposalKind::DeferredScope, payload.clone());
    let parsed: DeferredScopeProposalPayload = serde_json::from_str(&canonical).unwrap();
    assert_eq!(parsed.human_setup.unwrap().action, "Enable signing");
    payload["human_setup"]["steps"] = json!([]);
    assert!(message_for(&errs(ProposalKind::DeferredScope, payload.clone()), "human_setup").contains("checklist"));
    payload["human_setup"]["steps"] = json!(["Export the key"]);
    payload["category"] = json!("later");
    assert!(message_for(&errs(ProposalKind::DeferredScope, payload), "human_setup").contains("blocked capability gap"));
}

#[test]
fn deferred_scope_requires_explicit_category_and_validates_blocked_fields() {
    let missing_category = errs(
        ProposalKind::DeferredScope,
        json!({"summary": "s", "reason": "needs access"}),
    );
    assert!(message_for(&missing_category, "category").contains("missing"));

    let unknown_category = errs(
        ProposalKind::DeferredScope,
        json!({"category": "maybe", "summary": "s", "reason": "r"}),
    );
    assert!(
        message_for(&unknown_category, "category").contains("expected one of: later, blocked"),
        "{unknown_category:?}"
    );

    let later_with_blocker = errs(
        ProposalKind::DeferredScope,
        json!({
            "category": "later",
            "blocker_kind": "access",
            "unblock_condition": "grant host access",
            "summary": "s",
            "reason": "r"
        }),
    );
    assert!(message_for(&later_with_blocker, "blocker_kind").contains("blocked"));
    assert!(message_for(&later_with_blocker, "unblock_condition").contains("blocked"));

    let blocked_missing_details = errs(
        ProposalKind::DeferredScope,
        json!({"category": "blocked", "summary": "s", "reason": "r"}),
    );
    assert!(message_for(&blocked_missing_details, "blocker_kind").contains("missing"));
    assert!(message_for(&blocked_missing_details, "unblock_condition").contains("missing"));

    let capability_canonical = ok(
        ProposalKind::DeferredScope,
        json!({
            "category": "blocked",
            "blocker_kind": "hardware/environment",
            "unblock_condition": "Run on a physical macOS GUI session",
            "summary": "verify live restart window interrupt",
            "reason": "headless worker has no GUI session"
        }),
    );
    let parsed: DeferredScopeProposalPayload = serde_json::from_str(&capability_canonical).unwrap();
    assert_eq!(parsed.category, Some(DeferredScopeCategory::Blocked));
    assert_eq!(parsed.blocker_kind, Some(DeferredScopeBlockerKind::HardwareEnvironment));

    let capability_with_question = errs(
        ProposalKind::DeferredScope,
        json!({
            "category": "blocked",
            "blocker_kind": "access",
            "unblock_condition": "Grant Buildkite read access",
            "summary": "s",
            "reason": "r",
            "question": {
                "text": "Grant access?",
                "answer_type": {"kind": "yes_no"},
                "explanation": "Context:\nNeeds access.\nYes:\nGrant.\nNo:\nSkip.\nRecommendation:\nYes."
            }
        }),
    );
    assert!(message_for(&capability_with_question, "question").contains("owner_decision"));

    let owner_decision_missing_question = errs(
        ProposalKind::DeferredScope,
        json!({
            "category": "blocked",
            "blocker_kind": "owner_decision",
            "unblock_condition": "Repo owner selects the retention policy",
            "summary": "s",
            "reason": "r"
        }),
    );
    assert!(message_for(&owner_decision_missing_question, "question").contains("missing"));

    let owner_decision_valid = ok(
        ProposalKind::DeferredScope,
        json!({
            "category": "blocked",
            "blocker_kind": "owner_decision",
            "unblock_condition": "Repo owner selects whether staging writes are permitted",
            "summary": "staging bucket verification",
            "reason": "requires policy choice",
            "question": {
                "text": "Allow staging bucket verification to write sample objects?",
                "answer_type": {"kind": "yes_no"},
                "explanation": "Context:\nVerification needs permission to write sample objects.\nYes:\nWrite to staging.\nNo:\nKeep read-only checks only.\nRecommendation:\nI recommend Yes because staging is isolated."
            }
        }),
    );
    let parsed_decision: DeferredScopeProposalPayload = serde_json::from_str(&owner_decision_valid).unwrap();
    assert!(parsed_decision.question.is_some());
}

#[test]
fn deferred_scope_requires_category() {
    let errors = errs(ProposalKind::DeferredScope, json!({"summary": "s", "reason": "r"}));
    assert!(message_for(&errors, "category").contains("missing"));
}

// ── Rate caps ───────────────────────────────────────────────────────────────

#[test]
fn rate_caps_admit_a_submission_below_both_limits() {
    let counts = ProposalCounts { total: 5, for_kind: 2 };
    assert!(check_rate_caps(ProposalKind::Blocked, counts).is_ok());
}

/// The boundary is "already at the cap" — the Nth submission is admitted and
/// the (N+1)th is not, so the caps mean what they say.
#[test]
fn per_kind_cap_admits_the_last_slot_and_refuses_the_next() {
    let last = ProposalCounts {
        total: 0,
        for_kind: PROPOSAL_CAP_PER_KIND_PER_EXECUTION - 1,
    };
    assert!(check_rate_caps(ProposalKind::Blocked, last).is_ok());

    let over = ProposalCounts {
        total: 0,
        for_kind: PROPOSAL_CAP_PER_KIND_PER_EXECUTION,
    };
    let err = check_rate_caps(ProposalKind::Blocked, over).unwrap_err();
    assert_eq!(err.code, ProposalErrorCode::RateLimited);
    assert!(err.message.contains("blocked"), "{}", err.message);
}

#[test]
fn total_cap_admits_the_last_slot_and_refuses_the_next() {
    let last = ProposalCounts {
        total: PROPOSAL_CAP_TOTAL_PER_EXECUTION - 1,
        for_kind: 0,
    };
    assert!(check_rate_caps(ProposalKind::Attention, last).is_ok());

    let over = ProposalCounts {
        total: PROPOSAL_CAP_TOTAL_PER_EXECUTION,
        for_kind: 0,
    };
    let err = check_rate_caps(ProposalKind::Attention, over).unwrap_err();
    assert_eq!(err.code, ProposalErrorCode::RateLimited);
    assert!(err.message.contains("across all kinds"), "{}", err.message);
}

/// The total cap is checked first: a run that is over both should hear about
/// the whole-budget exhaustion, not a single kind's.
#[test]
fn total_cap_is_reported_ahead_of_the_per_kind_cap() {
    let counts = ProposalCounts {
        total: PROPOSAL_CAP_TOTAL_PER_EXECUTION,
        for_kind: PROPOSAL_CAP_PER_KIND_PER_EXECUTION,
    };
    let err = check_rate_caps(ProposalKind::Blocked, counts).unwrap_err();
    assert!(err.message.contains("across all kinds"), "{}", err.message);
}

// ── Idempotency-key derivation ──────────────────────────────────────────────

/// Identical content must derive an identical key — that is what makes a
/// retried `boss propose` replay onto the existing row instead of duplicating.
#[test]
fn identical_content_derives_the_same_key() {
    let canonical = ok(ProposalKind::Blocked, json!({"reason": "stuck"}));
    assert_eq!(
        derive_idempotency_key("exec_1", ProposalKind::Blocked, &canonical),
        derive_idempotency_key("exec_1", ProposalKind::Blocked, &canonical),
    );
}

/// Whitespace differences must not produce a different key: canonicalisation
/// trims first, so `--reason " stuck"` replays onto `--reason "stuck"`.
#[test]
fn incidental_whitespace_does_not_change_the_key() {
    let tidy = ok(ProposalKind::Blocked, json!({"reason": "stuck"}));
    let padded = ok(ProposalKind::Blocked, json!({"reason": "  stuck  "}));
    assert_eq!(
        derive_idempotency_key("exec_1", ProposalKind::Blocked, &tidy),
        derive_idempotency_key("exec_1", ProposalKind::Blocked, &padded),
    );
}

#[test]
fn different_content_kind_or_execution_derives_a_different_key() {
    let stuck = ok(ProposalKind::Blocked, json!({"reason": "stuck"}));
    let other = ok(ProposalKind::Blocked, json!({"reason": "different"}));
    let base = derive_idempotency_key("exec_1", ProposalKind::Blocked, &stuck);

    assert_ne!(base, derive_idempotency_key("exec_1", ProposalKind::Blocked, &other));
    assert_ne!(base, derive_idempotency_key("exec_2", ProposalKind::Blocked, &stuck));
    assert_ne!(base, derive_idempotency_key("exec_1", ProposalKind::Attention, &stuck));
}

/// Derived keys live in their own namespace, so a worker-chosen
/// `--idempotency-key` can never collide with one the engine derived —
/// [`validate_caller_idempotency_key`] is what rejects a caller key that
/// tries to land in it.
#[test]
fn derived_keys_are_namespaced_by_prefix_and_kind() {
    let canonical = ok(ProposalKind::Blocked, json!({"reason": "stuck"}));
    let key = derive_idempotency_key("exec_1", ProposalKind::Blocked, &canonical);
    assert!(key.starts_with("auto:blocked:"), "{key}");
}

#[test]
fn caller_idempotency_key_rejects_the_derived_prefix() {
    let err = validate_caller_idempotency_key("auto:blocked:deadbeef").unwrap_err();
    assert_eq!(err.field, "idempotency_key");
}

#[test]
fn caller_idempotency_key_rejects_over_length() {
    let key = "a".repeat(MAX_SHORT_FIELD_CHARS + 1);
    let err = validate_caller_idempotency_key(&key).unwrap_err();
    assert_eq!(err.field, "idempotency_key");
}

#[test]
fn caller_idempotency_key_accepts_a_normal_key() {
    validate_caller_idempotency_key("my-custom-key").unwrap();
}

// ── review_verdict's deep-validation branches ───────────────────────────────

/// A `verdict` that fails to deserialize as `SupervisorVerdict` (rather than
/// merely not being a JSON object) must be reported on the `verdict` field
/// itself, naming the schema it does not match.
#[test]
fn review_verdict_rejects_a_verdict_that_does_not_match_the_supervisor_schema() {
    let errors = errs(
        ProposalKind::ReviewVerdict,
        json!({"batch_id": "rvb_123", "verdict": {"batch_id": "rvb_123"}}),
    );
    assert!(
        message_for(&errors, "verdict").contains("supervisor verdict schema"),
        "{errors:?}"
    );
}

/// The verdict's own `batch_id` must match the payload's top-level
/// `batch_id` — a mismatch is exactly the identity confusion
/// `apply_review_verdict` also guards against later in the pipeline.
#[test]
fn review_verdict_rejects_a_verdict_batch_id_mismatch() {
    let mut payload = valid_payload_for(ProposalKind::ReviewVerdict);
    payload["verdict"]["batch_id"] = json!("rvb_other");
    let errors = errs(ProposalKind::ReviewVerdict, payload);
    assert_eq!(message_for(&errors, "verdict.batch_id"), "must match `batch_id`");
}

fn verdict_finding(id: Option<&str>, sources: Value) -> Value {
    let mut finding = json!({
        "severity": "high",
        "category": "correctness",
        "confidence": "high",
        "file": "src/lib.rs",
        "title": "A finding",
        "detail": "Something concrete.",
        "sources": sources,
    });
    if let Some(id) = id {
        finding["id"] = json!(id);
    }
    finding
}

/// A finding with an empty `sources` list is structurally unattributed —
/// this must be rejected rather than left to prompt discipline, per the PR's
/// "semantic dedup is structural, not just a prompt instruction" design.
#[test]
fn review_verdict_rejects_a_finding_with_no_sources() {
    let mut payload = valid_payload_for(ProposalKind::ReviewVerdict);
    payload["verdict"]["findings"] = json!([verdict_finding(Some("C1"), json!([]))]);
    let errors = errs(ProposalKind::ReviewVerdict, payload);
    assert!(
        message_for(&errors, "verdict.findings[0].sources").contains("at least one leaf finding id"),
        "{errors:?}"
    );
}

/// New submissions must give every consolidated finding an id; only stored
/// legacy rows (which never pass through here again) may lack one.
#[test]
fn review_verdict_rejects_a_finding_with_no_id() {
    let mut payload = valid_payload_for(ProposalKind::ReviewVerdict);
    payload["verdict"]["findings"] = json!([verdict_finding(None, json!(["claude-1"]))]);
    let errors = errs(ProposalKind::ReviewVerdict, payload);
    assert!(
        message_for(&errors, "verdict.findings[0].id").contains("is required"),
        "{errors:?}"
    );
}

#[test]
fn review_verdict_rejects_duplicate_ids_and_repeated_citations() {
    let mut payload = valid_payload_for(ProposalKind::ReviewVerdict);
    payload["verdict"]["findings"] = json!([
        verdict_finding(Some("C1"), json!(["claude-1"])),
        verdict_finding(Some("C1"), json!(["codex-1", "codex-1"])),
    ]);
    payload["verdict"]["rejected"] = json!([
        {"leaf_finding_id": "claude-2", "reason": "not real"},
        {"leaf_finding_id": "claude-2", "reason": "still not real"},
    ]);
    let errors = errs(ProposalKind::ReviewVerdict, payload);
    assert!(
        message_for(&errors, "verdict.findings[1].id").contains("duplicate"),
        "{errors:?}"
    );
    assert!(
        message_for(&errors, "verdict.findings[1].sources").contains("more than once"),
        "{errors:?}"
    );
    assert!(
        message_for(&errors, "verdict.rejected[1].leaf_finding_id").contains("more than once"),
        "{errors:?}"
    );
}

#[test]
fn review_verdict_accepts_ids_sources_and_rejected_dispositions() {
    let mut payload = valid_payload_for(ProposalKind::ReviewVerdict);
    payload["verdict"]["findings"] = json!([verdict_finding(Some("C1"), json!(["claude-1", "codex-1"]))]);
    payload["verdict"]["rejected"] = json!([{"leaf_finding_id": "codex-2", "reason": "Re-read: not a defect."}]);
    let canonical = validate_payload(ProposalKind::ReviewVerdict, &payload)
        .expect("valid")
        .canonical_json;
    let canonical: Value = serde_json::from_str(&canonical).unwrap();
    assert_eq!(canonical["verdict"]["findings"][0]["id"], "C1");
    assert_eq!(canonical["verdict"]["rejected"][0]["leaf_finding_id"], "codex-2");
}

/// A contradiction with fewer than two positions cannot represent a genuine
/// disagreement — this is the same structural guarantee as `sources`, on the
/// other new collection.
#[test]
fn review_verdict_rejects_a_contradiction_with_fewer_than_two_positions() {
    let mut payload = valid_payload_for(ProposalKind::ReviewVerdict);
    payload["verdict"]["contradictions"] = json!([{
        "file": "src/lib.rs",
        "description": "Only one side recorded.",
        "positions": [{"role": "claude", "claim": "It was removed."}],
        "resolution": "Unresolved.",
    }]);
    let errors = errs(ProposalKind::ReviewVerdict, payload);
    assert!(
        message_for(&errors, "verdict.contradictions[0].positions").contains("at least two positions"),
        "{errors:?}"
    );
}

// ── run_done ────────────────────────────────────────────────────────────────

#[test]
fn review_verdict_winner_must_be_a_position_but_legacy_grok_stays_readable() {
    let mut payload = valid_payload_for(ProposalKind::ReviewVerdict);
    payload["verdict"]["contradictions"] = json!([{
        "file": "src/lib.rs", "description": "Disagreement", "resolution": "Checked source",
        "positions": [{"role": "claude", "claim": "safe"}, {"role": "codex", "claim": "unsafe"}],
        "resolved_in_favor_of": "grok",
    }]);
    let errors = errs(ProposalKind::ReviewVerdict, payload.clone());
    assert!(
        message_for(&errors, "verdict.contradictions[0].resolved_in_favor_of").contains("represented in positions")
    );
    payload["verdict"]["contradictions"][0]["positions"][1]["role"] = json!("grok");
    assert!(validate_payload(ProposalKind::ReviewVerdict, &payload).is_ok());
}

/// The declaration's outcome is a closed vocabulary and the rejection must
/// name it, because a worker that guesses `--outcome finished` needs to be
/// able to fix the call from the error alone. The message comes from
/// `RunDoneOutcome`'s own `FromStr`, so it cannot drift from the type.
#[test]
fn run_done_rejects_an_outcome_outside_the_closed_vocabulary() {
    let errors = errs(
        ProposalKind::RunDone,
        json!({"outcome": "finished", "summary": "all good"}),
    );
    let message = message_for(&errors, "outcome");
    assert!(
        message.contains("delivered") && message.contains("no_changes_needed") && message.contains("blocked"),
        "the rejection must enumerate the accepted outcomes: {message}"
    );
}

/// `summary` is required, not optional: a declaration with no prose is the
/// information vacuum the whole kind exists to fill, so it must fail at
/// submission rather than store an empty row.
#[test]
fn run_done_requires_a_summary() {
    let errors = errs(ProposalKind::RunDone, json!({"outcome": "delivered"}));
    assert!(
        fields(&errors).contains(&"summary"),
        "a declaration with no summary must be rejected: {errors:?}"
    );
}

#[test]
fn run_done_rejects_oversized_blocked_command_evidence() {
    let long_command = "x".repeat(MAX_SHORT_FIELD_CHARS + 1);
    let command_errors = errs(
        ProposalKind::RunDone,
        json!({
            "outcome": "blocked",
            "summary": "verification could not run",
            "blocked_command_evidence": {
                "command": long_command,
                "exit_code": 1,
                "output": "error"
            }
        }),
    );
    assert!(
        message_for(&command_errors, "blocked_command_evidence.command").contains("over the"),
        "{command_errors:?}"
    );
    let long_output = "y".repeat(MAX_LONG_FIELD_CHARS + 1);
    let output_errors = errs(
        ProposalKind::RunDone,
        json!({
            "outcome": "blocked",
            "summary": "verification could not run",
            "blocked_command_evidence": {
                "command": "bazel test //tools/boss/engine/...",
                "exit_code": 1,
                "output": long_output
            }
        }),
    );
    assert!(
        message_for(&output_errors, "blocked_command_evidence.output").contains("over the"),
        "{output_errors:?}"
    );
}

#[test]
fn wait_rejects_duration_above_the_per_declaration_cap() {
    let errors = errs(
        ProposalKind::Wait,
        json!({"reason": "bazel", "duration_secs": WAIT_MAX_DURATION_SECS + 1}),
    );
    assert!(
        message_for(&errors, "duration_secs").contains("must be between"),
        "{errors:?}"
    );
}

#[test]
fn wait_rejects_zero_and_non_integer_duration() {
    let zero = errs(ProposalKind::Wait, json!({"reason": "bazel", "duration_secs": 0}));
    assert!(
        message_for(&zero, "duration_secs").contains("must be between"),
        "{zero:?}"
    );
    let as_string = errs(ProposalKind::Wait, json!({"reason": "bazel", "duration_secs": "30m"}));
    assert!(
        message_for(&as_string, "duration_secs").contains("expected a non-negative integer"),
        "{as_string:?}"
    );
}

#[test]
fn wait_accepts_optional_waiting_on() {
    let canonical = ok(
        ProposalKind::Wait,
        json!({"reason": "bazel test", "duration_secs": 1800, "waiting_on": "pid:12"}),
    );
    let parsed: WaitProposalPayload = serde_json::from_str(&canonical).unwrap();
    assert_eq!(parsed.waiting_on.as_deref(), Some("pid:12"));
    assert_eq!(parsed.duration_secs, 1800);
}

// ── Progression verbs ───────────────────────────────────────────────────────

#[test]
fn progression_verbs_report_missing_malformed_and_unknown_fields() {
    let supersede = errs(
        ProposalKind::SupersedeRevision,
        json!({"revision":"task_revision", "reason":" "}),
    );
    assert!(supersede.iter().any(|e| e.field == "reason"));
    let revise = errs(ProposalKind::Revise, json!({"briefing": "x"}));
    assert!(
        revise
            .iter()
            .any(|e| e.field == "brief" && e.message.contains("missing"))
    );
    assert!(
        revise
            .iter()
            .any(|e| e.field == "briefing" && e.message.contains("unknown field"))
    );

    let two_lines = errs(ProposalKind::Precursor, json!({"name": "one\ntwo", "brief": "b"}));
    assert!(
        two_lines
            .iter()
            .any(|e| e.field == "name" && e.message.contains("single line"))
    );
    let long = errs(
        ProposalKind::Precursor,
        json!({"name": "n".repeat(MAX_PREREQUISITE_NAME_CHARS + 1), "brief": "b"}),
    );
    assert!(long.iter().any(|e| e.field == "name"));

    for kind in [ProposalKind::Depend, ProposalKind::Undepend] {
        for bad in ["", "   ", "not an id", "42", "T", "Tx1", "task_a b"] {
            assert!(!errs(kind, json!({"on": bad})).is_empty(), "{kind} accepted `{bad}`");
        }
        let short = format!("T{}", 7);
        for good in ["task_abc", "task_123", short.as_str()] {
            ok(kind, json!({"on": good}));
        }
    }

    let reason = errs(ProposalKind::ClearSignal, json!({"reason": "worker_failed"}));
    assert!(
        reason
            .iter()
            .any(|e| e.field == "reason" && e.message.contains("merge_conflict"))
    );
    for good in ["merge_conflict", "ci_failure", "ci_failure_exhausted"] {
        ok(ProposalKind::ClearSignal, json!({"reason": good}));
    }

    assert!(
        errs(ProposalKind::ArchiveRevision, json!({"revision": "task_x"}))
            .iter()
            .any(|e| e.field == "reason")
    );
    assert!(
        errs(ProposalKind::Unblock, json!({"why": "x"}))
            .iter()
            .any(|e| e.field == "why")
    );
    assert!(
        errs(ProposalKind::Redispatch, json!({"brief_addendum": "  "}))
            .iter()
            .any(|e| e.field == "brief_addendum")
    );
    assert!(
        ok(
            ProposalKind::Redispatch,
            json!({"brief_addendum": "  The blocker is stale.  "})
        )
        .contains("The blocker is stale.")
    );
}

#[test]
fn done_criterion_accompanies_only_a_question_and_is_canonicalized() {
    let question =
        json!({"text": "Merge it?", "answer_type": {"kind": "yes_no"}, "explanation": "Merging is human-only."});
    let with = |criterion: serde_json::Value| json!({"outcome": "blocked", "summary": "Needs the owner", "question": question, "criterion": criterion});
    // The brief teaches numbers; the stored form is the name.
    let canonical = ok(ProposalKind::RunDone, with(json!("1")));
    let named = ok(ProposalKind::RunDone, with(json!("human_only_action")));
    assert_eq!(canonical, named);
    assert_eq!(
        boss_protocol::run_done_question_criterion(&canonical),
        Some(boss_protocol::ProgressionQuestionCriterion::HumanOnlyAction)
    );
    // Still decodes as the typed payload, so readers that predate it are unaffected.
    assert!(
        serde_json::from_str::<RunDoneProposalPayload>(&canonical)
            .unwrap()
            .question
            .is_some()
    );

    assert!(!errs(ProposalKind::RunDone, with(json!("5"))).is_empty());
    let no_question = errs(
        ProposalKind::RunDone,
        json!({"outcome": "blocked", "summary": "stuck", "criterion": "3"}),
    );
    assert!(no_question.iter().any(|e| e.field == "criterion"));
    // No criterion, no key.
    assert_eq!(
        boss_protocol::run_done_question_criterion(&ok(
            ProposalKind::RunDone,
            valid_payload_for(ProposalKind::RunDone)
        )),
        None
    );
    // A different criterion is a different submission.
    assert_ne!(ok(ProposalKind::RunDone, with(json!("2"))), canonical);
}

#[test]
fn run_done_superseded_by_accepts_pr_references_only_on_delivered() {
    for pr_ref in [
        "https://github.com/spinyfin/mono/pull/2977",
        "spinyfin/mono#2977",
        "#2977",
        "2977",
    ] {
        let canonical = ok(
            ProposalKind::RunDone,
            json!({
                "outcome": "delivered",
                "summary": "closed #2927 as superseded",
                "superseded_by": pr_ref,
            }),
        );
        let parsed: RunDoneProposalPayload = serde_json::from_str(&canonical).unwrap();
        assert_eq!(parsed.superseded_by.as_deref(), Some(pr_ref));
    }

    for invalid_outcome in ["blocked", "no_changes_needed"] {
        let errors = errs(
            ProposalKind::RunDone,
            json!({
                "outcome": invalid_outcome,
                "summary": "superseded",
                "superseded_by": "#2977",
            }),
        );
        assert!(
            errors.iter().any(|e| e.field == "superseded_by"),
            "expected superseded_by error for outcome={invalid_outcome}, got {errors:?}"
        );
    }

    for invalid_ref in ["", "   ", "#0", "0", "not a pr", "foo/bar/baz#1", "https://example.com"] {
        let errors = errs(
            ProposalKind::RunDone,
            json!({
                "outcome": "delivered",
                "summary": "closed",
                "superseded_by": invalid_ref,
            }),
        );
        assert!(
            errors.iter().any(|e| e.field == "superseded_by"),
            "expected superseded_by error for ref={invalid_ref:?}, got {errors:?}"
        );
    }

    let blocked_canonical = ok(
        ProposalKind::RunDone,
        json!({
            "outcome": "blocked",
            "summary": "asking to close PR #2927 as superseded by #2977",
            "superseded_by": "#2977",
            "question": {
                "text": "Close PR #2927 as superseded by #2977?",
                "answer_type": {"kind": "yes_no"},
                "explanation": "Context:\nPR #2977 supersedes #2927.\nYes:\nClose #2927.\nNo:\nKeep #2927.\nRecommendation:\nYes."
            }
        }),
    );
    let parsed: RunDoneProposalPayload = serde_json::from_str(&blocked_canonical).unwrap();
    assert_eq!(parsed.superseded_by.as_deref(), Some("#2977"));
}
#[test]
fn finding_disposition_accepts_checkable_evidence_and_rejects_uncheckable_or_missing() {
    for (disposition, evidence) in [
        (
            "rejected_premise",
            "src/lib.rs:42 already returns early when input is None",
        ),
        (
            "not_reproducible",
            "Ran `bazel test //tools/boss/engine/work-db:...` and it passed",
        ),
        (
            "already_handled",
            "The brief explicitly says \"left unused here\" for this column",
        ),
        ("rejected_premise", "Guard is already present in `apply_in_transaction`"),
        (
            "scope_disposition",
            "The work was already landed by mono#3780, see `apply_in_transaction`",
        ),
    ] {
        let canonical = ok(
            ProposalKind::FindingDisposition,
            json!({
                "finding_id": "f_1",
                "disposition": disposition,
                "evidence": evidence,
            }),
        );
        let parsed: boss_protocol::FindingDispositionProposalPayload = serde_json::from_str(&canonical).unwrap();
        assert_eq!(parsed.finding_id, "f_1");
        assert_eq!(parsed.disposition.as_str(), disposition);
        assert_eq!(parsed.evidence, evidence);
    }

    // Missing evidence
    let missing_errs = errs(
        ProposalKind::FindingDisposition,
        json!({
            "finding_id": "f_1",
            "disposition": "rejected_premise",
        }),
    );
    assert!(
        missing_errs.iter().any(|e| e.field == "evidence"),
        "expected evidence error when omitted, got {missing_errs:?}"
    );

    // Blank or uncheckable evidence
    for bad_evidence in [
        "",
        "   ",
        "I checked the code and it is already fine.",
        "This finding is wrong and does not apply here.",
        "Checked at 10:30 and could not see the issue.",
        "Empty backticks `` are not checkable.",
        "Tiny quote \"ab\" is not a passage.",
    ] {
        let bad_errs = errs(
            ProposalKind::FindingDisposition,
            json!({
                "finding_id": "f_1",
                "disposition": "rejected_premise",
                "evidence": bad_evidence,
            }),
        );
        assert!(
            bad_errs.iter().any(|e| e.field == "evidence"),
            "expected evidence error for {bad_evidence:?}, got {bad_errs:?}"
        );
    }

    // Invalid disposition
    let bad_disp = errs(
        ProposalKind::FindingDisposition,
        json!({
            "finding_id": "f_1",
            "disposition": "wont_fix",
            "evidence": "src/lib.rs:10",
        }),
    );
    assert!(
        bad_disp.iter().any(|e| e.field == "disposition"),
        "expected disposition error, got {bad_disp:?}"
    );
}

#[test]
fn done_answer_actions_bind_a_change_to_an_answer_of_the_question() {
    let yes_no =
        json!({"text": "Skip the build-fix?", "answer_type": {"kind": "yes_no"}, "explanation": "Context:\nc"});
    let with = |question: &serde_json::Value, actions: serde_json::Value| {
        json!({"outcome": "blocked", "summary": "Needs the owner", "question": question, "criterion": "2",
               "answer_actions": actions})
    };
    let revision = format!("T{}", 12);
    let archive = {
        let revision = revision.clone();
        move |answer: &str| json!({"answer": answer, "action": {"kind": "archive_revision", "revision": revision.clone()}})
    };

    // Stored beside the typed payload, with `Yes` folded to its canonical spelling.
    let canonical = ok(ProposalKind::RunDone, with(&yes_no, json!([archive("Yes")])));
    assert_eq!(
        canonical,
        ok(ProposalKind::RunDone, with(&yes_no, json!([archive("yes")])))
    );
    let stored = boss_protocol::run_done_answer_actions(&canonical).unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].answer, "yes");
    assert_eq!(
        stored[0].action,
        boss_protocol::OwnerAction::ArchiveRevision {
            revision: revision.clone()
        }
    );
    // The criterion and the typed payload are still readable.
    assert!(boss_protocol::run_done_question_criterion(&canonical).is_some());
    assert!(serde_json::from_str::<RunDoneProposalPayload>(&canonical).is_ok());
    // Binding a different change is a different submission; binding none adds no key.
    let start = json!([{"answer": "yes", "action": {"kind": "start", "item": revision}}]);
    assert_ne!(ok(ProposalKind::RunDone, with(&yes_no, start)), canonical);
    assert!(!ok(ProposalKind::RunDone, with(&yes_no, json!([]))).contains("answer_actions"));

    let field = boss_protocol::ANSWER_ACTIONS_KEY;
    let refused = |payload: serde_json::Value| errs(ProposalKind::RunDone, payload).iter().any(|e| e.field == field);
    // An answer the question does not offer, two changes for one answer, a
    // malformed id, an unknown change, and a change with no question.
    assert!(refused(with(&yes_no, json!([archive("maybe")]))));
    assert!(refused(with(&yes_no, json!([archive("yes"), archive("YES")]))));
    assert!(refused(with(
        &yes_no,
        json!([{"answer": "yes", "action": {"kind": "start", "item": "the build fix"}}])
    )));
    assert!(refused(with(
        &yes_no,
        json!([{"answer": "yes", "action": {"kind": "delete", "item": format!("T{}", 12)}}])
    )));
    assert!(refused(
        json!({"outcome": "blocked", "summary": "stuck", "answer_actions": [archive("yes")]})
    ));

    // A multiple-choice question binds by option label.
    let choices = json!({"text": "Which first?", "explanation": "Context:\nc",
    "answer_type": {"kind": "multiple_choice",
                    "choices": ["Skip the build-fix", "Run it first"],
                    "options": [
                        {"label": "Skip the build-fix", "disposition": "resume"},
                        {"label": "Run it first", "disposition": "resume"}
                    ]}});
    let bound = ok(
        ProposalKind::RunDone,
        with(&choices, json!([archive("Skip the build-fix")])),
    );
    assert_eq!(
        boss_protocol::run_done_answer_actions(&bound).unwrap()[0].answer,
        "Skip the build-fix"
    );
    assert!(refused(with(&choices, json!([archive("yes")]))));
}

#[test]
fn done_choice_that_speaks_as_the_person_answering_is_refused() {
    let with = |labels: &[&str]| {
        let options: Vec<serde_json::Value> = labels
            .iter()
            .map(|label| json!({"label": label, "disposition": "resume"}))
            .collect();
        json!({"outcome": "blocked", "summary": "Needs a decision",
               "question": {"text": "Which first?", "explanation": "Context:\nc",
                            "answer_type": {"kind": "multiple_choice", "choices": labels, "options": options}}})
    };
    let refused = errs(
        ProposalKind::RunDone,
        with(&["I will delete the cancelled row now", "Start the cancelled build-fix"]),
    );
    assert!(
        refused
            .iter()
            .any(|e| e.field == "question.answer_type.choices" && e.message.contains("speaks as the person answering")),
        "{refused:?}"
    );
    // Options that name what happens are fine, whatever they start with.
    ok(
        ProposalKind::RunDone,
        with(&["Ignore the failure", "Start the cancelled build-fix"]),
    );
}

#[test]
fn merge_intent_review_reports_every_wrong_field_and_accepts_an_empty_concern() {
    let valid = valid_payload_for(ProposalKind::MergeIntentReview);
    ok(ProposalKind::MergeIntentReview, valid.clone());

    let mut clean = valid.clone();
    clean["decision"] = json!("equivalent");
    clean["differences"] = json!([]);
    clean["primary_concern"] = json!("");
    ok(ProposalKind::MergeIntentReview, clean);

    let mut wrong = valid;
    wrong["decision"] = json!("approved");
    wrong["differences"] = json!([{"file": "src/lib.rs", "kind": "cosmetic", "detail": "x"}]);
    wrong["files"] = json!([1]);
    wrong["extra_top"] = json!(1);
    wrong.as_object_mut().unwrap().remove("primary_concern");
    wrong.as_object_mut().unwrap().remove("repaired_head");
    let field_errors = errs(ProposalKind::MergeIntentReview, wrong);
    for expected in [
        "decision",
        "differences[0]",
        "files[0]",
        "extra_top",
        "primary_concern",
        "repaired_head",
    ] {
        assert!(
            field_errors.iter().any(|e| e.field == expected),
            "missing {expected} in {field_errors:?}"
        );
    }
}

#[test]
fn finding_decision_collects_field_errors_for_missing_blank_unknown_and_duplicate_ids() {
    let valid = valid_payload_for(ProposalKind::FindingDecision);
    ok(ProposalKind::FindingDecision, valid.clone());

    let empty = errs(
        ProposalKind::FindingDecision,
        json!({"question_id": "oq_1", "decisions": [], "extra_top": 1}),
    );
    assert!(empty.iter().any(|e| e.field == "decisions"), "{empty:?}");
    assert!(empty.iter().any(|e| e.field == "extra_top"), "{empty:?}");

    let mut bad_entry = valid["decisions"][0].clone();
    bad_entry["title"] = json!("   ");
    bad_entry.as_object_mut().unwrap().remove("asking");
    bad_entry["unexpected"] = json!("x");
    let mut dup_entry = valid["decisions"][0].clone();
    dup_entry["title"] = json!("Second copy");
    let field_errors = errs(
        ProposalKind::FindingDecision,
        json!({"question_id": "oq_1", "decisions": [bad_entry, dup_entry]}),
    );
    for expected in [
        "decisions[0].title",
        "decisions[0].asking",
        "decisions[0].unexpected",
        "decisions[1].id",
    ] {
        assert!(
            field_errors.iter().any(|e| e.field == expected),
            "missing {expected} in {field_errors:?}"
        );
    }
}
