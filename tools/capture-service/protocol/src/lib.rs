//! Independent capture wire contract; no engine or spoke dependencies.
pub mod plan;
pub mod rejection;
pub mod request;
pub mod source;

pub mod v1 {
    pub use capture_v1_proto::capture::v1::*;
}

pub const PLAN_VERSION: u32 = 1;
pub const MAX_PLAN_BYTES: usize = 256 * 1024;
pub const MAX_MESSAGE_BYTES: usize = 1024 * 1024;

/// Lowercase hexadecimal, the spelling of every digest on the wire.
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// SHA-256 of `bytes` as [`hex`].
pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex(&Sha256::digest(bytes))
}
