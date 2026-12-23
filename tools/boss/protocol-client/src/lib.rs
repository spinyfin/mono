//! Client-facing wire contracts, independent of engine and hub/spoke internals.
//! Bazel generates prost messages and tonic clients/servers from the v1 schemas.

pub mod negotiate;
pub mod validate;

/// Messages and service stubs for all three focused client services.
pub mod v1 {
    pub use client_v1_proto::boss::client::v1::*;
}

pub use validate::{Validate, ValidationError};
