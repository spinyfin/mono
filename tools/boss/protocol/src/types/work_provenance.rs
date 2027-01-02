//! Structured work-item provenance: one engine-owned explanation of who or what
//! created a work item, when, why, and typed references to its source(s).
//!
//! All fields use additive serde defaults so older clients ignore the object
//! safely and newer clients render clickable sources and local times without
//! parsing prose or guessing from mutable fields like `last_status_actor`.

use serde::{Deserialize, Serialize};

use super::common::is_false;
use super::creation_trigger::CreationTrigger;

/// High-level classification of who or what created a work item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkProvenanceCreatorKind {
    /// Created by a person with the `boss` or `bossctl` CLI, outside the coordinator.
    HumanCli,
    /// Created by a person in the macOS application.
    HumanApp,
    /// Revision requested by a person in a GitHub PR comment.
    HumanPrComment,
    /// Interactive coordinator session (native chat or terminal coordinator).
    CoordinatorChat,
    /// Running Boss worker/agent process via CLI or RPC.
    Worker,
    /// Unattended background coordinator (bug filing, follow-up triage, or
    /// audited gatekeeper mutation).
    BackgroundCoordinator,
    /// Scheduled or event-driven automation triage.
    Automation,
    /// Automated PR review (pre-merge, post-merge, or scope decision).
    PrReview,
    /// Automatic CI-failure remediation.
    CiFix,
    /// Automatic merge-conflict resolution or conflict recovery.
    MergeConflict,
    /// Accepted follow-up work item (attention group or worker proposal).
    Followup,
    /// Prerequisite split created for a change exceeding the file-count limit.
    FileLimitSplit,
    /// Owner-approved prerequisite split.
    Prerequisite,
    /// Follow-up created from a worker's declared deferred scope.
    DeferredScope,
    /// Work item graduated from an idea.
    IdeaGraduation,
    /// Revision or chore spawned from document or review-guide comments.
    DocComment,
    /// Work item spawned by actioning an attention group (human-requested
    /// revision or seeded design task).
    Attention,
    /// Imported from an external issue tracker.
    ExternalTracker,
    /// Created by a progression run for a stuck work item.
    Progression,
    /// Feature-flag cleanup chore.
    FlagCleanup,
    /// Ordinary automatic engine work (project design seed, postmortem, etc.).
    EngineAuto,
    /// Origin was not recorded (legacy row) or is unavailable; never guessed.
    LegacyUnknown,
}

/// How the engine obtained the provenance record.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkProvenanceAvailability {
    /// Directly recorded at creation time or carried by an explicit structured stamp.
    #[default]
    Recorded,
    /// Reconstructed from durable structured audit/action records (e.g. legacy
    /// `gatekeeper_actions` or `task_status_audit` entries).
    Recovered,
    /// Row predates provenance capture (`created_via = "unknown"`).
    Legacy,
    /// Referenced source could not be resolved or was deleted/missing.
    Unavailable,
}

impl WorkProvenanceAvailability {
    pub fn is_recorded(&self) -> bool {
        matches!(self, Self::Recorded)
    }
}

/// Typed reference to an entity that caused or produced a work item.
///
/// Clients can link directly to each variant without parsing prose or URLs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WorkProvenanceSource {
    /// Another Boss work item (parent task, origin task, handled item, etc.).
    WorkItem {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        short_id: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        product_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        product_slug: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "is_false")]
        unavailable: bool,
    },
    /// A Boss project the work item was created for.
    Project {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        product_id: Option<String>,
        #[serde(default, skip_serializing_if = "is_false")]
        unavailable: bool,
    },
    /// A GitHub pull request associated with the creation.
    PullRequest {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        number: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        repo: Option<String>,
    },
    /// Human feedback that requested a revision.
    PrComment { url: String, comment_id: String },
    /// A background coordinator gatekeeper / digest event, together with the
    /// work item the coordinator was handling when it acted.
    DigestEvent {
        event_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        trigger_kind: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        handled_work_item_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        handled_work_item_short_id: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        handled_work_item_product_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        handled_work_item_name: Option<String>,
        #[serde(default, skip_serializing_if = "is_false")]
        handled_work_item_unavailable: bool,
    },
    /// An automation definition that produced the work item.
    Automation {
        automation_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "is_false")]
        unavailable: bool,
    },
    /// A PR review batch or verdict that spawned a revision or follow-up.
    ReviewBatch {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        batch_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        proposal_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        execution_id: Option<String>,
        /// `"pre_merge"`, `"post_merge"`, or `"scope"`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        phase: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        finding_count: Option<u32>,
    },
    /// A split, prerequisite, follow-up, deferred-scope, or idea-graduation relation.
    SplitFollowup {
        /// Machine relation label (`"file_limit_split"`, `"prerequisite"`,
        /// `"followup"`, `"deferred_scope"`, `"idea_graduation"`, `"attention"`).
        relation: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin_work_item_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin_short_id: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin_product_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin_name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        proposal_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attention_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        idea_id: Option<String>,
        #[serde(default, skip_serializing_if = "is_false")]
        unavailable: bool,
    },
    /// Interactive coordinator chat or terminal session context.
    CoordinatorChat {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        generation_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message_id: Option<String>,
        /// Timestamp of the originating chat message, when message-level
        /// linkage is available. Left `None` for plain coordinator RPC creates
        /// (use `WorkProvenance::created_at` for the item's creation time).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sent_at: Option<String>,
        /// `"chat"`, `"terminal"`, or `"cli"`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        transport: Option<String>,
    },
    /// A running Boss worker execution that created the work item.
    WorkerExecution {
        execution_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        work_item_id: Option<String>,
    },
    /// Upstream external issue tracker item.
    ExternalTracker {
        tracker_kind: String,
        canonical_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        web_url: Option<String>,
    },
    /// A design document in a repository.
    DesignDoc {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        repo_remote_url: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        git_ref: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        web_url: Option<String>,
    },
    /// A CI build.
    CiBuild {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        number: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
    },
    /// Extension point for a future conversation/discussion thread reference.
    Thread {
        thread_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
}

