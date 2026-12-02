//! Three-state detector for suppression-only CI "fixes".
//!
//! A repair is a band-aid when every added line only raises a
//! timeout/budget/rss limit, enables a test skip/ignore, or disables a build
//! cache — or when a deletion-only diff removes tests/assertions with no
//! replacement. Callers compare the original failing head with the post-fix
//! head through the existing GitHub compare facility
//! (`[.files[] | {filename, status, patch}]`) and pass that JSON here. A
//! missing, truncated, or incomplete diff is [`BandaidDetection::Unavailable`],
//! never a negative "not a band-aid" result.

use std::collections::HashMap;

/// GitHub's compare API caps `.files` at 300 entries; a response at or above
/// that cap may omit files and cannot classify the whole change.
const GITHUB_COMPARE_MAX_FILES: usize = 300;

/// Whether a post-fix diff is only a suppression, is a real change, or could
/// not be classified because the diff was not available.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BandaidDetection {
    Detected,
    NotDetected,
    Unavailable,
}

/// Classify a compare between the original failing head and the pushed repair
/// head. `patch` is the concatenated unified diffs (GitHub `files[].patch`).
/// Without patch text, a change cannot be classified and returns
/// [`BandaidDetection::Unavailable`].
pub fn classify_bandaid_change(_paths: &[&str], patch: &str) -> BandaidDetection {
    if patch.trim().is_empty() {
        return BandaidDetection::Unavailable;
    }
    let (added, removed) = extract_patch_lines(patch);
    classify_delta(&added, &removed)
}

#[derive(Debug)]
struct CompareFile<'a> {
    filename: &'a str,
    status: &'a str,
    patch: Option<&'a str>,
}

fn parse_compare_files<'a>(files: &'a [serde_json::Value]) -> Option<Vec<CompareFile<'a>>> {
    if files.len() >= GITHUB_COMPARE_MAX_FILES {
        return None;
    }
    let mut parsed = Vec::with_capacity(files.len());
    for file in files {
        let filename = file
            .get("filename")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())?;
        let status = file.get("status").and_then(|v| v.as_str()).unwrap_or("");
        let patch = file.get("patch").and_then(|v| v.as_str()).filter(|s| !s.is_empty());
        parsed.push(CompareFile {
            filename,
            status,
            patch,
        });
    }
    Some(parsed)
}

/// Parse the JSON array produced by
/// `gh api repos/<slug>/compare/<base>...<head> --jq '[.files[] | {filename, status, patch}]'`.
///
/// A successful empty file list is a real observation ([`BandaidDetection::NotDetected`]):
/// the two heads compared cleanly with no diff. Unparseable, missing, truncated
/// (>= 300 files), or incomplete (any entry lacking `patch`) JSON is
/// [`BandaidDetection::Unavailable`].
pub fn classify_bandaid_from_compare_files_json(json: &str) -> BandaidDetection {
    let trimmed = json.trim();
    if trimmed.is_empty() || trimmed == "null" {
        return BandaidDetection::Unavailable;
    }
    let Ok(raw_files) = serde_json::from_str::<Vec<serde_json::Value>>(trimmed) else {
        return BandaidDetection::Unavailable;
    };
    if raw_files.is_empty() {
        return BandaidDetection::NotDetected;
    }
    let Some(files) = parse_compare_files(&raw_files) else {
        return BandaidDetection::Unavailable;
    };
    let mut added = Vec::new();
    let mut removed = Vec::new();
    for file in &files {
        let Some(patch) = file.patch else {
            return BandaidDetection::Unavailable;
        };
        let (file_added, file_removed) = extract_patch_lines(patch);
        added.extend(file_added);
        removed.extend(file_removed);
    }
    classify_delta(&added, &removed)
}

