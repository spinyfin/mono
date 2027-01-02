//! The attention-item read of `RunsService`.

use boss_protocol::WorkAttentionItem;
use boss_protocol_client_operator::v1 as proto;

pub fn work_item_attention_item_to_proto(value: &WorkAttentionItem) -> proto::WorkItemAttentionItem {
    // Destructured so that a new domain field fails to compile until mapped.
    let WorkAttentionItem {
        id,
        body_markdown,
        created_at,
        kind,
        status,
        title,
        execution_id,
        resolved_at,
        work_item_id,
        converted_task_id,
    } = value.clone();
    proto::WorkItemAttentionItem {
        id,
        body_markdown,
        created_at,
        kind,
        status,
        title,
        execution_id,
        resolved_at,
        work_item_id,
        converted_task_id,
    }
}

pub fn work_item_attention_item_from_proto(value: proto::WorkItemAttentionItem) -> WorkAttentionItem {
    let proto::WorkItemAttentionItem {
        id,
        body_markdown,
        created_at,
        kind,
        status,
        title,
        execution_id,
        resolved_at,
        work_item_id,
        converted_task_id,
    } = value;
    WorkAttentionItem {
        id,
        body_markdown,
        created_at,
        kind,
        status,
        title,
        execution_id,
        resolved_at,
        work_item_id,
        converted_task_id,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attention_item_round_trips_with_and_without_optional_fields() {
        let bare = WorkAttentionItem {
            id: "att_1".to_owned(),
            body_markdown: "body".to_owned(),
            created_at: "1800000000".to_owned(),
            kind: "churn_guard_parked".to_owned(),
            status: "open".to_owned(),
            title: "Parked".to_owned(),
            execution_id: None,
            resolved_at: None,
            work_item_id: None,
            converted_task_id: None,
        };
        let full = WorkAttentionItem {
            execution_id: Some("exec_1".to_owned()),
            resolved_at: Some("1800000001".to_owned()),
            work_item_id: Some("task_1".to_owned()),
            converted_task_id: Some("task_2".to_owned()),
            ..bare.clone()
        };
        for item in [bare, full] {
            let decoded = work_item_attention_item_from_proto(work_item_attention_item_to_proto(&item));
            assert_eq!(
                serde_json::to_value(decoded).unwrap(),
                serde_json::to_value(item).unwrap()
            );
        }
    }
}