/// Structured explanatory segment so UI surfaces can render inline clickable
/// source links and localized timestamps without parsing `summary`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WorkProvenancePart {
    Text {
        text: String,
    },
    /// Indexes into `WorkProvenance::sources` with a pre-formatted display label.
    Source {
        source_index: usize,
        label: String,
    },
    /// Raw stored timestamp (epoch seconds or RFC 3339) for local formatting.
    Timestamp {
        value: String,
    },
}

/// Authoritative engine-assembled explanation of a work item's origin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct WorkProvenance {
    pub creator_kind: WorkProvenanceCreatorKind,
    /// Short human-readable creator label (e.g. `"CLI"`, `"macOS app"`,
    /// `"Coordinator"`, `"Background coordinator"`, `"PR review"`).
    pub creator_label: String,
    /// Original creation timestamp (`tasks.created_at`).
    pub created_at: String,
    /// Engine-authored plain-language summary of how the item was created.
    pub summary: String,
    #[serde(default, skip_serializing_if = "WorkProvenanceAvailability::is_recorded")]
    #[builder(default)]
    pub availability: WorkProvenanceAvailability,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub parts: Vec<WorkProvenancePart>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub sources: Vec<WorkProvenanceSource>,
    /// Immutable creation-time actor (`"human"`, `"boss"`, `"worker"`,
    /// `"bg_coordinator"`, `"engine"`, `"progression"`), when known.
    /// Never inferred from mutable `last_status_actor`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub creator_actor: Option<String>,
    /// Raw `created_via` stamp on the task, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_via: Option<String>,
    /// Optional reason or context (e.g. filing rationale, finding summary,
    /// deferred-scope reason, or flag name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The specific root trigger recorded at creation, when one was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<CreationTrigger>,
}

/// Name for the person or process behind an audit-history actor, shared by
/// the activity feed and work-item history so the same actor reads the same
/// way everywhere.
pub fn actor_subject(actor: &str) -> String {
    match actor.trim() {
        "human" => "You".to_owned(),
        "boss" => "Coordinator".to_owned(),
        "worker" => "Agent".to_owned(),
        "bg_coordinator" => "Background coordinator".to_owned(),
        "engine" => "Boss engine".to_owned(),
        "progression" => "Progression".to_owned(),
        "" => "Someone".to_owned(),
        other => {
            let plain = other.replace(['_', '-'], " ");
            let mut chars = plain.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => "Someone".to_owned(),
            }
        }
    }
}

/// True when a write basis records positive evidence of a person
/// (`peer=mac_app` or a non-empty `human_evidence=` token).
pub fn basis_has_human_evidence(basis: &str) -> bool {
    basis.split_whitespace().any(|token| {
        token == "peer=mac_app"
            || token
                .strip_prefix("human_evidence=")
                .is_some_and(|value| !value.is_empty())
    })
}

