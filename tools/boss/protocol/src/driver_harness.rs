/// CLI harness identifiers shared by dispatch and usage reporting.
pub const HARNESS_CLAUDE: &str = "claude";
pub const HARNESS_CODEX: &str = "codex";
pub const HARNESS_GROK: &str = "grok";
pub const HARNESS_AGY: &str = "agy";
pub const HARNESS_KIRO: &str = "kiro";
pub const HARNESS_OPENCODE: &str = "opencode";

/// The CLI harness a driver slug runs on. Unknown slugs are their own
/// harness. Known drivers explicitly use this mapping in their descriptors.
pub const fn harness_for_driver(driver: &str) -> &str {
    match driver.as_bytes() {
        b"claude" => HARNESS_CLAUDE,
        b"codex" => HARNESS_CODEX,
        b"grok" => HARNESS_GROK,
        b"agy" | b"agy-3p" => HARNESS_AGY,
        b"kiro" => HARNESS_KIRO,
        b"bedrock" | b"openrouter" => HARNESS_OPENCODE,
        _ => driver,
    }
}
