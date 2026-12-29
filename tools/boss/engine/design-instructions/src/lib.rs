//! Immutable evidence for a later design-scope decision. No approval policy.

pub mod github;
mod schema;
mod store;
mod types;

pub use schema::migrate;
pub use store::{
    answer_references_for_question, capture, is_enabled, later, read, references_for_work_item, resolve,
    retain_reference,
};
pub use types::*;

pub const FLAG: &str = "verified_design_instructions";

#[cfg(test)]
mod tests;
