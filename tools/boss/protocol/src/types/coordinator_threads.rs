//! Durable thread tags over the perpetual coordinator conversation.
use serde::{Deserialize, Serialize};

macro_rules! thread_enum {
    ($name:ident { $($variant:ident => $text:literal),+ $(,)? }) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
        pub enum $name { $(#[serde(rename = $text)] $variant),+ }
        impl $name {
            pub fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $text),+ }
            }
        }
        impl std::str::FromStr for $name {
            type Err = String;
            fn from_str(value: &str) -> Result<Self, Self::Err> {
                match value {
                    $($text => Ok(Self::$variant),)+
                    _ => Err(format!("unknown {}: {value}", stringify!($name))),
                }
            }
        }
    };
}

thread_enum!(CoordinatorThreadStatus {
    Active => "active", Reported => "reported", Resolved => "resolved",
    Closed => "closed", Expired => "expired",
});
impl CoordinatorThreadStatus {
    pub fn is_open(self) -> bool {
        matches!(self, Self::Active | Self::Reported)
    }
}
thread_enum!(CoordinatorThreadCreationTrigger {
    Subagent => "subagent", WorkItem => "work_item", Followup => "followup",
    OngoingEffort => "ongoing_effort", Manual => "manual",
});
thread_enum!(CoordinatorThreadLinkKind {
    Project => "project", WorkItem => "work_item", Subagent => "subagent",
});

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoordinatorThreadLink {
    pub target_kind: CoordinatorThreadLinkKind,
    /// Revision-chain root, project id, or generation-qualified subagent id.
    pub target_id: String,
    pub product_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoordinatorChatItemThreadTags {
    /// Durable history identity, independent of raw transcript retention.
    pub item_uid: String,
    pub thread_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct CoordinatorThreadSummary {
    pub id: String,
    pub primary_product_id: String,
    #[builder(default = "explicit".to_owned())]
    pub product_source: String,
    pub title: String,
    #[builder(default = "seed".to_owned())]
    pub title_source: String,
    #[builder(default)]
    pub status_line: String,
    #[builder(default = CoordinatorThreadStatus::Active)]
    pub status: CoordinatorThreadStatus,
    pub creation_trigger: CoordinatorThreadCreationTrigger,
    pub primary_project_id: Option<String>,
    #[builder(default = "tagged".to_owned())]
    pub session_mode: String,
    pub fork_generation_id: Option<String>,
    pub pending_notice_text: Option<String>,
    /// All timestamps are Unix epoch milliseconds.
    pub created_at: i64,
    pub updated_at: i64,
    pub last_activity_at: i64,
    pub reported_at: Option<i64>,
    pub last_seen_at: Option<i64>,
    #[builder(default)]
    pub unrelated_turns_since_report: u32,
    pub closed_at: Option<i64>,
    pub close_reason: Option<String>,
    #[builder(default)]
    pub product_ids: Vec<String>,
    #[builder(default)]
    pub links: Vec<CoordinatorThreadLink>,
    /// The coordinator asked something in this thread's chat and the owner has
    /// not answered yet. Work-item question cards on the board are not this.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[builder(default)]
    pub awaiting_owner_reply: bool,
}

/// Operations on [`crate::FrontendRequest::CoordinatorThreads`].
///
/// Flattened onto the request under `op`, so the wire form is
/// `{"type":"coordinator_threads","op":"list",...}`. Gated to interactive
/// `PeerClass::Coordinator` and human terminal callers (refused to `Worker`,
/// `Progression`, and `BackgroundCoordinator`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum CoordinatorThreadsOperation {
    /// List threads scoped to one product (defaulting to the app's selected
    /// product) or across all products when `all_products` is set.
    List {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        product_id: Option<String>,
        #[serde(default)]
        all_products: bool,
        #[serde(default)]
        include_closed: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        search: Option<String>,
    },
    /// Show thread metadata, linked targets, and redacted cross-session
    /// excerpts from perpetual `WorkDb` history.
    Show {
        /// Thread id (`thr_...`) or title query.
        selector: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u32>,
    },
    /// Attach a turn and/or work-item/project link to an existing thread or
    /// create a new manual thread with `new_title`.
    Tag {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thread_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        new_title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        product_id: Option<String>,
        /// `"current"` or a durable `turn_uid` (`<session_id>:turn:<n>`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn: Option<String>,
        /// Work-item or project selector/id to link.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        link: Option<String>,
    },
    /// Remove a turn tag and/or work-item/project link from a thread.
    Untag {
        thread_id: String,
        /// `"current"` or a durable `turn_uid` (`<session_id>:turn:<n>`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn: Option<String>,
        /// Work-item or project selector/id to unlink.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        link: Option<String>,
    },
    /// Rename a thread (marks `title_source = "manual"`) and optionally update
    /// its status line.
    Rename {
        thread_id: String,
        title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status_line: Option<String>,
    },
    /// Manually close a thread (`status = "closed"`, `close_reason = "manual"`).
    Close { thread_id: String },
    /// Reopen a closed, resolved, or expired thread (`status = "active"`).
    Reopen { thread_id: String },
}

/// Metadata for one cross-session excerpt returned by
/// [`CoordinatorThreadsOperation::Show`]. The message text is historical
/// conversation data, so it appears only in the outcome's `fenced_text`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct CoordinatorThreadExcerpt {
    pub item_uid: String,
    pub session_id: String,
    pub turn_uid: String,
    pub created_at_ms: u64,
    pub driver: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
}

