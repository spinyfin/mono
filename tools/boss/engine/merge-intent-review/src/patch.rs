//! Helpers for filtering generated lockfiles and authored lines from normalized patches.

/// Authored-line skip list used when the verification flag is off, matching
/// the pre-verification gate: only `Cargo.lock` and `MODULE.bazel.lock` were
/// ignored in semantic comparison. Verification eligibility uses the broader
/// [`boss_deterministic_resolvers::is_generated_lockfile`] (also npm, yarn,
/// pnpm, uv, poetry) so those lockfiles can be regenerated when the flag is
/// on. Keeping this narrower predicate preserves flag-off parity: a patchless
/// `pnpm-lock.yaml` still fails closed with "no complete text patch" instead
/// of being silently dropped from authored comparison.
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
