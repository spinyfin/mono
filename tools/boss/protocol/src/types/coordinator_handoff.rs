//! Coordinator session handoff: the small, operator-facing summary the
//! outgoing coordinator session writes so the incoming session does not
//! start from zero after a restart (Claude Code update, app restart,
//! crash, restart ceiling).

use serde::{Deserialize, Serialize};

fn default_writer_instance_id() -> String {
    crate::MAIN_COORDINATOR_INSTANCE_ID.to_owned()
}

/// The stored coordinator handoff as the engine will hand it to a
/// `boss handoff show` caller. Coordinator-private state: it lives in the
/// engine's own database, never in a repo.
///
/// `written_by_current_session` is the staleness signal a reader needs
/// most: `true` means the live coordinator session (the one whose spawn
/// token the engine currently records) wrote this handoff itself, so it
/// reflects that session's own knowledge; `false` means it was written by
/// an earlier session and everything in it predates the current one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct CoordinatorHandoffView {
    /// Seconds between `written_at` and the moment the engine answered.
    pub age_secs: i64,
    /// The handoff text, verbatim as written.
    pub body: String,
    /// Unique write identifier used for compare-and-swap via
    /// `SetCoordinatorHandoff.expected_write_id`.
    #[serde(default)]
    #[builder(default)]
    pub write_id: String,
    /// Coordinator instance id that wrote this handoff (`"main"` or `"device:<id>"`).
    #[serde(default = "default_writer_instance_id")]
    #[builder(default = default_writer_instance_id())]
    pub writer_instance_id: String,
    /// Spawn token of the coordinator session that wrote this handoff.
    pub writer_spawn_token: String,
    /// Unix epoch seconds at which the handoff was written.
    pub written_at: i64,
    /// `written_at` rendered as an ISO-8601 UTC timestamp, for humans.
    pub written_at_iso8601: String,
    /// Whether the session whose spawn token the engine currently records
    /// is the writer. See the type-level doc.
    pub written_by_current_session: bool,
}

/// How the engine's attempt to (re)deliver the handoff write credential to
/// the main coordinator session's inbox went. Reported by `boss handoff show`
/// only to a caller with coordinator ancestry — the credential itself is
/// never in the response.
///
/// `requested` is `true` once the coordinator's inbox accepted the message;
/// the session reads it at its next input boundary, which for a `show` the
/// coordinator ran itself is the end of the current turn. `false` means the
/// request failed before acceptance, and `detail` says which step failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct CoordinatorHandoffAuthorizationDelivery {
    pub requested: bool,
    /// Human-readable explanation: where the credential now is, or which
    /// step failed and why.
    pub detail: String,
}

/// Category of a discrete shared coordinator handoff fact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SharedFactKind {
    WorldFact,
    Decision,
    Prohibition,
    PendingQuestion,
    Reminder,
}

impl SharedFactKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WorldFact => "world_fact",
            Self::Decision => "decision",
            Self::Prohibition => "prohibition",
            Self::PendingQuestion => "pending_question",
            Self::Reminder => "reminder",
        }
    }

    pub const fn requires_expiry(self) -> bool {
        matches!(self, Self::Reminder)
    }
}

impl std::fmt::Display for SharedFactKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for SharedFactKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "world_fact" => Ok(Self::WorldFact),
            "decision" => Ok(Self::Decision),
            "prohibition" => Ok(Self::Prohibition),
            "pending_question" => Ok(Self::PendingQuestion),
            "reminder" => Ok(Self::Reminder),
            other => Err(format!(
                "unknown shared fact kind {other:?}; expected one of world_fact, decision, prohibition, pending_question, reminder"
            )),
        }
    }
}

/// Wire-facing representation of one active shared coordinator fact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct SharedFactView {
    pub id: String,
    pub kind: SharedFactKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product_id: Option<String>,
    pub body: String,
    pub revision: i64,
    pub updated_seq: i64,
    pub created_at: i64,
    pub updated_at: i64,
    pub created_by_instance: String,
    pub updated_by_instance: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    #[serde(default)]
    #[builder(default)]
    pub stale_undated: bool,
}

impl SharedFactView {
    /// Render the one-line shared-fact form used by start briefs, deltas, the
    /// CLI, and the rollback mirror. Callers supply their timestamp renderer so
    /// this crate does not need to depend on the engine's clock formatting.
    pub fn format_line_with(&self, format_timestamp: impl Fn(i64) -> String) -> String {
        const REVIEW_MARKER: &str = "14d+ old — remove or update if obsolete";

        let mut meta = format!("{} · rev {} · {}", self.id, self.revision, self.kind.as_str());
        if let Some(product_id) = &self.product_id {
            meta.push_str(&format!(" · {product_id}"));
        }
        meta.push_str(&format!(
            " · {} · {}",
            self.updated_by_instance,
            format_timestamp(self.updated_at)
        ));
        if let Some(expires_at) = self.expires_at {
            meta.push_str(&format!(" · expires {}", format_timestamp(expires_at)));
        }
        if self.stale_undated {
            meta.push_str(&format!(" · {REVIEW_MARKER}"));
        }
        format!("- [{meta}] {}", self.body)
    }
}

