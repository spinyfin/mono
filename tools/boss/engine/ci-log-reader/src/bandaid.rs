//! Three-state detector for suppression-only CI "fixes".
//!
//! A repair is a band-aid when every added line (or, with no patch text,
//! every changed path) only raises a timeout/budget/rss limit, skips or
//! ignores a test, or bypasses a build cache. Callers compare the original
//! failing head with the post-fix head through the existing GitHub compare
//! facility (`[.files[] | {filename, status, patch}]`) and pass that JSON
//! here. A missing or unparseable diff is [`BandaidDetection::Unavailable`],
//! never a negative "not a band-aid" result.

/// Whether a post-fix diff is only a suppression, is a real change, or could
/// not be classified because the diff was not available.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BandaidDetection {
    Detected,
    NotDetected,
    Unavailable,
}

impl BandaidDetection {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Detected => "detected",
            Self::NotDetected => "not_detected",
            Self::Unavailable => "unavailable",
        }
    }
}

/// Classify a compare between the original failing head and the pushed repair
/// head. `paths` are changed filenames; `patch` is the concatenated unified
/// diffs (GitHub `files[].patch`). An empty `paths` and blank `patch` means
/// the caller had no diff to inspect.
pub fn classify_bandaid_change(paths: &[&str], patch: &str) -> BandaidDetection {
    if paths.is_empty() && patch.trim().is_empty() {
        return BandaidDetection::Unavailable;
    }
    if !patch.trim().is_empty() {
        return if patch_looks_like_bandaid(&patch.to_ascii_lowercase()) {
            BandaidDetection::Detected
        } else {
            BandaidDetection::NotDetected
        };
    }
    if paths.iter().all(|path| path_looks_like_budget_or_check(path)) {
        BandaidDetection::Detected
    } else {
        BandaidDetection::NotDetected
    }
}

/// Parse the JSON array produced by
/// `gh api repos/<slug>/compare/<base>...<head> --jq '[.files[] | {filename, status, patch}]'`.
///
/// A successful empty file list is a real observation ([`NotDetected`]): the
/// two heads compared. Unparseable or missing JSON is [`Unavailable`].
pub fn classify_bandaid_from_compare_files_json(json: &str) -> BandaidDetection {
    let trimmed = json.trim();
    if trimmed.is_empty() || trimmed == "null" {
        return BandaidDetection::Unavailable;
    }
    let Ok(files) = serde_json::from_str::<Vec<serde_json::Value>>(trimmed) else {
        return BandaidDetection::Unavailable;
    };
    let mut paths = Vec::with_capacity(files.len());
    let mut patches = String::new();
    for file in &files {
        let Some(name) = file.get("filename").and_then(|v| v.as_str()) else {
            continue;
        };
        paths.push(name);
        if let Some(patch) = file.get("patch").and_then(|v| v.as_str())
            && !patch.is_empty()
        {
            if !patches.is_empty() {
                patches.push('\n');
            }
            patches.push_str(patch);
        }
    }
    if files.is_empty() {
        return BandaidDetection::NotDetected;
    }
    if paths.is_empty() {
        return BandaidDetection::Unavailable;
    }
    classify_bandaid_change(&paths, &patches)
}

fn path_looks_like_budget_or_check(path: &str) -> bool {
    let n = path.to_ascii_lowercase();
    n.ends_with("checks.yaml")
        || n.contains("timeout")
        || n.contains("budget")
        || n.contains("memory")
        || n.contains(".bazelrc")
}

fn patch_looks_like_bandaid(patch_l: &str) -> bool {
    let added: Vec<&str> = patch_l
        .lines()
        .filter(|line| line.starts_with('+') && !line.starts_with("+++"))
        .map(|line| line[1..].trim())
        .filter(|line| !line.is_empty())
        .collect();
    if added.is_empty() {
        return false;
    }
    added.iter().all(|line| line_is_bandaid(line))
}

/// A raised limit, skip/ignore tag, or cache-bypass flag — not a mention of
/// `rss()` / `budget()` inside a real fix.
fn line_is_bandaid(line: &str) -> bool {
    let t = line.trim();
    if t.contains("#[ignore")
        || t.contains("#[cfg(not")
        || t.contains("nouse_action_cache")
        || t.contains("remote_accept_cached=false")
        || t.contains("noremote")
        || t.contains("bazel clean")
        || t.contains("disk_cache=")
        || t.contains("xfail")
        || t.contains(".skip(")
        || t.contains("skip =")
        || t.contains("skip=")
    {
        return true;
    }
    assigned_limit_key(t)
}

