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
}
