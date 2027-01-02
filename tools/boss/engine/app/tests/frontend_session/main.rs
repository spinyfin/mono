//! Independent frontend/session suite: app channel, invalidation routing,
//! peer disconnect, read freshness, server fixture, and session write progress.
//!
//! Sources live in this folder and are reached with ordinary `mod`
//! declarations. The suite links the compiled app library
//! (through the `app-fixtures` facade) rather than recompiling app sources.

mod helpers;
pub(crate) use helpers::*;

mod app_channel;
mod invalidation_routing;
mod peer_disconnect;
mod read_freshness;
mod server_fixture;
mod session_write_progress;
