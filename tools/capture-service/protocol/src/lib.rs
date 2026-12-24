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

/// Nonzero pixel width and height from a PNG's signature and leading header
/// chunk.
pub fn png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    let header: &[u8; 24] = bytes.first_chunk()?;
    if header[..8] != *b"\x89PNG\r\n\x1a\n" || header[12..16] != *b"IHDR" {
        return None;
    }
    let number = |at: usize| u32::from_be_bytes([header[at], header[at + 1], header[at + 2], header[at + 3]]);
    let (width, height) = (number(16), number(20));
    (width > 0 && height > 0).then_some((width, height))
}