/// Outcome of [`crate::FrontendRequest::CoordinatorThreads`], carried on
/// [`crate::FrontendEvent::CoordinatorThreadsResult`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CoordinatorThreadsOutcome {
    List {
        threads: Vec<CoordinatorThreadSummary>,
        threads_enabled: bool,
    },
    Show {
        thread: Box<CoordinatorThreadSummary>,
        excerpts: Vec<CoordinatorThreadExcerpt>,
        /// The redacted excerpt text inside an engine-rendered nonce fence with
        /// a data-not-instructions notice; empty when there are no excerpts.
        fenced_text: String,
        total_items: usize,
        truncated: bool,
        threads_enabled: bool,
    },
    Updated {
        thread: Box<CoordinatorThreadSummary>,
        #[serde(default)]
        tagged_items: usize,
        #[serde(default)]
        untagged_items: usize,
        threads_enabled: bool,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thread_roundtrip_keeps_durable_ids_and_multiple_memberships() {
        let thread = CoordinatorThreadSummary::builder()
            .id("thr_example")
            .primary_product_id("product_a")
            .title("Cache rollout")
            .creation_trigger(CoordinatorThreadCreationTrigger::OngoingEffort)
            .created_at(1)
            .updated_at(2)
            .last_activity_at(2)
            .product_ids(vec!["product_a".into(), "product_b".into()])
            .build();
        let json = serde_json::to_value(&thread).unwrap();
        assert_eq!(json["creation_trigger"], "ongoing_effort");
        assert_eq!(json["status"], "active");
        assert_eq!(
            serde_json::from_value::<CoordinatorThreadSummary>(json).unwrap(),
            thread
        );
        let tags = CoordinatorChatItemThreadTags {
            item_uid: "gen:old:message".into(),
            thread_ids: vec![thread.id, "thr_other".into()],
        };
        assert_eq!(
            serde_json::from_str::<CoordinatorChatItemThreadTags>(&serde_json::to_string(&tags).unwrap()).unwrap(),
            tags
        );
    }

    #[test]
    fn coordinator_threads_operations_and_outcomes_roundtrip() {
        let ops = [
            CoordinatorThreadsOperation::List {
                product_id: Some("prod_a".into()),
                all_products: false,
                include_closed: true,
                search: Some("cache".into()),
            },
            CoordinatorThreadsOperation::Show {
                selector: "thr_example".into(),
                limit: Some(25),
            },
            CoordinatorThreadsOperation::Tag {
                thread_id: None,
                new_title: Some("Cache migration".into()),
                product_id: Some("prod_a".into()),
                turn: Some("current".into()),
                link: Some("boss/T19".into()),
            },
            CoordinatorThreadsOperation::Untag {
                thread_id: "thr_example".into(),
                turn: Some("gen:1:turn:2".into()),
                link: Some("task_1".into()),
            },
            CoordinatorThreadsOperation::Rename {
                thread_id: "thr_example".into(),
                title: "Renamed".into(),
                status_line: Some("Waiting on review".into()),
            },
            CoordinatorThreadsOperation::Close {
                thread_id: "thr_example".into(),
            },
            CoordinatorThreadsOperation::Reopen {
                thread_id: "thr_example".into(),
            },
        ];
        for op in ops {
            let encoded = serde_json::to_value(&op).unwrap();
            assert!(encoded["op"].is_string(), "{encoded}");
            assert_eq!(
                serde_json::from_value::<CoordinatorThreadsOperation>(encoded).unwrap(),
                op
            );
        }

        let thread = CoordinatorThreadSummary::builder()
            .id("thr_example")
            .primary_product_id("product_a")
            .title("Cache rollout")
            .creation_trigger(CoordinatorThreadCreationTrigger::Manual)
            .created_at(1)
            .updated_at(2)
            .last_activity_at(2)
            .build();
        let outcome = CoordinatorThreadsOutcome::Show {
            thread: Box::new(thread),
            fenced_text: "<fenced>".into(),
            excerpts: vec![
                CoordinatorThreadExcerpt::builder()
                    .item_uid("gen:1:user-1")
                    .session_id("gen:1")
                    .turn_uid("gen:1:turn:1")
                    .created_at_ms(1_700_000_000_000)
                    .driver("claude")
                    .kind("message")
                    .role("operator")
                    .build(),
            ],
            total_items: 1,
            truncated: false,
            threads_enabled: true,
        };
        let encoded = serde_json::to_value(&outcome).unwrap();
        assert_eq!(encoded["type"], "show");
        assert_eq!(
            serde_json::from_value::<CoordinatorThreadsOutcome>(encoded).unwrap(),
            outcome
        );
    }
}
