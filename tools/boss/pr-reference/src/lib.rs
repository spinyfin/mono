//! Canonical GitHub PR URL parsing and prose PR/issue citation scanning.
//!
//! Every PR URL the engine handles has the canonical shape
//! `https://github.com/<owner>/<repo>/pull/<N>`. Several modules used to
//! carry their own near-duplicate parsers — some naive (a bare
//! last-segment `parse()`), some robust (validating the `https://github.com/`
//! prefix and the `pull` path segment). This module is the single home for
//! that logic so every call site gets the same validation.
//!
//! Prose citations additionally accept issue URLs, HTTP and scheme-less GitHub
//! URLs, and unqualified hash references; canonical prerequisite URLs remain strict.
//!
//! Two grades of URL consumer share the same strict structural validation (host,
//! owner, repo, and the `pull` segment) but differ on how the trailing number
//! is read:
//!
//! - [`parse_pr_url_parts`] / [`repo_from_pr_url`] are strict end to end: the
//!   `pull/` tail must be *exactly* a number with nothing after it. Callers
//!   that validate user-supplied "give me the canonical PR URL" input rely on
//!   this (e.g. the CLI's `validate_github_pr_url`).
//! - [`pr_number_from_url`] is lenient about the tail only: GitHub decorates
//!   real PR URLs with a further path segment (`/pull/<N>/files`), a query
//!   (`?tab=…`), or a fragment (`#issuecomment-…`), and any of these is
//!   tolerated — the leading run of digits after `pull/` is returned and the
//!   decoration ignored. This is the single home for the lenient PR-number
//!   parser that `merge_poller::parse_pr_number` used to duplicate. A tail
//!   that does not *start* with digits (e.g. `pull/abc` or a bare `pull/`) is
//!   still rejected as non-numeric.

/// Validate the strict structural prefix `https://github.com/<owner>/<repo>/pull/`
/// and return `(owner, repo, tail)` where `tail` is everything after `pull/`
/// (still undecoded — it may carry a trailing `/segment`, `?query`, or
/// `#fragment`). Returns `None` for a wrong host, an empty owner or repo, or a
/// non-`pull` third segment.
fn split_pr_url(pr_url: &str) -> Option<(&str, &str, &str)> {
    let path = pr_url.strip_prefix("https://github.com/")?;
    let mut parts = path.splitn(4, '/');
    let owner = parts.next().filter(|s| !s.is_empty())?;
    let repo = parts.next().filter(|s| !s.is_empty())?;
    if parts.next()? != "pull" {
        return None;
    }
    let tail = parts.next()?;
    Some((owner, repo, tail))
}

/// Parse `(owner, repo, number)` from a canonical GitHub PR URL of the form
/// `https://github.com/<owner>/<repo>/pull/<N>`.
///
/// Strict: returns `None` for any URL that doesn't match the canonical shape,
/// including one with a trailing path/query/fragment after the number. Use
/// [`pr_number_from_url`] when the number must be extracted from a decorated
/// URL.
pub fn parse_pr_url_parts(pr_url: &str) -> Option<(&str, &str, u64)> {
    let (owner, repo, tail) = split_pr_url(pr_url)?;
    let number: u64 = tail.parse().ok()?;
    Some((owner, repo, number))
}

/// Extract `"owner/repo"` from a canonical GitHub PR URL of the form
/// `https://github.com/<owner>/<repo>/pull/<N>`.
pub fn repo_from_pr_url(pr_url: &str) -> Option<&str> {
    let (owner, repo, _) = parse_pr_url_parts(pr_url)?;
    let path = pr_url.strip_prefix("https://github.com/")?;
    let end = owner.len() + 1 + repo.len();
    Some(&path[..end])
}