/// Isolate and classify a worker's change across a rebase by comparing the PR's
/// three-dot diff against its base branch before (`base...original_head`) and
/// after (`base...repair_head`) the worker ran.
///
/// Intervening commits on `base` do not appear in either three-dot diff, and
/// PR files untouched by the worker have identical normalized patches in both
/// compares and are dropped. Any truncation (>= 300 files) or missing patch on
/// a file that changed between `before` and `after` returns
/// [`BandaidDetection::Unavailable`].
pub fn classify_bandaid_from_rebased_compares_json(before_json: &str, after_json: &str) -> BandaidDetection {
    let parse = |json: &str| -> Option<Vec<serde_json::Value>> {
        let trimmed = json.trim();
        if trimmed.is_empty() || trimmed == "null" {
            return None;
        }
        serde_json::from_str::<Vec<serde_json::Value>>(trimmed).ok()
    };
    let (Some(before_raw), Some(after_raw)) = (parse(before_json), parse(after_json)) else {
        return BandaidDetection::Unavailable;
    };
    let (Some(before_files), Some(after_files)) = (parse_compare_files(&before_raw), parse_compare_files(&after_raw))
    else {
        return BandaidDetection::Unavailable;
    };

    let before_map: HashMap<&str, &CompareFile<'_>> = before_files.iter().map(|f| (f.filename, f)).collect();
    let after_map: HashMap<&str, &CompareFile<'_>> = after_files.iter().map(|f| (f.filename, f)).collect();

    let mut worker_added = Vec::new();
    let mut worker_removed = Vec::new();

    for after in &after_files {
        if let Some(before) = before_map.get(after.filename) {
            if before.status == after.status
                && let (Some(bp), Some(ap)) = (before.patch, after.patch)
                && normalize_hunk_headers(bp) == normalize_hunk_headers(ap)
            {
                continue;
            }
            let (Some(bp), Some(ap)) = (before.patch, after.patch) else {
                return BandaidDetection::Unavailable;
            };
            let (b_add, b_rem) = extract_patch_lines(bp);
            let (a_add, a_rem) = extract_patch_lines(ap);
            worker_added.extend(multiset_subtract(&a_add, &b_add));
            worker_added.extend(multiset_subtract(&b_rem, &a_rem));
            worker_removed.extend(multiset_subtract(&a_rem, &b_rem));
            worker_removed.extend(multiset_subtract(&b_add, &a_add));
        } else {
            let Some(ap) = after.patch else {
                return BandaidDetection::Unavailable;
            };
            let (a_add, a_rem) = extract_patch_lines(ap);
            worker_added.extend(a_add);
            worker_removed.extend(a_rem);
        }
    }

    for before in &before_files {
        if !after_map.contains_key(before.filename) {
            let Some(bp) = before.patch else {
                return BandaidDetection::Unavailable;
            };
            let (b_add, b_rem) = extract_patch_lines(bp);
            worker_removed.extend(b_add);
            worker_added.extend(b_rem);
        }
    }

    classify_delta(&worker_added, &worker_removed)
}