/// Structured mutation carried optionally inside `SetCoordinatorHandoff`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum CoordinatorHandoffMutation {
    FactAdd {
        kind: SharedFactKind,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        product: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expires_at: Option<i64>,
        body: String,
    },
    FactUpdate {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_revision: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        body: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expires_at: Option<i64>,
        #[serde(default)]
        clear_expiry: bool,
    },
    FactRemove {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_revision: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    RetireLegacy {
        #[serde(default)]
        confirm_empty: bool,
    },
    /// Replace the calling session's own working notes.
    NotesWrite { body: String },
    /// Record that the calling session has nothing to carry over.
    NotesNone {},
}

/// Structured handoff payload attached to `CoordinatorHandoffResult` when
/// `coordinator_structured_handoff` is enabled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct StructuredHandoffView {
    pub structured_enabled: bool,
    #[serde(default)]
    #[builder(default)]
    pub facts: Vec<SharedFactView>,
    pub active_count: usize,
    pub active_body_bytes: usize,
    pub max_count: usize,
    pub max_body_bytes: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub v1_carryover: Option<CoordinatorHandoffView>,
    /// One of `"none"`, `"active"`, or `"retired"`.
    pub v1_carryover_state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_notes: Option<CoordinatorHandoffView>,
    /// True when the caller's structured view hides private notes that do
    /// exist for another coordinator session. Lets the CLI avoid claiming
    /// that no handoff has ever been written.
    #[serde(default)]
    #[builder(default)]
    pub working_notes_withheld: bool,
}

/// Outcome payload for structured `SetCoordinatorHandoff` mutations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum CoordinatorHandoffMutationResult {
    FactWritten {
        fact: SharedFactView,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        soft_warning_oldest: Vec<SharedFactView>,
    },
    FactRemoved {
        id: String,
        revision: i64,
    },
    LegacyRetired {
        retired_write_id: String,
        active_fact_count: usize,
        already_retired: bool,
    },
    NotesWritten {
        instance_id: String,
        bytes: usize,
    },
}

/// Structured conflict detail attached to `CoordinatorHandoffConflict` for
/// revision mismatches and hard-cap refusals.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct CoordinatorHandoffConflictDetail {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fact: Option<SharedFactView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub oldest_entries: Vec<SharedFactView>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FrontendEvent;

    #[test]
    fn shared_fact_line_formatting_is_shared_by_all_renderers() {
        let fact = SharedFactView::builder()
            .id("fact_1")
            .kind(SharedFactKind::Prohibition)
            .product_id("prod")
            .body("do not deploy")
            .revision(2)
            .updated_seq(7)
            .created_at(90)
            .updated_at(100)
            .created_by_instance("main")
            .updated_by_instance("device:phone")
            .expires_at(200)
            .stale_undated(true)
            .build();
        assert_eq!(
            fact.format_line_with(|ts| format!("ts({ts})")),
            "- [fact_1 · rev 2 · prohibition · prod · device:phone · ts(100) · expires ts(200) · 14d+ old — remove or update if obsolete] do not deploy"
        );
    }

    #[test]
    fn structured_handoff_event_payloads_round_trip() {
        let events = [
            FrontendEvent::CoordinatorHandoffResult {
                handoff: None,
                authorization_delivery: None,
                structured: Some(
                    StructuredHandoffView::builder()
                        .structured_enabled(true)
                        .active_count(0)
                        .active_body_bytes(0)
                        .max_count(64)
                        .max_body_bytes(8192)
                        .v1_carryover_state("none")
                        .build(),
                ),
            },
            FrontendEvent::CoordinatorHandoffSet {
                handoff: CoordinatorHandoffView::builder()
                    .write_id("w-1")
                    .body("note")
                    .written_at(1)
                    .written_at_iso8601("1970-01-01T00:00:01Z")
                    .writer_spawn_token("tok")
                    .writer_instance_id("main")
                    .age_secs(0)
                    .written_by_current_session(true)
                    .build(),
                mutation_result: Some(CoordinatorHandoffMutationResult::LegacyRetired {
                    retired_write_id: "w-1".into(),
                    active_fact_count: 1,
                    already_retired: false,
                }),
            },
            FrontendEvent::CoordinatorHandoffConflict {
                current_write_id: "w-2".into(),
                current_body: "body".into(),
                detail: Some(
                    CoordinatorHandoffConflictDetail::builder()
                        .reason("revision mismatch")
                        .build(),
                ),
            },
        ];
        for event in events {
            let encoded = serde_json::to_value(&event).unwrap();
            let decoded: FrontendEvent = serde_json::from_value(encoded.clone()).unwrap();
            assert_eq!(serde_json::to_value(&decoded).unwrap(), encoded);
        }
    }
}