/// Extract `"owner/repo"` from a GitHub PR URL, tolerating a decorated tail
/// the same way [`pr_number_from_url`] does: a further path segment
/// (`/files`), a query (`?tab=…`), or a fragment (`#issuecomment-…`) after
/// the PR number is ignored. The host, owner, repo, and `pull` segments are
/// still validated strictly. Use this over [`repo_from_pr_url`] when the URL
/// may come from prose or an artifact rather than a canonical API response.
pub fn repo_from_pr_url_lenient(pr_url: &str) -> Option<&str> {
    let (owner, repo, _) = split_pr_url(pr_url)?;
    let path = pr_url.strip_prefix("https://github.com/")?;
    let end = owner.len() + 1 + repo.len();
    Some(&path[..end])
}

/// Extract the PR number from a GitHub PR URL of the form
/// `https://github.com/<owner>/<repo>/pull/<N>`.
///
/// Lenient about the tail: a further path segment (`/files`), a query
/// (`?tab=…`), or a fragment (`#issuecomment-…`) after the number is ignored
/// and the leading PR number is returned. The host, owner, repo, and `pull`
/// segments are still validated strictly.
pub fn pr_number_from_url(pr_url: &str) -> Option<u64> {
    let (_, _, tail) = split_pr_url(pr_url)?;
    tail.split(['/', '?', '#']).next()?.parse().ok()
}

/// `owner/repo#n` from a canonical or decorated github.com pull-request URL.
///
/// Uses the same host/owner/repo/`pull` validation as [`repo_from_pr_url_lenient`]
/// and [`pr_number_from_url`], so a trailing `/files`, query, or fragment is
/// ignored. `None` when the URL is not a github.com pull request.
pub fn compact_pr_label(pr_url: &str) -> Option<String> {
    let repo = repo_from_pr_url_lenient(pr_url)?;
    let number = pr_number_from_url(pr_url)?;
    Some(format!("{repo}#{number}"))
}

/// `repo#n` from a canonical or decorated github.com pull-request URL.
///
/// Same host/owner/repo/`pull` validation as [`compact_pr_label`], but omits
/// the owner so cards can show a short local label such as `isse#259`.
pub fn repo_pr_label(pr_url: &str) -> Option<String> {
    let (_, repo, _) = split_pr_url(pr_url)?;
    let number = pr_number_from_url(pr_url)?;
    Some(format!("{repo}#{number}"))
}

/// Normalize a decorated GitHub PR URL to a case-folded identity.
pub fn canonical_pr_url(pr_url: &str) -> Option<String> {
    let slug = repo_from_pr_url_lenient(pr_url)?;
    let number = pr_number_from_url(pr_url)?;
    Some(format!("https://github.com/{}/pull/{number}", slug.to_lowercase()))
}

/// Compare PR identities, ignoring repository case and URL decorations.
pub fn same_pr(left: &str, right: &str) -> bool {
    left == right || canonical_pr_url(left).is_some_and(|url| Some(url) == canonical_pr_url(right))
}

