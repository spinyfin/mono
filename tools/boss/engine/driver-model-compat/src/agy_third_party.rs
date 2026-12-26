//! Claude families offered through the third-party Antigravity quota group.
//!
//! Captured under Antigravity 1.5.23 on 2026-12-04. Two families (sonnet,
//! opus) with three effort rungs each resolve to one of six vendor IDs; only
//! Claude models are offered, no GPT.

pub const SONNET: &str = "claude-sonnet-5-5";
pub const OPUS: &str = "claude-opus-5-5";
pub const FAMILIES: [(&str, &str); 2] = [(SONNET, "sonnet"), (OPUS, "opus")];
const RUNGS: [&str; 3] = ["low", "medium", "high"];

/// The family `model` names (a vendor id, its bare alias, or the id with a
/// rung suffix) and the rung it carries, if any. Case-insensitive.
pub fn entry(model: &str) -> Option<(&'static str, Option<&'static str>)> {
    let lower = model.to_ascii_lowercase();
    for (family, alias) in FAMILIES {
        if lower == family || lower == alias {
            return Some((family, None));
        }
        if let Some(suffix) = lower.strip_prefix(family).and_then(|rest| rest.strip_prefix('-'))
            && let Some(rung) = RUNGS.into_iter().find(|rung| *rung == suffix)
        {
            return Some((family, Some(rung)));
        }
    }
    None
}

/// Whether `model` is one of the Claude ids this quota group offers.
pub fn accepts_model(model: &str) -> bool {
    entry(model).is_some()
}
