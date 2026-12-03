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
/// head. `paths` scopes new-key limit relaxations to config files (CHECKS.yaml,
/// BUILD/Bazel, `*.toml`); `patch` is the concatenated unified diffs
/// (GitHub `files[].patch`). Without patch text, a change cannot be classified
/// and returns [`BandaidDetection::Unavailable`].
pub fn classify_bandaid_change(paths: &[&str], patch: &str) -> BandaidDetection {
    if patch.trim().is_empty() {
        return BandaidDetection::Unavailable;
    }
    let path = paths.first().copied().unwrap_or("");
    classify_patch(path, patch)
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
    let mut deltas = Vec::new();
    for file in &files {
        let Some(patch) = file.patch else {
            return BandaidDetection::Unavailable;
        };
        deltas.extend(patch_deltas(file.filename, patch));
    }
    classify_file_deltas(&deltas)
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
    classify_bandaid_from_rebased_compares_with_upstream_json(before_json, after_json, "[]")
}

/// As above, with a complete compare between the original and repair merge bases.
pub fn classify_bandaid_from_rebased_compares_with_upstream_json(
    before_json: &str,
    after_json: &str,
    upstream_json: &str,
) -> BandaidDetection {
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

    let Some(upstream_raw) = parse(upstream_json) else {
        return BandaidDetection::Unavailable;
    };
    let Some(upstream) = parse_compare_files(&upstream_raw) else {
        return BandaidDetection::Unavailable;
    };
    let before_map: HashMap<&str, &CompareFile<'_>> = before_files.iter().map(|f| (f.filename, f)).collect();
    let after_map: HashMap<&str, &CompareFile<'_>> = after_files.iter().map(|f| (f.filename, f)).collect();

    let mut deltas = Vec::new();

    for after in &after_files {
        if let Some(before) = before_map.get(after.filename) {
            if before.status == after.status
                && let (Some(bp), Some(ap)) = (before.patch, after.patch)
                && normalize_hunk_headers(bp) == normalize_hunk_headers(ap)
            {
                continue;
            }
            if upstream.iter().any(|file| file.filename == after.filename) {
                return BandaidDetection::Unavailable;
            }
            let (Some(bp), Some(ap)) = (before.patch, after.patch) else {
                return BandaidDetection::Unavailable;
            };
            let (b_add, b_rem) = extract_patch_lines(bp);
            let (a_add, a_rem) = extract_patch_lines(ap);
            let Some((added, removed)) = isolate_rebased_worker_delta(&b_add, &b_rem, &a_add, &a_rem) else {
                return BandaidDetection::Unavailable;
            };
            if added.is_empty() && removed.is_empty() {
                continue;
            }
            deltas.push(FileDelta {
                path: after.filename,
                added,
                removed,
            });
        } else {
            let Some(ap) = after.patch else {
                return BandaidDetection::Unavailable;
            };
            let (added, removed) = extract_patch_lines(ap);
            deltas.push(FileDelta {
                path: after.filename,
                added,
                removed,
            });
        }
    }

    for before in &before_files {
        if !after_map.contains_key(before.filename) {
            if before.patch.is_none() {
                return BandaidDetection::Unavailable;
            }
            // A file present in the original PR three-dot diff and absent after
            // rebase may be an upstream absorb, not a worker deletion.
            return BandaidDetection::Unavailable;
        }
    }

    classify_file_deltas(&deltas)
}

/// Isolate a worker's added/removed lines from two three-dot PR diffs of the
/// same file. Missing original additions become worker removals and missing
/// original removals become worker additions. The caller checks upstream file
/// overlap before subtracting; changed removed baselines are also ambiguous.
fn isolate_rebased_worker_delta(
    before_add: &[String],
    before_rem: &[String],
    after_add: &[String],
    after_rem: &[String],
) -> Option<(Vec<String>, Vec<String>)> {
    let extra_add = multiset_subtract(after_add, before_add);
    let extra_rem = multiset_subtract(after_rem, before_rem);
    let missing_add = multiset_subtract(before_add, after_add);
    let missing_rem = multiset_subtract(before_rem, after_rem);
    // A changed removed baseline signals an overlapping upstream edit.
    if !extra_rem.is_empty() && !missing_rem.is_empty() {
        return None;
    }
    Some((
        extra_add.into_iter().chain(missing_rem).collect(),
        extra_rem.into_iter().chain(missing_add).collect(),
    ))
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

struct FileDelta<'a> {
    path: &'a str,
    added: Vec<String>,
    removed: Vec<String>,
}

