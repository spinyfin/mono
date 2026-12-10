//! Path helpers shared by the drivers that provision a Boss-owned per-run
//! home directory (Codex, Grok, Kiro and Antigravity).

use anyhow::bail;

/// Sanitize `run_id` to a single path segment under a per-run homes root.
///
/// Every character outside `[A-Za-z0-9_-]` becomes `_`, so `..` and path
/// separators in a malformed id cannot escape the homes root. Refuses empty
/// ids (and ids that sanitize to empty): an empty segment would resolve to the
/// homes root itself, which teardown must never delete.
///
/// `home_label` names the home in error messages (for example `CODEX_HOME`).
pub(crate) fn sanitize_run_id_for_home_labeled(run_id: &str, home_label: &str) -> anyhow::Result<String> {
    if run_id.is_empty() {
        bail!("empty run_id refused for Boss-owned {home_label}");
    }
    let safe: String = run_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if safe.is_empty() {
        bail!("run_id {run_id:?} sanitized to empty; refused for Boss-owned {home_label}");
    }
    Ok(safe)
}

#[cfg(test)]
mod tests {
    use super::sanitize_run_id_for_home_labeled;

    #[test]
    fn empty_run_id_is_refused_with_label() {
        let err = sanitize_run_id_for_home_labeled("", "GROK_HOME").unwrap_err();
        assert_eq!(err.to_string(), "empty run_id refused for Boss-owned GROK_HOME");
    }

    #[test]
    fn separators_and_dot_dot_are_flattened_to_one_segment() {
        assert_eq!(
            sanitize_run_id_for_home_labeled("../etc/passwd", "CODEX_HOME").unwrap(),
            "___etc_passwd"
        );
        assert_eq!(sanitize_run_id_for_home_labeled("..", "agy HOME").unwrap(), "__");
        assert_eq!(
            sanitize_run_id_for_home_labeled("a\\b c", "Kiro HOME").unwrap(),
            "a_b_c"
        );
    }

    #[test]
    fn normal_ids_pass_through_unchanged() {
        assert_eq!(
            sanitize_run_id_for_home_labeled("exec_18efcbc4add3d5d8_19b", "CODEX_HOME").unwrap(),
            "exec_18efcbc4add3d5d8_19b"
        );
        assert_eq!(
            sanitize_run_id_for_home_labeled("run-ABC_123", "GROK_HOME").unwrap(),
            "run-ABC_123"
        );
    }
}
