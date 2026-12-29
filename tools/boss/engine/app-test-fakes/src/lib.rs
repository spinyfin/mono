//! Deterministic PR and session-queue collaborators shared by app fixture recipes.
//!
//! These types name no app type. `app_test` and `app-fixtures` both depend on
//! this crate so they share one compiled copy.

pub mod proposal_fakes;
pub mod session_adapter;