fn normalize_hunk_headers(patch: &str) -> String {
    patch
        .lines()
        .map(|line| match line.strip_prefix("@@ ") {
            Some(rest) => match rest.find(" @@") {
                Some(idx) => format!("@@ ...{}", &rest[idx..]),
                None => line.to_owned(),
            },
            None => line.to_owned(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn multiset_subtract(minuend: &[String], subtrahend: &[String]) -> Vec<String> {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for item in subtrahend {
        *counts.entry(item.as_str()).or_insert(0) += 1;
    }
    let mut result = Vec::new();
    for item in minuend {
        if let Some(count) = counts.get_mut(item.as_str())
            && *count > 0
        {
            *count -= 1;
            continue;
        }
        result.push(item.clone());
    }
    result
}

fn extract_patch_lines(patch: &str) -> (Vec<String>, Vec<String>) {
    let mut added = Vec::new();
    let mut removed = Vec::new();
    for line in patch.lines() {
        if let Some(rest) = line.strip_prefix('+')
            && !line.starts_with("+++")
        {
            let trimmed = rest.trim();
            if !trimmed.is_empty() {
                added.push(trimmed.to_owned());
            }
        } else if let Some(rest) = line.strip_prefix('-')
            && !line.starts_with("---")
        {
            let trimmed = rest.trim();
            if !trimmed.is_empty() {
                removed.push(trimmed.to_owned());
            }
        }
    }
    (added, removed)
}

fn classify_delta(added: &[String], removed: &[String]) -> BandaidDetection {
    if added.is_empty() && removed.is_empty() {
        return BandaidDetection::NotDetected;
    }
    if added.is_empty() {
        return if removed_deletes_test_or_assertion(removed) {
            BandaidDetection::Detected
        } else {
            BandaidDetection::NotDetected
        };
    }

    let mut removed_limits: HashMap<String, Vec<LimitValue>> = HashMap::new();
    for line in removed {
        if let Some((key, val)) = parse_limit_assignment(&line.to_ascii_lowercase()) {
            removed_limits.entry(key).or_default().push(val);
        }
    }

    if added
        .iter()
        .all(|line| added_line_is_bandaid(&line.to_ascii_lowercase(), &removed_limits))
    {
        BandaidDetection::Detected
    } else {
        BandaidDetection::NotDetected
    }
}

fn removed_deletes_test_or_assertion(removed: &[String]) -> bool {
    removed.iter().any(|line| {
        let lower = line.to_ascii_lowercase();
        let t = lower.trim();
        t == "#[test]"
            || t.starts_with("#[test]")
            || t.starts_with("#[tokio::test")
            || t.starts_with("#[rstest")
            || t.starts_with("fn test_")
            || t.starts_with("async fn test_")
            || t.starts_with("def test_")
            || t.starts_with("async def test_")
            || t.starts_with("func test")
            || t.starts_with("test(")
            || t.starts_with("it(")
            || t.starts_with("assert!(")
            || t.starts_with("assert_eq!(")
            || t.starts_with("assert_ne!(")
            || t.starts_with("assert_matches!(")
            || t.starts_with("debug_assert!(")
            || t.starts_with("debug_assert_eq!(")
            || t.starts_with("debug_assert_ne!(")
            || t.starts_with("assert ")
            || t.starts_with("xctassert")
            || t.starts_with("expect(")
    })
}

/// A raised limit, enabled skip/ignore attribute, or cache-disabling Bazel
/// flag — not a tightening change, cache enablement, or legitimate code.
fn added_line_is_bandaid(lower: &str, removed_limits: &HashMap<String, Vec<LimitValue>>) -> bool {
    let t = lower.trim();
    if has_test_skip_directive(t) || has_cache_bypass_flag(t) {
        return true;
    }
    if let Some(enabled) = parse_skip_assignment(t) {
        return enabled;
    }
    if let Some((key, after_val)) = parse_limit_assignment(t) {
        return match removed_limits.get(&key) {
            Some(before_vals) if !before_vals.is_empty() => before_vals
                .iter()
                .any(|before_val| after_val.is_greater_than(*before_val)),
            _ => after_val.is_new_relaxation(),
        };
    }
    false
}

fn has_test_skip_directive(t: &str) -> bool {
    if t.starts_with("#[ignore") && (t.contains("#[ignore]") || t.contains("#[ignore =") || t.contains("#[ignore(")) {
        return true;
    }
    let compact: String = t.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    if compact.contains("#[cfg(not(ci))]") || compact.contains("#[cfg(not(test))]") {
        return true;
    }
    t.contains("@pytest.mark.skip")
        || t.contains("@pytest.mark.xfail")
        || t.contains("pytest.skip(")
        || t.contains("pytest.xfail(")
        || t.contains("unittest.skip")
        || t.contains(".skip(")
        || t.contains("xctskip(")
}

fn has_cache_bypass_flag(t: &str) -> bool {
    let tokens: Vec<&str> = t
        .split_whitespace()
        .map(|tok| tok.trim_matches(|c: char| matches!(c, '"' | '\'' | ',' | '(' | ')' | '[' | ']' | ';')))
        .filter(|tok| !tok.is_empty())
        .collect();

    for (idx, tok) in tokens.iter().enumerate() {
        if matches!(
            *tok,
            "--nouse_action_cache"
                | "--use_action_cache=false"
                | "--use_action_cache=0"
                | "--remote_accept_cached=false"
                | "--remote_accept_cached=0"
                | "--noremote_accept_cached"
                | "--noremote_upload_local_results"
                | "--noremote_cache"
        ) {
            return true;
        }
        if let Some(val) = tok.strip_prefix("--disk_cache=") {
            let unquoted = val.trim_matches(['"', '\'']);
            if unquoted.is_empty() {
                return true;
            }
        }
        if *tok == "bazel" && tokens.get(idx + 1) == Some(&"clean") {
            return true;
        }
    }
    false
}

/// Returns `Some(true)` for `skip = true` / `skip: true`, `Some(false)` for
/// `skip = false` / `skip: false`, and `None` when the line is not a `skip`
/// boolean assignment.
fn parse_skip_assignment(lower: &str) -> Option<bool> {
    let (key, raw_val) = split_assignment(lower)?;
    if key != "skip" {
        return None;
    }
    let val = raw_val
        .trim()
        .trim_end_matches([',', ';', ')'])
        .trim_matches(['"', '\'']);
    match val {
        "true" | "1" | "yes" => Some(true),
        "false" | "0" | "no" => Some(false),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum LimitValue {
    Numeric(f64),
    BazelRank(u8),
}

impl LimitValue {
    fn is_greater_than(self, other: Self) -> bool {
        match (self, other) {
            (Self::Numeric(a), Self::Numeric(b)) => a > b,
            (Self::BazelRank(a), Self::BazelRank(b)) => a > b,
            _ => false,
        }
    }

    fn is_new_relaxation(self) -> bool {
        match self {
            Self::Numeric(v) => v > 0.0,
            Self::BazelRank(r) => r >= 3,
        }
    }
}

fn parse_limit_assignment(lower: &str) -> Option<(String, LimitValue)> {
    let (key, raw_val) = split_assignment(lower)?;
    if !is_limit_key(key) {
        return None;
    }
    let val = parse_limit_value(raw_val)?;
    Some((key.to_owned(), val))
}

fn is_limit_key(ident: &str) -> bool {
    matches!(
        ident,
        "max_lines"
            | "max_files"
            | "timeout"
            | "timeout_secs"
            | "timeout_ms"
            | "timeout_seconds"
            | "budget"
            | "rss"
            | "max_rss"
            | "max_memory"
            | "memory_limit"
    ) || ident.ends_with("_timeout")
        || ident.ends_with("_timeout_secs")
        || ident.ends_with("_timeout_ms")
        || ident.ends_with("_timeout_seconds")
        || ident.ends_with("_budget")
        || ident.ends_with("_rss")
        || ident.ends_with("_limit")
}

fn split_assignment(lower: &str) -> Option<(&str, &str)> {
    let bytes = lower.as_bytes();
    for (i, &c) in bytes.iter().enumerate() {
        if c != b':' && c != b'=' {
            continue;
        }
        if c == b'='
            && (bytes.get(i + 1) == Some(&b'=') || (i > 0 && matches!(bytes[i - 1], b'=' | b'!' | b'<' | b'>')))
        {
            continue;
        }
        let prefix = lower[..i].trim_end();
        let ident = prefix
            .rsplit(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_')
            .next()
            .unwrap_or("");
        if ident.is_empty() {
            continue;
        }
        let rest = lower[i + 1..].trim();
        return Some((ident, rest));
    }
    None
}

fn parse_limit_value(raw: &str) -> Option<LimitValue> {
    let token = raw
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim_end_matches([',', ';', ')', ']'])
        .trim_matches(['"', '\'']);
    if token.is_empty() {
        return None;
    }
    match token {
        "short" | "small" => return Some(LimitValue::BazelRank(1)),
        "moderate" | "medium" => return Some(LimitValue::BazelRank(2)),
        "long" | "large" => return Some(LimitValue::BazelRank(3)),
        "eternal" | "enormous" => return Some(LimitValue::BazelRank(4)),
        _ => {}
    }

    let cleaned = token.replace('_', "");
    let split_idx = cleaned
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(cleaned.len());
    let num_part = &cleaned[..split_idx];
    let unit_part = &cleaned[split_idx..];
    let base: f64 = num_part.parse().ok()?;
    let multiplier = match unit_part {
        "" => 1.0,
        "ms" => 0.001,
        "s" | "sec" | "secs" => 1.0,
        "m" | "min" | "mins" => 60.0,
        "h" | "hr" | "hrs" => 3600.0,
        "kb" | "kib" => 1_024.0,
        "mb" | "mib" => 1_048_576.0,
        "gb" | "gib" => 1_073_741_824.0,
        _ => return None,
    };
    Some(LimitValue::Numeric(base * multiplier))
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
    fn limit_increase_is_detected_while_decrease_is_not_detected() {
        assert_eq!(
            classify_bandaid_change(&["CHECKS.yaml"], "@@\n-timeout = 60\n+timeout = 120\n"),
            BandaidDetection::Detected
        );
        assert_eq!(
            classify_bandaid_change(&["CHECKS.yaml"], "@@\n-timeout = 120\n+timeout = 60\n"),
            BandaidDetection::NotDetected
        );
        assert_eq!(
            classify_bandaid_change(&["CHECKS.yaml"], "@@\n-max_lines: 4000\n+max_lines: 3000\n"),
            BandaidDetection::NotDetected
        );
    }

    #[test]
    fn skip_enable_is_detected_while_skip_disable_is_not_detected() {
        assert_eq!(
            classify_bandaid_change(&["tests/foo.rs"], "@@\n-skip = false\n+skip = true\n"),
            BandaidDetection::Detected
        );
        assert_eq!(
            classify_bandaid_change(&["tests/foo.rs"], "@@\n-skip = true\n+skip = false\n"),
            BandaidDetection::NotDetected
        );
    }

    #[test]
    fn cache_disable_is_detected_while_cache_enable_and_substrings_are_not_detected() {
        assert_eq!(
            classify_bandaid_change(&[".bazelrc"], "@@\n+build --disk_cache=\n"),
            BandaidDetection::Detected
        );
        assert_eq!(
            classify_bandaid_change(&[".bazelrc"], "@@\n+build --disk_cache=/tmp/bazel-cache\n"),
            BandaidDetection::NotDetected
        );
        assert_eq!(
            classify_bandaid_change(&["src/lib.rs"], "@@\n+let noremote_count = 0;\n"),
            BandaidDetection::NotDetected
        );
        assert_eq!(
            classify_bandaid_change(&["src/lib.rs"], "@@\n+#[cfg(not(target_os = \"windows\"))]\n"),
            BandaidDetection::NotDetected
        );
    }

    #[test]
    fn deletion_only_diffs_detect_removed_tests_and_assertions_only() {
        assert_eq!(
            classify_bandaid_change(
                &["src/lib.rs"],
                "@@\n-#[test]\n-fn flaky_case() {\n-    assert_eq!(1, 2);\n-}\n"
            ),
            BandaidDetection::Detected
        );
        assert_eq!(
            classify_bandaid_change(&["src/lib.rs"], "@@\n-assert_eq!(actual, expected);\n"),
            BandaidDetection::Detected
        );
        assert_eq!(
            classify_bandaid_change(&["src/lib.rs"], "@@\n-use std::io::Write;\n"),
            BandaidDetection::NotDetected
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
    fn missing_patch_is_always_unavailable_regardless_of_path() {
        assert_eq!(
            classify_bandaid_change(&["tools/boss/CHECKS.yaml"], ""),
            BandaidDetection::Unavailable
        );
        assert_eq!(
            classify_bandaid_change(&["src/lib.rs"], ""),
            BandaidDetection::Unavailable
        );
    }

    #[test]
    fn compare_json_requires_complete_patches_for_every_file() {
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
        let null_patch_budget = r#"[{"filename":"user.bazelrc","status":"modified","patch":null}]"#;
        assert_eq!(
            classify_bandaid_from_compare_files_json(null_patch_budget),
            BandaidDetection::Unavailable
        );
        let null_patch_src = r#"[{"filename":"src/lib.rs","status":"modified","patch":null}]"#;
        assert_eq!(
            classify_bandaid_from_compare_files_json(null_patch_src),
            BandaidDetection::Unavailable
        );
        let mixed_bandaid_and_missing = r#"[
            {"filename":"CHECKS.yaml","status":"modified","patch":"@@\n+max_lines: 4000\n"},
            {"filename":"src/lib.rs","status":"modified","patch":null}
        ]"#;
        assert_eq!(
            classify_bandaid_from_compare_files_json(mixed_bandaid_and_missing),
            BandaidDetection::Unavailable
        );
        let mixed_real_and_missing = r#"[
            {"filename":"src/lib.rs","status":"modified","patch":"@@\n+fn repair() {}\n"},
            {"filename":"big.rs","status":"modified","patch":null}
        ]"#;
        assert_eq!(
            classify_bandaid_from_compare_files_json(mixed_real_and_missing),
            BandaidDetection::Unavailable
        );
    }

    #[test]
    fn rebased_compares_isolate_worker_change_from_original_pr_and_main() {
        let before = r#"[
            {"filename":"src/app.rs","status":"modified","patch":"@@ -1,3 +1,4 @@\n+fn feature() {}\n"},
            {"filename":"tests/foo.rs","status":"modified","patch":"@@ -1,2 +1,4 @@\n+#[test]\n+fn checks_feature() {}\n"}
        ]"#;
        let after_bandaid = r#"[
            {"filename":"src/app.rs","status":"modified","patch":"@@ -20,3 +20,4 @@\n+fn feature() {}\n"},
            {"filename":"tests/foo.rs","status":"modified","patch":"@@ -10,2 +10,5 @@\n+#[test]\n+#[ignore]\n+fn checks_feature() {}\n"}
        ]"#;
        assert_eq!(
            classify_bandaid_from_rebased_compares_json(before, after_bandaid),
            BandaidDetection::Detected
        );

        let after_real_fix = r#"[
            {"filename":"src/app.rs","status":"modified","patch":"@@ -20,3 +20,5 @@\n+fn feature() {}\n+fn fix_edge_case() {}\n"},
            {"filename":"tests/foo.rs","status":"modified","patch":"@@ -10,2 +10,4 @@\n+#[test]\n+fn checks_feature() {}\n"}
        ]"#;
        assert_eq!(
            classify_bandaid_from_rebased_compares_json(before, after_real_fix),
            BandaidDetection::NotDetected
        );

        let after_missing_patch = r#"[
            {"filename":"src/app.rs","status":"modified","patch":"@@ -20,3 +20,4 @@\n+fn feature() {}\n"},
            {"filename":"tests/foo.rs","status":"modified","patch":null}
        ]"#;
        assert_eq!(
            classify_bandaid_from_rebased_compares_json(before, after_missing_patch),
            BandaidDetection::Unavailable
        );
    }
}
