//! Shape of the performance verdict line in a guide's Evidence section.
//!
//! Whether a PR is about performance is the generator's call, so a guide with
//! no verdict line is accepted. A guide that states one must put it first and
//! complete it. Whether the numbers are comparable cannot be checked here.

use boss_pr_template::HeadingToken;

const MEASURED: [&str; 3] = ["faster", "slower", "no measurable change"];
const UNPROVEN: &str = "unproven";

/// Whether the runtime's current guide policy asks for the verdict check.
///
/// The policy is passed separately from the guide's structure so turning the
/// `review_guide_concise_format` flag off restores the previous acceptance
/// behaviour for verdicts and concrete change references.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConciseCheckPolicy {
    Required,
    Skipped,
}

impl ConciseCheckPolicy {
    pub const fn from_concise_enabled(concise_enabled: bool) -> Self {
        if concise_enabled { Self::Required } else { Self::Skipped }
    }
}

/// Check the `Verdict:` line of the `## Evidence` section, if it has one.
pub(crate) fn validate_verdict(
    raw: &str,
    headings: &[HeadingToken],
    policy: ConciseCheckPolicy,
) -> Result<(), &'static str> {
    if policy == ConciseCheckPolicy::Skipped {
        return Ok(());
    }
    let Some(evidence) = headings
        .iter()
        .find(|heading| heading.level == 2 && heading.title == "Evidence")
    else {
        return Ok(());
    };
    let body = crate::section_body(raw, headings, evidence);
    let fences = boss_pr_template::fenced_code_block_ranges(body);
    let mut first = true;
    let mut offset = 0usize;
    for segment in body.split_inclusive('\n') {
        let start = offset;
        offset += segment.len();
        if fences.iter().any(|range| start < range.end && offset > range.start) {
            if !segment.trim().is_empty() {
                first = false;
            }
            continue;
        }
        // Models bold or bullet the label; neither changes what it says.
        let line = segment.trim_end_matches('\n').trim_end_matches('\r');
        let plain = line.replace("**", "");
        let plain = plain.trim().trim_start_matches("- ");
        if plain.is_empty() {
            continue;
        }
        if let Some(verdict) = plain.strip_prefix("Verdict:") {
            if !first {
                return Err("it must be the first line of the section");
            }
            return validate_statement(verdict.trim());
        }
        first = false;
    }
    Ok(())
}

fn validate_statement(statement: &str) -> Result<(), &'static str> {
    let lower = statement.to_ascii_lowercase();
    if let Some(reason) = lower.strip_prefix(UNPROVEN) {
        return if reason.chars().any(char::is_alphanumeric) {
            Ok(())
        } else {
            Err("`unproven` must say why on the same line")
        };
    }
    let Some(detail) = MEASURED.iter().find_map(|word| lower.strip_prefix(word)) else {
        return Err("it must start with faster, slower, no measurable change or unproven");
    };
    let number = regex::Regex::new(r"\d+(?:[.,]\d+)*\s*%?").expect("static regex");
    let mut quantities = detail.split(';').map(str::trim).filter(|quantity| !quantity.is_empty());
    let Some(first) = quantities.next() else {
        return Err("it must give the size of the change, both absolute and percent");
    };
    for quantity in std::iter::once(first).chain(quantities) {
        validate_quantity(quantity, &number)?;
    }
    Ok(())
}

/// One semicolon-separated quantity: `build 10 s → 5 s, -5 s (-50%)`.
///
/// Checking quantities separately keeps one metric's numbers from filling in
/// another's missing absolute value or percentage. Digit runs embedded in a
/// metric name (`p95`) or a reference (`#123`) are not figures.
fn validate_quantity(quantity: &str, number: &regex::Regex) -> Result<(), &'static str> {
    let Some((before, after)) = quantity.split_once('→').or_else(|| quantity.split_once("->")) else {
        return Err("each quantity must show its before → after values");
    };
    if !has_standalone_figure(before, number, false)
        || !has_standalone_figure(after, number, false)
        || !has_standalone_figure(quantity, number, true)
    {
        return Err("each quantity must give an absolute change and a percent change");
    }
    Ok(())
}

fn has_standalone_figure(text: &str, number: &regex::Regex, percent: bool) -> bool {
    number.find_iter(text).any(|found| {
        let attached_to_name_or_reference = text[..found.start()]
            .chars()
            .next_back()
            .is_some_and(|previous| previous == '#' || previous.is_alphabetic());
        !attached_to_name_or_reference && found.as_str().ends_with('%') == percent
    })
}

#[cfg(test)]
mod tests {
    use crate::{ConciseCheckPolicy, GuideValidationIssue, validate_guide_output_with_resolver};
    use boss_pr_review_sources::SourcePacket;

    fn validate(evidence: &str) -> Result<(), Vec<GuideValidationIssue>> {
        validate_with_policy(evidence, ConciseCheckPolicy::Required)
    }

