//! Helpers for filtering generated lockfiles and authored lines from normalized patches.

/// Generated lockfiles CI already validates. Regeneration after a rebase is
/// not itself a reason to ask for another review of the PR.
pub(super) fn is_generated_lockfile(path: &str) -> bool {
    matches!(
        path.rsplit('/').next().unwrap_or(path),
        "Cargo.lock" | "MODULE.bazel.lock"
    )
}

/// Added and removed lines only: hunk offsets, headings, and context are
/// rebase noise. A `\ No newline at end of file` marker stays attached to
/// the authored line it follows.
pub(super) fn authored_lines(patch: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut keep_no_newline = false;
    for line in patch.split('\n') {
        if line.starts_with("@@") {
            keep_no_newline = false;
            continue;
        }
        if line == r"\ No newline at end of file" {
            if keep_no_newline {
                lines.push(line);
            }
            keep_no_newline = false;
            continue;
        }
        let authored = matches!(line.as_bytes().first(), Some(b'+' | b'-'));
        if authored {
            lines.push(line);
        }
        keep_no_newline = authored;
    }
    lines
}