fn patch_deltas<'a>(path: &'a str, patch: &str) -> Vec<FileDelta<'a>> {
    let mut groups = Vec::new();
    let mut section = String::new();
    for line in patch.lines() {
        // Hunk boundaries and named unchanged settings delimit pairing identity.
        let context = line.strip_prefix(' ').unwrap_or("").trim();
        if line.starts_with("@@") || context.starts_with("name =") || context.ends_with(':') {
            let (added, removed) = extract_patch_lines(&section);
            groups.push(FileDelta { path, added, removed });
            section.clear();
        }
        section.push_str(line);
        section.push('\n');
    }
    let (added, removed) = extract_patch_lines(&section);
    groups.push(FileDelta { path, added, removed });
    groups
}

fn classify_patch(path: &str, patch: &str) -> BandaidDetection {
    classify_file_deltas(&patch_deltas(path, patch))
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

fn classify_file_deltas(deltas: &[FileDelta<'_>]) -> BandaidDetection {
    if deltas.is_empty() {
        return BandaidDetection::NotDetected;
    }
    for (i, left) in deltas.iter().enumerate() {
        if !is_config_path(left.path) {
            continue;
        }
        for removed in &left.removed {
            if let Some((key, _)) = parse_limit_assignment(&removed.to_ascii_lowercase(), left.path) {
                if left.added.iter().any(|line| {
                    parse_limit_assignment(&line.to_ascii_lowercase(), left.path).is_some_and(|(k, _)| k == key)
                }) {
                    continue;
                }
                if deltas.iter().enumerate().any(|(j, right)| {
                    i != j
                        && left.path == right.path
                        && right.added.iter().any(|line| {
                            parse_limit_assignment(&line.to_ascii_lowercase(), right.path)
                                .is_some_and(|(k, _)| k == key)
                        })
                }) {
                    return BandaidDetection::Unavailable;
                }
            }
        }
    }
    let mut any_change = false;
    let mut all_bandaid = true;
    for delta in deltas {
        match classify_file_delta(delta.path, &delta.added, &delta.removed) {
            BandaidDetection::Unavailable => return BandaidDetection::Unavailable,
            BandaidDetection::Detected => any_change = true,
            BandaidDetection::NotDetected => {
                if !delta.added.is_empty() || !delta.removed.is_empty() {
                    any_change = true;
                    all_bandaid = false;
                }
            }
        }
    }
    if !any_change {
        BandaidDetection::NotDetected
    } else if all_bandaid {
        BandaidDetection::Detected
    } else {
        BandaidDetection::NotDetected
    }
}

fn classify_file_delta(path: &str, added: &[String], removed: &[String]) -> BandaidDetection {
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
        if let Some((key, val)) = parse_limit_assignment(&line.to_ascii_lowercase(), path) {
            removed_limits.entry(key).or_default().push(val);
        }
    }
    let mut added_limit_counts: HashMap<String, usize> = HashMap::new();
    for line in added {
        if let Some((key, _)) = parse_limit_assignment(&line.to_ascii_lowercase(), path) {
            *added_limit_counts.entry(key).or_default() += 1;
        }
    }
    if is_config_path(path)
        && removed_limits
            .iter()
            .any(|(key, vals)| added_limit_counts.contains_key(key) && (vals.len() > 1 || added_limit_counts[key] > 1))
    {
        return BandaidDetection::Unavailable;
    }

    let config = is_config_path(path);
    let mut block_depth = 0;
    if added
        .iter()
        .all(|line| added_line_is_bandaid(line, &removed_limits, config, path, &mut block_depth))
    {
        BandaidDetection::Detected
    } else {
        BandaidDetection::NotDetected
    }
}

fn is_config_path(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    name == "checks.yaml"
        || name == "checks.yml"
        || name == "build"
        || name == "build.bazel"
        || name == "workspace"
        || name == "workspace.bazel"
        || name == ".bazelrc"
        || name == "user.bazelrc"
        || name.ends_with(".bazel")
        || name.ends_with(".bzl")
        || name.ends_with(".toml")
        || name.ends_with(".yaml")
        || name.ends_with(".yml")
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
fn added_line_is_bandaid(
    line: &str,
    removed_limits: &HashMap<String, Vec<LimitValue>>,
    is_config: bool,
    path: &str,
    block_depth: &mut usize,
) -> bool {
    let code = strip_comments_and_strings(line, path, block_depth);
    if code.trim().is_empty() {
        return false;
    }
    let lower = line.to_ascii_lowercase();
    let t = lower.trim();
    if has_test_skip_directive(&code, path) || has_cache_bypass_flag(t) {
        return true;
    }
    if let Some(enabled) = parse_skip_assignment(t) {
        let flaky = split_assignment(t).is_some_and(|(key, _)| key == "flaky");
        return enabled && (!flaky || is_bazel_path(path));
    }
    if let Some((key, after_val)) = parse_limit_assignment(t, path) {
        if !is_config || (matches!(key.as_str(), "size" | "shard_count") && !is_bazel_path(path)) {
            return false;
        }
        return match removed_limits.get(&key).and_then(|vals| vals.first()) {
            Some(before_val) => after_val.is_greater_than(*before_val),
            None => is_config && after_val.is_new_relaxation(),
        };
    }
    false
}

fn has_test_skip_directive(t: &str, path: &str) -> bool {
    if t.contains("#[ignore") && (t.contains("#[ignore]") || t.contains("#[ignore =") || t.contains("#[ignore(")) {
        return true;
    }
    let compact: String = t.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    if compact.contains("#[cfg(not(ci))]") || compact.contains("#[cfg(not(test))]") {
        return true;
    }
    let code = t;
    if code.contains("@pytest.mark.skip")
        || code.contains("@pytest.mark.xfail")
        || code.contains("pytest.skip(")
        || code.contains("pytest.xfail(")
        || code.contains("unittest.skip")
        || code.contains("XCTSkip(")
    {
        return true;
    }
    has_framework_skip_call(code, path)
}

/// Recognised test-framework skip calls, matched as whole tokens with a
/// non-identifier boundary before the receiver. Ordinary iterator
/// `.skip(` (Rust `chars().skip`, `iter().skip`) does not match.
fn has_framework_skip_call(t: &str, path: &str) -> bool {
    let receivers: &[&str] = if path.ends_with(".go") {
        &["t.Skip(", "t.Skipf(", "t.SkipNow("]
    } else if [".js", ".ts", ".jsx", ".tsx"].iter().any(|ext| path.ends_with(ext)) {
        &["it.skip(", "test.skip(", "describe.skip(", "this.skip("]
    } else {
        &[]
    };
    for receiver in receivers {
        let mut rest = t;
        while let Some(idx) = rest.find(receiver) {
            let before = if idx == 0 {
                None
            } else {
                rest[..idx].chars().next_back()
            };
            let string_argument = rest[idx + receiver.len()..].trim_start().starts_with('"');
            let go_or_context_skip = path.ends_with(".go") || *receiver == "this.skip(";
            if before.is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_') && (go_or_context_skip || string_argument)
            {
                return true;
            }
            rest = &rest[idx + receiver.len()..];
        }
    }
    false
}

fn is_bazel_path(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    matches!(name, "BUILD" | "BUILD.bazel") || name.ends_with(".bzl") || name.ends_with(".bazel")
}

fn strip_comments_and_strings(t: &str, path: &str, block_depth: &mut usize) -> String {
    let chars: Vec<char> = t.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '/' && chars.get(i + 1) == Some(&'*') {
            *block_depth += 1;
            i += 2;
            continue;
        }
        if *block_depth > 0 {
            if chars[i] == '*' && chars.get(i + 1) == Some(&'/') {
                *block_depth -= 1;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if chars[i] == '/' && chars.get(i + 1) == Some(&'/') {
            break;
        }
        if chars[i] == '#' && chars.get(i + 1) != Some(&'[') {
            break;
        }
        if chars[i] == '"'
            || (chars[i] == '\'' && !path.ends_with(".rs"))
            || (chars[i] == '`' && !path.ends_with(".rs"))
        {
            let quote = chars[i];
            out.push('"');
            out.push('"');
            i += 1;
            while i < chars.len() && chars[i] != quote {
                if chars[i] == '\\' {
                    i += 1;
                }
                i += 1;
            }
            i += 1;
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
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
    if key != "skip" && key != "flaky" {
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

fn parse_limit_assignment(lower: &str, path: &str) -> Option<(String, LimitValue)> {
    let (key, raw_val) = split_assignment(lower)?;
    if !is_config_path(path) || !is_limit_key(key) || (matches!(key, "size" | "shard_count") && !is_bazel_path(path)) {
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
            | "size"
            | "shard_count"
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
                &["CHECKS.yaml"],
                "--- a/CHECKS.yaml\n+++ b/CHECKS.yaml\n@@\n+timeout = 120\n"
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

    #[test]
    fn overlapping_base_setting_and_upstream_absorb_are_unavailable() {
        // Original PR raised timeout 60 → 120; main then changed the baseline
        // to 90; the rebased repair only raises the retained PR value 120 → 180.
        // Subtracting the two three-dot diffs invents a worker addition of 60.
        let before =
            r#"[{"filename":"CHECKS.yaml","status":"modified","patch":"@@\n-timeout = 60\n+timeout = 120\n"}]"#;
        let after = r#"[{"filename":"CHECKS.yaml","status":"modified","patch":"@@\n-timeout = 90\n+timeout = 180\n"}]"#;
        assert_eq!(
            classify_bandaid_from_rebased_compares_json(before, after),
            BandaidDetection::Unavailable
        );

        // Upstream landed the original PR's added function; after rebase the
        // file disappears from the three-dot PR diff.
        let before_feature = r#"[{"filename":"src/app.rs","status":"modified","patch":"@@\n+fn feature() {}\n"}]"#;
        let after_absorbed = r#"[]"#;
        assert_eq!(
            classify_bandaid_from_rebased_compares_json(before_feature, after_absorbed),
            BandaidDetection::Unavailable
        );
    }

    #[test]
    fn iterator_skip_is_not_a_test_skip_but_framework_forms_are() {
        assert_eq!(
            classify_bandaid_change(
                &["src/lib.rs"],
                "@@\n-doc.chars().take(length)\n+doc.chars().skip(start).take(length)\n"
            ),
            BandaidDetection::NotDetected
        );
        assert_eq!(
            classify_bandaid_change(&["src/lib.rs"], "@@\n+let rest = lines.iter().skip(1);\n"),
            BandaidDetection::NotDetected
        );
        assert_eq!(
            classify_bandaid_change(&["src/lib.rs"], "@@\n+let comment = \"please .skip( this\";\n"),
            BandaidDetection::NotDetected
        );
        assert_eq!(
            classify_bandaid_change(&["tests/foo.js"], "@@\n+it.skip('flaky', () => {});\n"),
            BandaidDetection::Detected
        );
        assert_eq!(
            classify_bandaid_change(&["tests/foo.js"], "@@\n+test.skip('flaky', () => {});\n"),
            BandaidDetection::Detected
        );
        assert_eq!(
            classify_bandaid_change(&["tests/foo.js"], "@@\n+describe.skip('flaky', () => {});\n"),
            BandaidDetection::Detected
        );
        assert_eq!(
            classify_bandaid_change(&["tests/foo.js"], "@@\n+this.skip();\n"),
            BandaidDetection::Detected
        );
        assert_eq!(
            classify_bandaid_change(&["foo_test.go"], "@@\n+t.Skip(\"flaky\")\n"),
            BandaidDetection::Detected
        );
    }

    #[test]
    fn bazel_size_bump_and_flaky_addition_are_detected() {
        assert_eq!(
            classify_bandaid_change(&["BUILD.bazel"], "@@\n-size = \"medium\"\n+size = \"enormous\"\n"),
            BandaidDetection::Detected
        );
        assert_eq!(
            classify_bandaid_change(&["BUILD.bazel"], "@@\n+flaky = True\n"),
            BandaidDetection::Detected
        );
        assert_eq!(
            classify_bandaid_change(&["BUILD.bazel"], "@@\n-shard_count = 2\n+shard_count = 8\n"),
            BandaidDetection::Detected
        );
    }

    #[test]
    fn limit_pairing_is_per_file_and_ambiguous_pairs_are_unavailable() {
        let mixed_files = r#"[
            {"filename":"a.yaml","status":"modified","patch":"@@\n-timeout = 120\n+timeout = 60\n"},
            {"filename":"b.yaml","status":"modified","patch":"@@\n-timeout = 30\n+timeout = 45\n"}
        ]"#;
        assert_eq!(
            classify_bandaid_from_compare_files_json(mixed_files),
            BandaidDetection::NotDetected
        );

        let same_file_multi = r#"[{"filename":"CHECKS.yaml","status":"modified","patch":"@@\n-timeout = 120\n-timeout = 30\n+timeout = 60\n+timeout = 45\n"}]"#;
        assert_eq!(
            classify_bandaid_from_compare_files_json(same_file_multi),
            BandaidDetection::Unavailable
        );

        assert_eq!(
            classify_bandaid_change(&["src/lib.rs"], "@@\n+let rate_limit = 10;\n"),
            BandaidDetection::NotDetected
        );
        assert_eq!(
            classify_bandaid_change(&["src/lib.rs"], "@@\n+retry_limit = 3\n"),
            BandaidDetection::NotDetected
        );
    }
    #[test]
    fn edited_pr_added_limit_is_classified_after_rebase() {
        let before = r#"[{"filename":"CHECKS.yaml","status":"modified","patch":"@@\n+timeout = 60\n"}]"#;
        let after = r#"[{"filename":"CHECKS.yaml","status":"modified","patch":"@@\n+timeout = 600\n"}]"#;
        assert_eq!(
            classify_bandaid_from_rebased_compares_with_upstream_json(before, after, "[]"),
            BandaidDetection::Detected
        );
        let upstream = r#"[{"filename":"CHECKS.yaml","status":"modified","patch":"@@\n+other = 1\n"}]"#;
        assert_eq!(
            classify_bandaid_from_rebased_compares_with_upstream_json(before, after, upstream),
            BandaidDetection::Unavailable
        );
    }

    #[test]
    fn language_context_prevents_skip_and_limit_false_positives() {
        for line in [
            "let x = it.skip(1);",
            "let x = t.skip(1);",
            "/* test.skip(\"example\") */",
        ] {
            assert_eq!(
                classify_bandaid_change(&["src/lib.rs"], &format!("@@\n+{line}\n")),
                BandaidDetection::NotDetected
            );
        }
        assert_eq!(
            classify_bandaid_change(&["tests/foo.js"], "@@\n+/* test.skip(\"example\") */\n"),
            BandaidDetection::NotDetected
        );
        assert_eq!(
            classify_bandaid_change(&["src/lib.rs"], "@@\n+fn f<'a>(x: &'a str) { #[ignore] }\n"),
            BandaidDetection::Detected
        );
        assert_eq!(
            classify_bandaid_change(&["src/lib.rs"], "@@\n-size = 4096\n+size = 8192\n"),
            BandaidDetection::NotDetected
        );
        assert_eq!(
            classify_bandaid_change(&["src/lib.rs"], "@@\n+let timeout = 1;\n+let timeout = 2;\n"),
            BandaidDetection::NotDetected
        );
    }

    #[test]
    fn bazel_setting_names_in_other_languages_are_not_limits() {
        assert_eq!(
            classify_bandaid_change(&["src/lib.rs"], "@@\n+let flaky = true;\n"),
            BandaidDetection::NotDetected
        );
        assert_eq!(
            classify_bandaid_change(&["config.yaml"], "@@\n-size: 1\n-size: 2\n+size: 3\n+size: 4\n"),
            BandaidDetection::NotDetected
        );
    }

    #[test]
    fn config_limits_are_paired_within_their_setting() {
        let jobs = "@@ -1,2 +1 @@\n job_a:\n-timeout: 30\n@@ -20 +19,2 @@\n job_b:\n+timeout: 45\n";
        assert_eq!(
            classify_bandaid_change(&["ci.yaml"], jobs),
            BandaidDetection::Unavailable
        );
        let targets =
            "@@\n name = \"a\",\n-size = \"small\",\n+size = \"large\",\n name = \"b\",\n size = \"small\",\n";
        assert_eq!(
            classify_bandaid_change(&["BUILD.bazel"], targets),
            BandaidDetection::Detected
        );
        assert_eq!(
            classify_bandaid_change(&["BUILD.bazel"], "@@\n+size = \"small\"\n+size = \"small\"\n"),
            BandaidDetection::NotDetected
        );
    }

    #[test]
    fn is_bandaid_change_detects_timeout_and_ignore_only_diffs() {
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
                "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@\n+fn fix_the_gate() { assert_eq!(rss(), budget()); }\n"
            ),
            BandaidDetection::NotDetected
        );
        assert_eq!(classify_bandaid_change(&[], ""), BandaidDetection::Unavailable);
    }
}