/// Name for the person or process behind an audit-history row, using both
/// `actor` and `basis` so worker peers and unidentified `human` callers are
/// never misattributed to "You".
pub fn actor_subject_with_basis(actor: &str, basis: Option<&str>) -> String {
    let mut peer_token = None;
    if let Some(basis) = basis {
        for token in basis.split_whitespace() {
            if let Some(peer) = token.strip_prefix("peer=") {
                peer_token = Some(peer);
            }
        }
    }
    if let Some(peer) = peer_token {
        if peer.starts_with("worker:") {
            return "Agent".to_owned();
        }
        if peer.starts_with("progression:") {
            return "Progression".to_owned();
        }
    }
    if actor.trim() == "human" {
        if basis.is_some_and(basis_has_human_evidence) {
            return "You".to_owned();
        }
        return "Someone".to_owned();
    }
    actor_subject(actor)
}

/// How a newly created work item is named in a sentence. Chores and project
/// tasks read as tasks, matching the rest of the app.
pub fn work_item_kind_noun(kind: &str) -> &'static str {
    match kind.trim() {
        "revision" => "revision",
        "followup" => "follow-up",
        "design" | "design_postmortem" => "design task",
        "investigation" => "investigation",
        "project_task" | "chore" | "task" | "" => "task",
        _ => "task",
    }
}

/// A work item kind with its indefinite article for use in sentences.
pub fn work_item_kind_with_article(kind: &str) -> String {
    let noun = work_item_kind_noun(kind);
    let article = if noun == "investigation" { "an" } else { "a" };
    format!("{article} {noun}")
}

/// The single wording used for a work item's origin in the feed, the task
/// details and the CLI. Assembled summaries keep their specific origin
/// (plan, review, trigger); anything without one falls back to the recorded
/// creator kind instead of guessing from `created_via`.
pub fn creation_sentence(provenance: &WorkProvenance, kind: &str) -> String {
    let summary = provenance.summary.trim();
    if !summary.is_empty() {
        return provenance.summary.clone();
    }
    direct_creation_sentence(provenance.creator_kind, provenance.created_via.as_deref(), kind, None)
}

/// Wording for a creator recorded directly, used while assembling provenance.
pub fn direct_creation_sentence(
    creator_kind: WorkProvenanceCreatorKind,
    created_via: Option<&str>,
    kind: &str,
    source_task_label: Option<&str>,
) -> String {
    let noun = work_item_kind_with_article(kind);
    match creator_kind {
        WorkProvenanceCreatorKind::HumanCli => {
            format!("You created {noun} from the command line")
        }
        WorkProvenanceCreatorKind::HumanApp => format!("You created {noun} in the app"),
        WorkProvenanceCreatorKind::CoordinatorChat => format!("Coordinator created {noun}"),
        WorkProvenanceCreatorKind::Worker => match source_task_label {
            Some(label) if !label.trim().is_empty() => format!("Agent on {label} created {noun}"),
            _ => format!("Agent created {noun}"),
        },
        WorkProvenanceCreatorKind::BackgroundCoordinator => {
            format!("Background coordinator created {noun}")
        }
        WorkProvenanceCreatorKind::LegacyUnknown => match created_via.map(str::trim) {
            Some("cli" | "bossctl") => "Created from the command line".to_owned(),
            Some("mac_app") => "Created in the app".to_owned(),
            _ => legacy_created_via_sentence(created_via.unwrap_or("")),
        },
        _ => legacy_created_via_sentence(created_via.unwrap_or("")),
    }
}

