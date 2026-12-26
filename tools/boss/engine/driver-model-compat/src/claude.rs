//! Claude Code model vocabulary.

/// Returns `true` iff `model` names a Claude model: either a dated slug
/// (contains `"claude"`, e.g. `"claude-opus-4-7"`) or one of the bare family
/// aliases the effort/reasoning tables hand out (`"opus"`, `"sonnet"`,
/// `"haiku"`, `"fable"`). Case-insensitive.
pub fn accepts_model(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    lower.contains("claude") || matches!(lower.as_str(), "opus" | "sonnet" | "haiku" | "fable")
}
