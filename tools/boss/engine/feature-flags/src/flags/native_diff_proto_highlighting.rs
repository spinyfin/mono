// Runtime rollback for Protocol Buffers colour in the native macOS diff viewer.

use crate::FeatureFlagSpec;

pub const NATIVE_DIFF_PROTO_HIGHLIGHTING_FLAG: &str = "native_diff_proto_highlighting";
pub const RANK: u32 = 1044;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: NATIVE_DIFF_PROTO_HIGHLIGHTING_FLAG,
    description: "Syntax-highlight .proto files in the native diff viewer. DEFAULT ON. Turn \
         off to restore plain text for .proto files in open diffs; other languages keep \
         their colour.",
    category: "app",
    default_enabled: true,
    capability_id: None,
};
