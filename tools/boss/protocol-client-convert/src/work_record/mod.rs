//! `boss_protocol::WorkItem` to and from the typed `WorkRecord` message.
//!
//! Every struct is destructured on both sides without `..`, and every enum is
//! matched without a wildcard, so a field or variant added to a domain type
//! does not compile until the proto and both directions carry it.

use boss_protocol::WorkItem;
use boss_protocol_client_operator::v1 as proto;

use crate::ConvertError;

mod board;
mod catalog;
mod merge;
mod navigator;
mod provenance;
mod question;
mod task;
#[cfg(test)]
mod tests;

use catalog::{product_from_proto, product_to_proto, project_from_proto, project_to_proto};
use task::{task_from_proto, task_to_proto};

pub fn work_item_to_proto(value: &WorkItem) -> proto::WorkRecord {
    use proto::work_record::Variant;
    let variant = match value.clone() {
        WorkItem::Product(product) => Variant::Product(product_to_proto(product)),
        WorkItem::Project(project) => Variant::Project(project_to_proto(project)),
        WorkItem::Task(task) => Variant::Task(task_to_proto(task)),
        WorkItem::Chore(task) => Variant::Chore(task_to_proto(task)),
    };
    proto::WorkRecord { variant: Some(variant) }
}

pub fn work_item_from_proto(value: proto::WorkRecord) -> Result<WorkItem, ConvertError> {
    use proto::work_record::Variant;
    let variant = value.variant.ok_or(ConvertError::MissingField("work_record.variant"))?;
    Ok(match variant {
        Variant::Product(product) => WorkItem::Product(product_from_proto(product)?),
        Variant::Project(project) => WorkItem::Project(project_from_proto(project)?),
        Variant::Task(task) => WorkItem::Task(task_from_proto(task)?),
        Variant::Chore(task) => WorkItem::Chore(task_from_proto(task)?),
    })
}

fn json_from_proto(field: &'static str, value: &str) -> Result<serde_json::Value, ConvertError> {
    serde_json::from_str(value).map_err(|error| ConvertError::InvalidJson {
        field,
        message: error.to_string(),
    })
}
