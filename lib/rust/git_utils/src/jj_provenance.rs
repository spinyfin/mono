//! The rule for deciding that one jj commit is a recorded predecessor of a
//! commit that a head already contains.
//!
//! Matching change ids alone never establish provenance: a divergent variant
//! of a change shares its change id with the commit it competes with. A
//! commit `old` is a proven predecessor only when, among the commits of
//! change `change(old)` inside the head's history, there is exactly one
//! candidate and `old` appears in that candidate's `jj evolog`.
//!
//! cube (synchronous) and the boss engine's recovery (async) both rely on this
//! rule in the same shared jj store, so the revset/template construction and
//! the decision live here as pure functions that take already-run jj output.
//! Neither caller's process runner leaks into this crate.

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