    fn validate_with_policy(evidence: &str, policy: ConciseCheckPolicy) -> Result<(), Vec<GuideValidationIssue>> {
        let packet = SourcePacket::builder()
            .schema_version(3)
            .canonical_pr_url("https://github.com/acme/widgets/pull/7")
            .pr_number(7)
            .title("Cache widget lookups")
            .base_repository("acme/widgets")
            .head_repository("acme/widgets")
            .observed_base_sha("1".repeat(40))
            .merge_base_sha("1".repeat(40))
            .head_sha("2".repeat(40))
            .files(Vec::new())
            .omissions(Vec::new())
            .build();
        let guide = format!(
            "# Guide\n\n## Orientation\n\nA change.\n\n## Core implementation\n\nA cache.\n\n## Evidence\n\n{evidence}\n"
        );
        validate_guide_output_with_resolver(&guide, &packet, policy, |_, _, _, _| false).map(drop)
    }

    #[test]
    fn comparable_numbers_give_a_verdict_with_delta_and_percent() {
        for evidence in [
            "Verdict: faster — build 669.7 s → 467.9 s, -201.8 s (-30.1%)\n\nSame host, cold cache.",
            "**Verdict:** slower — peak memory 200 MB → 230 MB, +30 MB (+15%)",
            "Verdict: no measurable change — p50 10.0 s → 10.1 s, +0.1 s (+1%)",
            "Verdict: faster — build 10 s -> 5 s, -5 s (-50%)",
        ] {
            assert_eq!(validate(evidence), Ok(()), "{evidence}");
        }
    }

    #[test]
    fn several_quantities_are_checked_separately_on_one_line() {
        assert_eq!(
            validate(
                "Verdict: faster — build 669.7 s → 467.9 s, -201.8 s (-30.1%); peak memory 200 MB → 230 MB, +30 MB (+15%)"
            ),
            Ok(())
        );
        for evidence in [
            // The build quantity has no percentage; memory's must not fill it in.
            "Verdict: faster — build 10 s → 5 s, -5 s; memory 8 MB → 4 MB (-50%)",
            // Nor may build's percentage satisfy memory's missing one.
            "Verdict: faster — build 10 s → 5 s, -5 s (-50%); memory 8 MB → 4 MB, -4 MB",
            "Verdict: faster\n- build 10 s → 5 s, -5 s (-50%)",
        ] {
            let issues = validate(evidence).expect_err(evidence);
            assert!(
                matches!(issues.as_slice(), [GuideValidationIssue::InvalidVerdict { .. }]),
                "{evidence}: {issues:?}"
            );
        }
    }

    #[test]
    fn non_comparable_numbers_give_unproven_with_a_reason() {
        assert_eq!(
            validate("Verdict: unproven — the baseline is production and the after-run is local.\n\n669.7 s; 467.9 s."),
            Ok(())
        );
    }

    #[test]
    fn a_guide_without_a_performance_claim_needs_no_verdict() {
        assert_eq!(validate("No behavioural evidence reported."), Ok(()));
        assert_eq!(validate("Output:\n```text\nVerdict: allow\n```"), Ok(()));
        assert_eq!(validate("Output:\n````md\n```\nVerdict: allow\n```\n````"), Ok(()));
        assert_eq!(
            validate("Output:\n- example\n  ```text\n  Verdict: allow\n  ```"),
            Ok(())
        );
    }

    #[test]
    fn an_incomplete_or_misplaced_verdict_is_refused() {
        for evidence in [
            "Verdict: faster",
            "Verdict: faster — 30% less time",
            "Verdict: faster — 669.7 s → 467.9 s",
            "Verdict: faster — p95 latency 30% lower",
            "Verdict: faster — p95 latency 30% lower, x86 build #123 unchanged",
            "Verdict: faster — p95 latency 30% lower → unchanged",
            "Verdict: faster — x86 build #123 30% lower → unchanged",
            "Verdict: unproven —",
            "Verdict: better — 10 s → 5 s, -5 s (-50%)",
            "Before: 669.7 s.\n\nVerdict: unproven — no after-run.",
        ] {
            let issues = validate(evidence).expect_err(evidence);
            assert!(
                matches!(issues.as_slice(), [GuideValidationIssue::InvalidVerdict { .. }]),
                "{evidence}: {issues:?}"
            );
        }
    }

    #[test]
    fn the_runtime_policy_can_skip_only_the_verdict_check() {
        let evidence = "Verdict: faster — 30% less time";
        assert!(validate(evidence).is_err());
        assert_eq!(
            validate_with_policy(evidence, ConciseCheckPolicy::Skipped),
            Ok(()),
            "turning the concise-format flag off must restore the old acceptance"
        );
        assert_eq!(
            ConciseCheckPolicy::from_concise_enabled(true),
            ConciseCheckPolicy::Required
        );
        assert_eq!(
            ConciseCheckPolicy::from_concise_enabled(false),
            ConciseCheckPolicy::Skipped
        );
    }
}
