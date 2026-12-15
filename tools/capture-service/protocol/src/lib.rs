//! Independent capture wire contract; no engine or spoke dependencies.
pub mod plan;

pub mod v1 {
    pub use capture_v1_proto::capture::v1::*;
}

pub const PLAN_VERSION: u32 = 1;
pub const MAX_PLAN_BYTES: usize = 256 * 1024;
pub const MAX_MESSAGE_BYTES: usize = 1024 * 1024;
