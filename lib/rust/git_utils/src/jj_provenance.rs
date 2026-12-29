//! Shared `jj log` / `jj evolog` template and candidate revset.
//!
//! [`COMMIT_ID_LINES_TEMPLATE`] prints one commit id per line.
//! [`candidate_revset`] selects the commits of a change that exist inside a
//! scope (for example `::head`). `present` keeps a change unknown to the
//! store from being an error. Callers run jj themselves; this crate only
//! builds the strings.

/// `jj log` / `jj evolog` template printing one commit id per line.
pub const COMMIT_ID_LINES_TEMPLATE: &str = "commit_id ++ \"\\n\"";

/// Revset for the commits of `change_id` that exist inside `scope_revset`
/// (e.g. `::head`). `present` keeps a change unknown to the store from being
/// an error.
pub fn candidate_revset(change_id: &str, scope_revset: &str) -> String {
    format!("present({change_id}) & ({scope_revset})")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidate_revset_scopes_the_change() {
        assert_eq!(candidate_revset("abc", "::h1 & ::h2"), "present(abc) & (::h1 & ::h2)");
    }
}