/// Parse a positive PR number from `#N` or `N`, ignoring surrounding whitespace.
pub fn parse_pr_number_only(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    let digits = trimmed.strip_prefix('#').unwrap_or(trimmed);
    if digits.is_empty() || digits == "0" || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// Parse `owner/repo#N` into `("owner/repo", N)`.
pub fn parse_slug_pr(raw: &str) -> Option<(&str, u64)> {
    let (slug, rest) = raw.split_once('#')?;
    let digits = rest.trim();
    if digits.is_empty() || digits == "0" || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let number: u64 = digits.parse().ok()?;
    let slug = slug.trim();
    let (owner, repo) = slug.split_once('/')?;
    if owner.is_empty() || repo.is_empty() || repo.contains('/') {
        return None;
    }
    Some((slug, number))
}

/// Canonicalize `owner/repo` + `number` into `https://github.com/owner/repo/pull/N`.
pub fn canonical_slug_pr(slug: &str, number: u64) -> Option<String> {
    if number == 0 {
        return None;
    }
    let (owner, repo) = slug.split_once('/')?;
    if owner.is_empty() || repo.is_empty() || repo.contains('/') {
        return None;
    }
    canonical_pr_url(&format!("https://github.com/{owner}/{repo}/pull/{number}"))
}

/// Scan `text` for GitHub PR URLs and `owner/repo#N` references, appending
/// canonicalized URLs to `out`. Unqualified `#N` references are ignored.
pub fn scan_pr_refs(text: &str, out: &mut Vec<String>) {
    let mut rest = text;
    while let Some(start) = rest.find("https://github.com/") {
        let candidate = &rest[start..];
        let end = candidate.find(prose_url_end).unwrap_or(candidate.len());
        let url = candidate[..end].trim_end_matches(['.', ';', ':']);
        if let Some(canonical) = canonical_pr_url(url) {
            out.push(canonical);
        }
        rest = &candidate[end.max(1)..];
    }
    let mut rest = text;
    while let Some(hash) = rest.find('#') {
        if let Some((slug, number)) = slug_pr_at(rest, hash)
            && let Some(canonical) = canonical_slug_pr(slug, number)
        {
            out.push(canonical);
        }
        rest = &rest[hash + 1..];
    }
}

fn prose_url_end(c: char) -> bool {
    c.is_whitespace() || matches!(c, ')' | ',' | '"' | '\'' | ']' | '`' | '<' | '>')
}

fn slug_pr_at(text: &str, hash: usize) -> Option<(&str, u64)> {
    let after = text.get(hash + 1..)?;
    let digits_end = after.find(|c: char| !c.is_ascii_digit()).unwrap_or(after.len());
    if digits_end == 0 || after[digits_end..].starts_with(|c: char| c.is_alphanumeric() || c == '_') {
        return None;
    }
    let digits = &after[..digits_end];
    if digits == "0" {
        return None;
    }
    let number: u64 = digits.parse().ok()?;
    let before = text.get(..hash)?;
    // One space between the slug and '#' ("owner/repo #12") is a common
    // written form; more whitespace still fails so "#12" on its own is not
    // pulled into an earlier word.
    let before = before.strip_suffix(' ').unwrap_or(before);
    let slug_start = before
        .char_indices()
        .rev()
        .find(|&(_, c)| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/')))
        .map(|(i, c)| i + c.len_utf8())
        .unwrap_or(0);
    let slug = before.get(slug_start..)?.trim();
    if slug.starts_with('/') || slug.ends_with('/') || slug.matches('/').count() > 1 {
        return None;
    }
    let separated = text[..hash].ends_with(' ');
    if slug.eq_ignore_ascii_case("pr") || (separated && !slug.contains('/')) {
        Some(("", number))
    } else {
        Some((slug, number))
    }
}

/// Shape check for a PR reference: a GitHub PR URL, `owner/repo#N`, `#N`, or a
/// bare non-zero PR number, with no whitespace.
pub fn is_pr_reference(text: &str) -> bool {
    if text.is_empty() || text.chars().any(char::is_whitespace) {
        return false;
    }
    parse_pr_url_parts(text).is_some() || parse_slug_pr(text).is_some() || parse_pr_number_only(text).is_some()
}

/// A PR identity with optional repository qualification from prose.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrCitation {
    pub owner: Option<String>,
    pub repo: Option<String>,
    pub number: u64,
}

impl PrCitation {
    /// Compare all qualifications provided by both references. An omitted
    /// qualifier means the repository is implicit in the surrounding review.
    pub fn matches(&self, other: &Self) -> bool {
        self.number == other.number && compatible(&self.owner, &other.owner) && compatible(&self.repo, &other.repo)
    }

    pub fn label(&self) -> String {
        match (&self.owner, &self.repo) {
            (Some(owner), Some(repo)) => format!("{owner}/{repo}#{}", self.number),
            (_, Some(repo)) => format!("{repo}#{}", self.number),
            _ => format!("#{}", self.number),
        }
    }
}

fn compatible(left: &Option<String>, right: &Option<String>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => left.eq_ignore_ascii_case(right),
        _ => true,
    }
}