/// Today's wording for an older row that only carries `created_via`. Kept
/// stable so the feed, details and CLI do not reinterpret legacy rows.
pub fn legacy_created_via_sentence(created_via: &str) -> String {
    let trimmed = created_via.trim();
    if trimmed.is_empty() || trimmed == "unknown" {
        return "Work item created".to_owned();
    }
    if trimmed == "cli" || trimmed == "bossctl" {
        return "Work item created from the command line".to_owned();
    }
    if trimmed == "mac_app" {
        return "Work item created in the Boss app".to_owned();
    }
    if trimmed == "engine_auto" {
        return "Work item created automatically".to_owned();
    }
    if trimmed == "external_tracker_sync" {
        return "Work item created from an external tracker".to_owned();
    }
    if trimmed == "attention" {
        return "Work item created from an attention item".to_owned();
    }
    if trimmed == "explicit-start" {
        return "Work item created by explicit start".to_owned();
    }
    if trimmed == "engine:revision-reconcile" {
        return "Work item created by revision reconciliation".to_owned();
    }
    if trimmed.starts_with("idea-graduation:") {
        return "Work item created from an idea".to_owned();
    }
    if trimmed.starts_with("deferred-scope:") {
        return "Work item created from deferred scope".to_owned();
    }
    if trimmed.starts_with("doc-comment:") {
        return "Work item created from a document comment".to_owned();
    }
    if trimmed.starts_with("guide-comment:") {
        return "Work item created from a review guide comment".to_owned();
    }
    if trimmed.starts_with("feature-flag-cleanup:") {
        return "Work item created for feature flag cleanup".to_owned();
    }
    if trimmed.starts_with("merge-conflict:") || trimmed.starts_with("attention_conflict_recovery:") {
        return "Work item created for merge conflict resolution".to_owned();
    }
    if trimmed.starts_with("ci-fix:") {
        return "Work item created for CI repair".to_owned();
    }
    if trimmed.starts_with("pr_review:") {
        return "Work item created from a review".to_owned();
    }
    if trimmed.starts_with("progression:") {
        return "Work item created by progression".to_owned();
    }
    if trimmed.starts_with("bg_coordinator:followup_proposal:") {
        return "Work item created from a follow-up proposal".to_owned();
    }
    if trimmed.starts_with("bg_coordinator:followup_card:") {
        return "Work item created from a follow-up card".to_owned();
    }
    let base = trimmed.split(':').next().unwrap_or(trimmed).trim();
    if base.is_empty() || base == "unknown" {
        "Work item created".to_owned()
    } else {
        let plain = base.replace(['_', '-'], " ");
        format!("Work item created via {plain}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn work_provenance_round_trips_all_source_variants_and_defaults() {
        let provenance = WorkProvenance::builder()
            .creator_kind(WorkProvenanceCreatorKind::BackgroundCoordinator)
            .creator_label("Background coordinator")
            .created_at("1765740000")
            .summary("Filed by background coordinator while handling item")
            .availability(WorkProvenanceAvailability::Recorded)
            .creator_actor("bg_coordinator")
            .created_via("bg_coordinator:boss_bug")
            .reason("Observed defect during triage")
            .sources(vec![
                WorkProvenanceSource::DigestEvent {
                    event_id: "gke_1".into(),
                    trigger_kind: Some("blocked_question".into()),
                    handled_work_item_id: Some("task_1".into()),
                    handled_work_item_short_id: Some(12),
                    handled_work_item_product_id: Some("prod_1".into()),
                    handled_work_item_name: Some("Fix build".into()),
                    handled_work_item_unavailable: false,
                },
                WorkProvenanceSource::Thread {
                    thread_id: "thr_future".into(),
                    message_id: Some("msg_1".into()),
                    label: Some("Design thread".into()),
                },
            ])
            .parts(vec![
                WorkProvenancePart::Text {
                    text: "Filed by background coordinator while handling ".into(),
                },
                WorkProvenancePart::Source {
                    source_index: 0,
                    label: "Fix build".into(),
                },
            ])
            .build();

        let json = serde_json::to_string(&provenance).unwrap();
        let decoded: WorkProvenance = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, provenance);

        // Minimal legacy JSON without optional fields deserializes cleanly.
        let minimal = r#"{
            "creator_kind": "legacy_unknown",
            "creator_label": "Unknown",
            "created_at": "1700000000",
            "summary": "Origin unavailable (legacy item)"
        }"#;
        let decoded_minimal: WorkProvenance = serde_json::from_str(minimal).unwrap();
        assert_eq!(decoded_minimal.creator_kind, WorkProvenanceCreatorKind::LegacyUnknown);
        assert_eq!(decoded_minimal.availability, WorkProvenanceAvailability::Recorded);
        assert!(decoded_minimal.sources.is_empty());
        assert!(decoded_minimal.parts.is_empty());
        assert_eq!(decoded_minimal.creator_actor, None);
        assert_eq!(decoded_minimal.reason, None);
    }

    #[test]
    fn actor_subject_with_basis_requires_positive_human_evidence() {
        assert_eq!(
            actor_subject_with_basis("human", Some("rpc:update_task peer=socket_client pid=1234")),
            "Someone"
        );
        assert_eq!(
            actor_subject_with_basis(
                "human",
                Some("rpc:update_task peer=socket_client pid=1234 human_evidence=tty")
            ),
            "You"
        );
        assert_eq!(
            actor_subject_with_basis("human", Some("rpc:update_task peer=mac_app pid=1234")),
            "You"
        );
        assert_eq!(
            actor_subject_with_basis("human", Some("rpc:update_task peer=worker:exec_1 pid=1234")),
            "Agent"
        );
        assert!(basis_has_human_evidence("rpc:create_task peer=mac_app pid=1"));
        assert!(basis_has_human_evidence(
            "rpc:create_task peer=socket_client pid=1 human_evidence=tty"
        ));
        assert!(!basis_has_human_evidence("rpc:create_task peer=socket_client pid=1"));
        assert!(!basis_has_human_evidence(
            "rpc:create_task peer=socket_client human_evidence="
        ));
    }
}
