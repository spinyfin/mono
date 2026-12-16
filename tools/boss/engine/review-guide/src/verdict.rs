//! Shape of the performance verdict line in a guide's Evidence section.
//!
//! Whether a PR is about performance is the generator's call, so a guide with
//! no verdict line is accepted. A guide that states one must put it first and
//! complete it. Whether the numbers are comparable cannot be checked here.

use boss_pr_template::HeadingToken;

const MEASURED: [&str; 3] = ["faster", "slower", "no measurable change"];
const UNPROVEN: &str = "unproven";

/// Check the `Verdict:` line of the `## Evidence` section, if it has one.
pub(crate) fn validate_verdict(raw: &str, headings: &[HeadingToken]) -> Result<(), &'static str> {
    let Some(evidence) = headings
        .iter()
        .find(|heading| heading.level == 2 && heading.title == "Evidence")
    else {
        return Ok(());
    };
    let mut fenced = false;
    let mut first = true;
    for line in crate::section_body(raw, headings, evidence).lines() {
        // Models bold or bullet the label; neither changes what it says.
        let plain = line.replace("**", "");
        let plain = plain.trim().trim_start_matches("- ");
        if plain.is_empty() {
            continue;
        }
        if plain.starts_with("```") || plain.starts_with("~~~") {
            fenced = !fenced;
        } else if !fenced && let Some(verdict) = plain.strip_prefix("Verdict:") {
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
    let (percent, absolute): (Vec<_>, Vec<_>) = number
        .find_iter(detail)
        .partition(|found| found.as_str().ends_with('%'));
    if percent.is_empty() || absolute.is_empty() {
        return Err("it must give the size of the change, both absolute and percent");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::{GuideValidationIssue, validate_guide_output_with_resolver};
    use boss_pr_review_sources::SourcePacket;

    fn validate(evidence: &str) -> Result<(), Vec<GuideValidationIssue>> {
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
        validate_guide_output_with_resolver(&guide, &packet, |_, _, _, _| false).map(drop)
    }

    #[test]
    fn comparable_numbers_give_a_verdict_with_delta_and_percent() {
        for evidence in [
            "Verdict: faster — build 669.7 s → 467.9 s, -201.8 s (-30.1%)\n\nSame host, cold cache.",
            "**Verdict:** slower — peak memory 200 MB → 230 MB, +30 MB (+15%)",
            "Verdict: no measurable change — p50 10.0 s → 10.1 s, +0.1 s (+1%)",
        ] {
            assert_eq!(validate(evidence), Ok(()), "{evidence}");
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
    }

    #[test]
    fn an_incomplete_or_misplaced_verdict_is_refused() {
        for evidence in [
            "Verdict: faster",
            "Verdict: faster — 30% less time",
            "Verdict: faster — 669.7 s → 467.9 s",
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
}
