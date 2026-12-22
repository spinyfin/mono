//! Parse rendered revision finding sections back into structured types.

use crate::types::{ReviewFindingResolution, ReviewFindingSeverity};

/// A finding entry parsed from a revision description produced by
/// [`crate::render_revision_instructions`].
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct ParsedRevisionFinding {
    pub id: String,
    pub severity: ReviewFindingSeverity,
    pub sources: Vec<String>,
    /// The finding's title, from its `### [<severity>] <title>` heading.
    pub title: String,
    /// The finding body, without header metadata or the review summary.
    pub detail: String,
    /// The finding's file path, from its `**File:**` line. Empty when the
    /// heading had no file line.
    pub file: String,
    /// The non-code resolution the finding accepts, from its
    /// `**Required resolution:**` line.
    pub required_resolution: Option<ReviewFindingResolution>,
    /// The rationale that resolution must give, from its
    /// `**Resolution rationale:**` line.
    pub resolution_rationale: Option<String>,
}

/// One parsed `### [<severity>] <title>` finding section from a revision
/// description rendered by [`crate::render_revision_instructions`], including
/// legacy sections that omit a `**Finding id:**` line.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct ParsedRevisionSection {
    pub severity: ReviewFindingSeverity,
    pub id: Option<String>,
    pub sources: Vec<String>,
    pub category: Option<String>,
    pub title: String,
    pub detail: String,
    pub file: String,
    pub location: Option<String>,
    pub required_resolution: Option<ReviewFindingResolution>,
    pub resolution_rationale: Option<String>,
}

/// Parse all `### [<severity>] <title>` finding sections from a revision
/// description rendered by [`crate::render_revision_instructions`].
///
/// Unlike [`parse_revision_findings`], this also returns legacy sections that
/// omit `**Finding id:**`, and exposes `category` and the parenthesized
/// `location` suffix from `**File:** \`path\` (location)`.
pub fn parse_revision_finding_sections(description: &str) -> Vec<ParsedRevisionSection> {
    #[derive(Default)]
    struct Section {
        severity: Option<ReviewFindingSeverity>,
        id: Option<String>,
        sources: Vec<String>,
        category: Option<String>,
        title: String,
        detail: String,
        file: String,
        location: Option<String>,
        required_resolution: Option<ReviewFindingResolution>,
        resolution_rationale: Option<String>,
    }

    fn flush(sections: &mut Vec<ParsedRevisionSection>, section: Section) {
        if let Some(severity) = section.severity {
            sections.push(ParsedRevisionSection {
                severity,
                id: section.id,
                sources: section.sources,
                category: section.category,
                title: section.title,
                detail: section.detail.trim().to_owned(),
                file: section.file,
                location: section.location,
                required_resolution: section.required_resolution,
                resolution_rationale: section.resolution_rationale,
            });
        }
    }

    let mut sections = Vec::new();
    let mut current = Section::default();
    let mut in_header = false;

    for raw_line in description.lines() {
        let line = raw_line.trim_end();
        if let Some(rest) = line.strip_prefix("### [") {
            flush(&mut sections, std::mem::take(&mut current));
            if let Some(end) = rest.find(']') {
                current.title = rest[end + 1..].trim().to_owned();
                current.severity = match &rest[..end] {
                    "critical" => Some(ReviewFindingSeverity::Critical),
                    "high" => Some(ReviewFindingSeverity::High),
                    "medium" => Some(ReviewFindingSeverity::Medium),
                    "low" => Some(ReviewFindingSeverity::Low),
                    _ => None,
                };
                in_header = current.severity.is_some();
            } else {
                in_header = false;
            }
            continue;
        }
        if line.starts_with("**Review summary:**") {
            flush(&mut sections, std::mem::take(&mut current));
            in_header = false;
            continue;
        }
        if !in_header {
            if current.id.is_some() {
                current.detail.push_str(line);
                current.detail.push('\n');
            }
            continue;
        }
        if line.is_empty() {
            in_header = false;
            continue;
        }
        let backticked = |rest: &str| {
            rest.trim()
                .strip_prefix('`')
                .and_then(|s| s.strip_suffix('`'))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        if let Some(rest) = line.strip_prefix("**Finding id:**") {
            if let Some(id) = backticked(rest) {
                current.id = Some(id);
            }
        } else if let Some(rest) = line.strip_prefix("**Sources:**") {
            current.sources = rest.split(',').filter_map(backticked).collect();
        } else if let Some(rest) = line.strip_prefix("**Category:**") {
            current.category = Some(rest.trim().to_owned()).filter(|c| !c.is_empty());
        } else if let Some(rest) = line.strip_prefix("**Required resolution:**") {
            current.required_resolution = backticked(rest).and_then(|name| ReviewFindingResolution::parse(&name));
        } else if let Some(rest) = line.strip_prefix("**Resolution rationale:**") {
            current.resolution_rationale = Some(rest.trim().to_owned()).filter(|r| !r.is_empty());
        } else if let Some(rest) = line.strip_prefix("**File:**")
            && let Some(start) = rest.find('`')
            && let Some(end) = rest[start + 1..].find('`')
        {
            current.file = rest[start + 1..start + 1 + end].trim().to_owned();
            let tail = rest[start + 1 + end + 1..].trim();
            current.location = tail
                .strip_prefix('(')
                .and_then(|s| s.strip_suffix(')'))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
        }
    }

    flush(&mut sections, current);
    sections
}

/// Parse finding ids, severities, reviewer sources, file paths, and required
/// resolutions from a revision description rendered by
/// [`crate::render_revision_instructions`].
///
/// Only finding sections that carry a `**Finding id:** \`<id>\`` line are
/// returned. Severity is read from the enclosing `### [<severity>] ...`
/// heading, optional `**Sources:** \`a\`, \`b\`` lines are collected as
/// reviewer source names, `**File:** \`path\`` is the file identity, and the
/// optional `**Required resolution:** \`<name>\`` and `**Resolution
/// rationale:**` lines carry the structured resolution the finding accepts.
pub fn parse_revision_findings(description: &str) -> Vec<ParsedRevisionFinding> {
    parse_revision_finding_sections(description)
        .into_iter()
        .filter_map(|section| {
            let id = section.id?;
            Some(ParsedRevisionFinding {
                id,
                severity: section.severity,
                sources: section.sources,
                title: section.title,
                detail: section.detail,
                file: section.file,
                required_resolution: section.required_resolution,
                resolution_rationale: section.resolution_rationale,
            })
        })
        .collect()
}
