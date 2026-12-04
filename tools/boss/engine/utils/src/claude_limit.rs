//! Claude Code provider-limit vocabulary shared by dispatch and admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitKind {
    QuotaExhausted,
    RateLimit,
}

pub fn classify(text: &str) -> Option<LimitKind> {
    let lower = text.to_ascii_lowercase();
    let contains = |markers: &[&str]| markers.iter().any(|m| lower.contains(m));
    let rate = contains(&["rate_limit_error", "rate_limit", "too many requests"]);
    if contains(&[
        "usage limit",
        "usage_limit",
        "you've hit your",
        "you have hit your",
        "quota reached",
        "quota exhausted",
        "exhausted your quota",
    ]) || (lower.contains("quota") && !rate)
    {
        Some(LimitKind::QuotaExhausted)
    } else if rate || lower.split(|c: char| !c.is_ascii_alphanumeric()).any(|s| s == "429") {
        Some(LimitKind::RateLimit)
    } else {
        None
    }
}
