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
    } else if rate
        || lower
            .split(|c: char| {
                c.is_ascii_whitespace()
                    || matches!(c, ':' | ',' | '.' | ';' | '=' | '"' | '[' | ']' | '{' | '}' | '(' | ')')
            })
            .any(|s| s == "429")
    {
        Some(LimitKind::RateLimit)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_tokens_preserve_dispatch_boundaries() {
        for text in ["line-429", "/tmp/429/x", "v1_429"] {
            assert_eq!(classify(text), None);
        }
        for text in ["HTTP 429", "status:429", "(429)", "status=429"] {
            assert_eq!(classify(text), Some(LimitKind::RateLimit));
        }
    }
}
