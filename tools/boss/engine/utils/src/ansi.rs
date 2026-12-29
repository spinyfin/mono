//! Small ANSI byte helpers shared across parsers.

/// Buildkite timestamps are APC (`ESC _ … BEL`). `anstyle-parse` treats APC as
/// ST-terminated, so map the introducer to OSC (`ESC ]`) which BEL closes.
pub fn ansi_bytes_with_apc_as_osc(text: &str) -> Vec<u8> {
    let mut bytes = text.as_bytes().to_vec();
    let mut i = 0;
    while i + 1 < bytes.len() {
        if bytes[i] == 0x1b && bytes[i + 1] == b'_' {
            bytes[i + 1] = b']';
            i += 2;
        } else {
            i += 1;
        }
    }
    bytes
}
