//! The canonical request hash that binds a request UUID to its content.
use prost::Message;

use crate::v1::SubmitJobRequest;

/// SHA-256 over the request with its UUID and hash fields cleared. Protobuf
/// encodes these fields (no maps) deterministically, so a client and the
/// service agree on the value.
pub fn request_hash(request: &SubmitJobRequest) -> String {
    let mut content = request.clone();
    content.request_uuid.clear();
    content.canonical_request_hash.clear();
    crate::sha256_hex(&content.encode_to_vec())
}