fn assigned_limit_key(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    for (i, &c) in bytes.iter().enumerate() {
        if c != b':' && c != b'=' {
            continue;
        }
        if c == b'=' && bytes.get(i + 1) == Some(&b'=') {
            continue;
        }
        if c == b'=' && i > 0 && bytes[i - 1] == b'=' {
            continue;
        }
        let prefix = lower[..i].trim_end();
        let ident = prefix
            .rsplit(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_')
            .next()
            .unwrap_or("");
        if ident.contains("timeout")
            || ident.contains("budget")
            || ident.contains("rss")
            || ident == "max_lines"
            || ident == "max_files"
        {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_diff_is_unavailable_not_a_negative() {
        assert_eq!(classify_bandaid_change(&[], ""), BandaidDetection::Unavailable);
        assert_eq!(
            classify_bandaid_from_compare_files_json(""),
            BandaidDetection::Unavailable
        );
        assert_eq!(
            classify_bandaid_from_compare_files_json("not json"),
            BandaidDetection::Unavailable
        );
        assert_eq!(
            classify_bandaid_from_compare_files_json("null"),
            BandaidDetection::Unavailable
        );
    }

    #[test]
    fn successful_empty_compare_is_not_detected() {
        assert_eq!(
            classify_bandaid_from_compare_files_json("[]"),
            BandaidDetection::NotDetected
        );
    }

    #[test]
    fn timeout_and_ignore_only_diffs_are_detected() {
        assert_eq!(
            classify_bandaid_change(
                &["tools/boss/CHECKS.yaml"],
                "--- a/CHECKS.yaml\n+++ b/CHECKS.yaml\n@@\n+max_lines: 4000\n"
            ),
            BandaidDetection::Detected
        );
        assert_eq!(
            classify_bandaid_change(&["src/lib.rs"], "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@\n+#[ignore]\n"),
            BandaidDetection::Detected
        );
        assert_eq!(
            classify_bandaid_change(
                &["src/lib.rs"],
                "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@\n+timeout = 120\n"
            ),
            BandaidDetection::Detected
        );
        assert_eq!(
            classify_bandaid_change(
                &[".bazelrc"],
                "--- a/.bazelrc\n+++ b/.bazelrc\n@@\n+build --nouse_action_cache\n"
            ),
            BandaidDetection::Detected
        );
        assert_eq!(
            classify_bandaid_change(
                &["src/lib.rs"],
                "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@\n+#[cfg(not(ci))]\n"
            ),
            BandaidDetection::Detected
        );
        assert_eq!(
            classify_bandaid_change(
                &["tests/foo.rs"],
                "--- a/tests/foo.rs\n+++ b/tests/foo.rs\n@@\n+skip = true\n"
            ),
            BandaidDetection::Detected
        );
    }

    #[test]
    fn real_fix_mentioning_rss_is_not_detected() {
        assert_eq!(
            classify_bandaid_change(
                &["src/lib.rs"],
                "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@\n+fn fix_the_gate() { assert_eq!(rss(), budget()); }\n"
            ),
            BandaidDetection::NotDetected
        );
    }

    #[test]
    fn path_only_budget_file_is_detected() {
        assert_eq!(
            classify_bandaid_change(&["tools/boss/CHECKS.yaml"], ""),
            BandaidDetection::Detected
        );
        assert_eq!(
            classify_bandaid_change(&["src/lib.rs"], ""),
            BandaidDetection::NotDetected
        );
    }

    #[test]
    fn compare_json_classifies_patch_and_missing_patch() {
        let detected = r#"[{"filename":"CHECKS.yaml","status":"modified","patch":"@@\n+max_lines: 4000\n"}]"#;
        assert_eq!(
            classify_bandaid_from_compare_files_json(detected),
            BandaidDetection::Detected
        );
        let real = r#"[{"filename":"src/lib.rs","status":"modified","patch":"@@\n+fn repair() {}\n"}]"#;
        assert_eq!(
            classify_bandaid_from_compare_files_json(real),
            BandaidDetection::NotDetected
        );
        let path_only = r#"[{"filename":"user.bazelrc","status":"modified","patch":null}]"#;
        assert_eq!(
            classify_bandaid_from_compare_files_json(path_only),
            BandaidDetection::Detected
        );
    }
}