/// Scan PR/issue URLs (HTTPS, HTTP or scheme-less) and hash references,
/// including `repo#N`, `PR #N` and `#N`, preserving repository qualifiers.
pub fn scan_pr_citations(text: &str) -> Vec<PrCitation> {
    let mut citations = Vec::new();
    for (start, _) in text.match_indices("github.com/") {
        // Only the exact GitHub host is a citation, not a domain suffix.
        let prefix = &text[..start];
        let before_host = prefix
            .strip_suffix("https://")
            .or_else(|| prefix.strip_suffix("http://"))
            .unwrap_or(prefix);
        if before_host.ends_with(|c: char| c.is_alphanumeric() || matches!(c, '/' | '.' | '_' | '-')) {
            continue;
        }
        let candidate = &text[start + "github.com/".len()..];
        let end = candidate.find(prose_url_end).unwrap_or(candidate.len());
        let mut parts = candidate[..end].trim_end_matches(['.', ';', ':']).splitn(4, '/');
        let Some(owner) = parts.next().filter(|s| !s.is_empty()) else {
            continue;
        };
        let Some(repo) = parts.next().filter(|s| !s.is_empty()) else {
            continue;
        };
        if !matches!(parts.next(), Some("pull" | "issues" | "issue")) {
            continue;
        }
        let Some(number) = parts
            .next()
            .and_then(|tail| tail.split(['/', '?', '#']).next()?.parse().ok())
        else {
            continue;
        };
        citations.push(PrCitation {
            owner: Some(owner.to_ascii_lowercase()),
            repo: Some(repo.to_ascii_lowercase()),
            number,
        });
    }
    for (hash, _) in text.match_indices('#') {
        // URL fragments are decorations, not additional PR references.
        let token = text[..hash].split_whitespace().next_back().unwrap_or("");
        if token.contains("://") || token.contains("github.com/") {
            continue;
        }
        if let Some((slug, number)) = slug_pr_at(text, hash) {
            let (owner, repo) = match slug.split_once('/') {
                Some((owner, repo)) => (Some(owner.to_ascii_lowercase()), Some(repo.to_ascii_lowercase())),
                None if slug.is_empty() => (None, None),
                None => (None, Some(slug.to_ascii_lowercase())),
            };
            let citation = PrCitation { owner, repo, number };
            if !citations.contains(&citation) {
                citations.push(citation);
            }
        }
    }
    citations
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalized_identity_ignores_case_and_decoration() {
        let canonical = "https://github.com/acme/widget/pull/9";
        for url in [
            canonical,
            "https://github.com/Acme/Widget/pull/09/files?tab=diff#comment",
        ] {
            assert_eq!(canonical_pr_url(url).as_deref(), Some(canonical));
            assert!(same_pr(url, canonical));
        }
        assert!(!same_pr(canonical, "https://github.com/other/repo/pull/9"));
        assert!(!same_pr(canonical, "https://github.com/acme/widget/pull/10"));
        assert_eq!(canonical_pr_url("https://example.com/acme/widget/pull/9"), None);
    }

    #[test]
    fn parse_pr_url_parts_extracts_all_fields() {
        assert_eq!(
            parse_pr_url_parts("https://github.com/spinyfin/mono/pull/568"),
            Some(("spinyfin", "mono", 568)),
        );
        assert_eq!(
            parse_pr_url_parts("https://github.com/owner/my-repo/pull/1"),
            Some(("owner", "my-repo", 1)),
        );
    }

    #[test]
    fn parse_pr_url_parts_rejects_non_canonical() {
        // Wrong host.
        assert_eq!(parse_pr_url_parts("https://example.com/owner/repo/pull/1"), None);
        // Not a URL at all.
        assert_eq!(parse_pr_url_parts("not-a-url"), None);
        // Missing the `pull` segment.
        assert_eq!(parse_pr_url_parts("https://github.com/owner/repo/issues/1"), None);
        // Trailing segment isn't a number.
        assert_eq!(parse_pr_url_parts("https://github.com/owner/repo/pull/abc"), None);
        // Empty owner.
        assert_eq!(parse_pr_url_parts("https://github.com//repo/pull/1"), None);
        // Bare domain with nothing after it.
        assert_eq!(parse_pr_url_parts("https://github.com/"), None);
        // Strict: a decorated tail (trailing path / query / fragment) is NOT
        // accepted here — that leniency lives only in `pr_number_from_url`.
        assert_eq!(parse_pr_url_parts("https://github.com/owner/repo/pull/1/files"), None);
        assert_eq!(parse_pr_url_parts("https://github.com/owner/repo/pull/1?tab=x"), None);
    }

    // The following cases were migrated from `merge_poller::parse_pr_number`'s
    // unit tests when that lenient parser was consolidated onto this helper.
    // They pin the tolerated URL decorations (trailing path, query, fragment)
    // and the strict rejections.

    #[test]
    fn pr_number_from_url_strips_query_and_fragment() {
        assert_eq!(pr_number_from_url("https://github.com/o/r/pull/123?foo=bar"), Some(123));
        assert_eq!(
            pr_number_from_url("https://github.com/o/r/pull/123#issuecomment-1"),
            Some(123)
        );
        // Query and fragment together.
        assert_eq!(
            pr_number_from_url("https://github.com/o/r/pull/123?foo=bar#frag"),
            Some(123)
        );
    }

    #[test]
    fn pr_number_from_url_stops_at_trailing_path() {
        // A further path segment (`/files`, `/commits`, …) after the number is
        // ignored; a bare trailing slash likewise leaves the number intact.
        assert_eq!(pr_number_from_url("https://github.com/o/r/pull/123/files"), Some(123));
        assert_eq!(pr_number_from_url("https://github.com/o/r/pull/123/"), Some(123));
    }

    #[test]
    fn pr_number_from_url_rejects_missing_pull_segment() {
        assert_eq!(pr_number_from_url("https://github.com/o/r/issues/123"), None);
        assert_eq!(pr_number_from_url("https://github.com/o/r"), None);
    }

    #[test]
    fn pr_number_from_url_rejects_non_numeric_tail() {
        // No leading digits after `pull/` → nothing parses.
        assert_eq!(pr_number_from_url("https://github.com/o/r/pull/abc"), None);
        assert_eq!(pr_number_from_url("https://github.com/o/r/pull/"), None);
    }

    #[test]
    fn pr_number_from_url_rejects_empty_or_garbage() {
        assert_eq!(pr_number_from_url(""), None);
        assert_eq!(pr_number_from_url("not a url at all"), None);
    }

    #[test]
    fn repo_from_pr_url_extracts_owner_repo() {
        assert_eq!(
            repo_from_pr_url("https://github.com/spinyfin/mono/pull/568"),
            Some("spinyfin/mono"),
        );
        assert_eq!(
            repo_from_pr_url("https://github.com/owner/my-repo/pull/1"),
            Some("owner/my-repo"),
        );
        assert_eq!(repo_from_pr_url("https://example.com/owner/repo/pull/1"), None);
        assert_eq!(repo_from_pr_url("not-a-url"), None);
    }

    #[test]
    fn repo_from_pr_url_lenient_tolerates_decorated_tail() {
        assert_eq!(
            repo_from_pr_url_lenient("https://github.com/spinyfin/mono/pull/568/files"),
            Some("spinyfin/mono"),
        );
        assert_eq!(
            repo_from_pr_url_lenient("https://github.com/spinyfin/mono/pull/568?tab=diff"),
            Some("spinyfin/mono"),
        );
        assert_eq!(
            repo_from_pr_url_lenient("https://github.com/spinyfin/mono/pull/568#issuecomment-1"),
            Some("spinyfin/mono"),
        );
    }

    #[test]
    fn repo_from_pr_url_lenient_matches_strict_on_canonical_urls() {
        assert_eq!(
            repo_from_pr_url_lenient("https://github.com/spinyfin/mono/pull/568"),
            Some("spinyfin/mono"),
        );
        assert_eq!(repo_from_pr_url_lenient("https://example.com/owner/repo/pull/1"), None);
        assert_eq!(repo_from_pr_url_lenient("not-a-url"), None);
    }

    #[test]
    fn pr_number_from_url_extracts_number() {
        assert_eq!(
            pr_number_from_url("https://github.com/spinyfin/mono/pull/568"),
            Some(568),
        );
        assert_eq!(pr_number_from_url("https://github.com/owner/my-repo/pull/1"), Some(1),);
        assert_eq!(pr_number_from_url("https://example.com/owner/repo/pull/1"), None);
        assert_eq!(pr_number_from_url("not-a-url"), None);
    }

    #[test]
    fn compact_pr_label_formats_owner_repo_number() {
        assert_eq!(
            compact_pr_label("https://github.com/acme/widget/pull/9").as_deref(),
            Some("acme/widget#9"),
        );
        assert_eq!(
            compact_pr_label("https://github.com/acme/widget/pull/9/files").as_deref(),
            Some("acme/widget#9"),
        );
        assert_eq!(
            compact_pr_label("https://github.com/acme/widget/pull/9?tab=files").as_deref(),
            Some("acme/widget#9"),
        );
        assert_eq!(compact_pr_label("https://example.com/acme/widget/pull/9"), None);
        assert_eq!(compact_pr_label("not-a-url"), None);
    }

    #[test]
    fn repo_pr_label_formats_repo_number() {
        assert_eq!(
            repo_pr_label("https://github.com/brianduff/isse/pull/259").as_deref(),
            Some("isse#259"),
        );
        assert_eq!(
            repo_pr_label("https://github.com/spinyfin/mono/pull/4215/files?w=1").as_deref(),
            Some("mono#4215"),
        );
        assert_eq!(repo_pr_label("https://example.com/not-a-pr"), None);
        assert_eq!(repo_pr_label("http://github.com/brianduff/isse/pull/259"), None);
    }

    #[test]
    fn prose_urls_allow_issues_and_autolinks_without_relaxing_pr_validation() {
        for url in [
            "https://github.com/Acme/Widget/issues/9",
            "http://github.com/Acme/Widget/issue/9",
            "github.com/Acme/Widget/pull/9",
            "<https://github.com/Acme/Widget/pull/9>",
        ] {
            assert_eq!(
                scan_pr_citations(url).iter().map(PrCitation::label).collect::<Vec<_>>(),
                ["acme/widget#9"]
            );
            assert!(canonical_pr_url(url).is_none());
        }
        assert!(scan_pr_citations("https://notgithub.com/acme/widget/pull/9").is_empty());
        assert!(canonical_pr_url("https://github.com/acme/widget/pull/9>").is_none());
    }

    #[test]
    fn prose_scanner_preserves_url_identity_and_ignores_fragments() {
        let references = scan_pr_citations("See `https://github.com/Acme/Widget/pull/09#123` and PR #10.");
        assert_eq!(
            references.iter().map(PrCitation::label).collect::<Vec<_>>(),
            ["acme/widget#9", "#10"]
        );
        assert!(scan_pr_citations("repo#12suffix").is_empty());
        let mut qualified = Vec::new();
        scan_pr_refs("repo#9, PR #10, #11, acme/widget #12", &mut qualified);
        assert_eq!(qualified, ["https://github.com/acme/widget/pull/12"]);
    }
}
