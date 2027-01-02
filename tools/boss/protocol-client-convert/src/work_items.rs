//! The work-item lookup and attention-item reads of `RunsService`.

use boss_protocol::{WorkAttentionItem, WorkItem};
use boss_protocol_client_operator::v1 as proto;

use crate::ConvertError;

/// Encode a work item for `GetWorkItemDetailResponse.work_item_json`.
pub fn work_item_to_json(value: &WorkItem) -> Result<String, ConvertError> {
    serde_json::to_string(value).map_err(invalid_work_item)
}

/// Decode `GetWorkItemDetailResponse.work_item_json`.
pub fn work_item_from_json(value: &str) -> Result<WorkItem, ConvertError> {
    serde_json::from_str(value).map_err(invalid_work_item)
}

fn invalid_work_item(error: serde_json::Error) -> ConvertError {
    ConvertError::InvalidJson {
        field: "work_item_json",
        message: error.to_string(),
    }
}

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
    use boss_protocol::{Task, TaskKind, TaskStatus};

    use super::*;

    fn task() -> Task {
        Task::builder()
            .id("task_1")
            .short_id(42)
            .product_id("prod_1")
            .kind(TaskKind::Task)
            .name("Parked")
            .description("line one\nline two")
            .status(TaskStatus::Todo)
            .created_at("1800000000")
            .updated_at("1800000001")
            .dispatch_failed_reason("churn_guard_parked")
            .dispatch_failed_error("too many restarts")
            .dispatch_failed_at("1800000002")
            .tags(vec!["a".to_owned()])
            .build()
    }

    #[test]
    fn work_item_round_trips_with_its_kind_and_dispatch_failure() {
        for item in [WorkItem::Task(task()), WorkItem::Chore(task())] {
            let decoded = work_item_from_json(&work_item_to_json(&item).unwrap()).unwrap();
            assert_eq!(std::mem::discriminant(&decoded), std::mem::discriminant(&item));
            assert_eq!(
                serde_json::to_value(&decoded).unwrap(),
                serde_json::to_value(&item).unwrap()
            );
        }
    }

    #[test]
    fn undecodable_work_item_names_the_field() {
        assert!(matches!(
            work_item_from_json("{}"),
            Err(ConvertError::InvalidJson {
                field: "work_item_json",
                ..
            })
        ));
    }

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
