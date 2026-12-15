//! Validate the labelled explanation before submitting a new question.

use boss_protocol::AnswerOptionLabels;

const HEADINGS: [&str; 5] = ["Context:", "Yes:", "No:", "Recommendation:", "Details:"];
/// A multiple-choice question has option buttons rather than Yes/No, so its
/// explanation carries no Yes/No sections.
const CHOICE_HEADINGS: [&str; 3] = ["Context:", "Recommendation:", "Details:"];
const EXPECTED: &str = "--explanation requires nonempty sections with labels on separate lines, in order:\nContext:\nWork and blocker\nYes:\nWhat approval authorizes\nNo:\nWhat declining means\nRecommendation:\nRecommended answer and reason\nDetails:\nTechnical evidence (omit this section if unnecessary)";
const EXPECTED_SPLIT: &str = "--explanation for a near-limit clunky --file-count question requires nonempty sections with labels on separate lines, in order, named for the two buttons (not Yes:/No:):\nContext:\nWork and blocker\nSplit:\nWhat Split does\nBypass limit:\nWhat Bypass limit does\nRecommendation:\nI recommend Split (or Bypass limit) because <reason>\nDetails:\nTechnical evidence (omit this section if unnecessary)";
const EXPECTED_NO_SPLIT: &str = "--explanation for a --file-count question with no named first PR requires nonempty sections with labels on separate lines, in order:\nContext:\nWork and blocker\nWhy no split:\nWhy no coherent split exists\nYes:\nKeep one PR (file-count exception)\nNo:\nGo find a split\nRecommendation:\nRecommended answer and reason\nDetails:\nTechnical evidence (omit this section if unnecessary)";
const EXPECTED_CHOICE: &str = "--explanation for --answer-type multiple-choice requires nonempty sections with labels on separate lines, in order, and no Yes:/No: sections:\nContext:\nWork and blocker, and what each option leads to\nRecommendation:\nRecommended option and reason\nDetails:\nTechnical evidence (omit this section if unnecessary)";
const NO_SPLIT_HEADINGS: [&str; 6] = [
    "Context:",
    "Why no split:",
    "Yes:",
    "No:",
    "Recommendation:",
    "Details:",
];
const REMAIN_BLOCKED: &str = "--explanation No: must name an actionable path the engine or the next worker will take; \"No = remain blocked\" is not a real choice. If there is only one viable path, do not ask a question.";

/// Accepts any of the shapes. The shape that must hold depends on
/// `--answer-type` and `--file-count`; `validate_for` enforces it.
pub(super) fn validate(raw: &str) -> Result<String, String> {
    let labels = AnswerOptionLabels::split_or_bypass();
    let (yes, no) = labels.headings();
    // Details is verbatim evidence: only the structural lines before it pick the shape.
    let mut structural = raw.lines().take_while(|line| line.trim() != "Details:");
    if structural.any(|line| line.trim() == yes || line.trim() == no) {
        return check(raw, &labelled_headings(&labels)).map_err(|_| EXPECTED_SPLIT.into());
    }
    check(raw, &HEADINGS)
        .or_else(|_| check(raw, &CHOICE_HEADINGS))
        .map_err(|_| EXPECTED.into())
}

/// The explanation shape a question requires.
pub(super) enum Shape {
    /// `Yes:` / `No:` sections, for a genuine Yes/No question.
    YesNo,
    /// A declared human prerequisite makes the waiting path executable.
    YesNoWait,
    /// No option sections: the buttons are the options. Auto-applied
    /// over-limit splits use this shape.
    MultipleChoice,
    /// Near-limit + clunky: Split / Bypass limit.
    SplitOrBypass,
    /// Over-limit with no named first PR: Why no split, then Yes/No.
    NoCoherentSplit,
}

fn labelled_headings(labels: &AnswerOptionLabels) -> Vec<String> {
    let (yes, no) = labels.headings();
    ["Context:", &yes, &no, "Recommendation:", "Details:"]
        .map(str::to_owned)
        .to_vec()
}

/// The explanation shape required by the question's answer type.
pub(super) fn validate_for(raw: &str, shape: Shape) -> Result<String, String> {
    match shape {
        Shape::MultipleChoice => check(raw, &CHOICE_HEADINGS).map_err(|()| EXPECTED_CHOICE.into()),
        Shape::SplitOrBypass => {
            let labels = AnswerOptionLabels::split_or_bypass();
            check(raw, &labelled_headings(&labels)).map_err(|_| EXPECTED_SPLIT.into())
        }
        Shape::NoCoherentSplit => {
            let text = check(raw, &NO_SPLIT_HEADINGS).map_err(|()| EXPECTED_NO_SPLIT.to_owned())?;
            if no_section_names_remain_blocked(&text) {
                return Err(REMAIN_BLOCKED.into());
            }
            Ok(text)
        }
        Shape::YesNoWait => check(raw, &HEADINGS).map_err(|()| EXPECTED.to_owned()),
        Shape::YesNo => {
            let text = check(raw, &HEADINGS).map_err(|()| EXPECTED.to_owned())?;
            if no_section_names_remain_blocked(&text) {
                return Err(REMAIN_BLOCKED.into());
            }
            Ok(text)
        }
    }
}

/// Phrases that describe No as "stay blocked" rather than a second path.
const REMAIN_BLOCKED_PHRASES: &[&str] = &[
    "stay blocked",
    "stays blocked",
    "staying blocked",
    "remain blocked",
    "remains blocked",
    "remaining blocked",
    "leaves the work blocked",
    "leave the work blocked",
    "leaves the task blocked",
    "leave the task blocked",
    "a different approach would be needed",
];
const STAY_WORDS: &[&str] = &["stay", "stays", "staying", "remain", "remains", "leave", "leaves"];
const BLOCKED_WORDS: &[&str] = &["blocked", "parked"];

fn no_section_names_remain_blocked(raw: &str) -> bool {
    remain_blocked_language(
        &boss_protocol::explanation_no_section(raw)
            .unwrap_or_default()
            .to_ascii_lowercase(),
    )
}

fn remain_blocked_language(body: &str) -> bool {
    if REMAIN_BLOCKED_PHRASES.iter().any(|phrase| body.contains(phrase)) {
        return true;
    }
    let tokens: Vec<&str> = body
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|token| !token.is_empty())
        .collect();
    for (index, token) in tokens.iter().enumerate() {
        if !STAY_WORDS.contains(token) {
            continue;
        }
        let lo = index.saturating_sub(6);
        let hi = (index + 6).min(tokens.len().saturating_sub(1));
        let window = &tokens[lo..=hi];
        if window.iter().any(|word| BLOCKED_WORDS.contains(word)) {
            return true;
        }
        if window.windows(2).any(|pair| pair == ["on", "hold"]) {
            return true;
        }
    }
    false
}

fn check<H: AsRef<str>>(raw: &str, headings: &[H]) -> Result<String, ()> {
    // Details is the last heading; every heading before it is required.
    let required = headings.len() - 1;
    let mut next = 0;
    let mut has_content = false;
    for line in raw.lines().map(str::trim) {
        // Details is verbatim evidence, including any label-like lines.
        if next < headings.len() && headings.iter().any(|heading| heading.as_ref() == line) {
            if line != headings[next].as_ref() || (next > 0 && !has_content) {
                return Err(());
            }
            next += 1;
            has_content = false;
        } else if !line.is_empty() {
            if next == 0 || (next < headings.len() && matches!(line, "Yes:" | "No:")) {
                return Err(());
            }
            has_content = true;
        }
    }
    if next < required || !has_content {
        return Err(());
    }
    Ok(raw.into())
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::Cli;
    use clap::Parser;

    #[test]
    fn human_wait_accepts_waiting_explanation_and_requires_gate_flags() {
        let explanation = "Context:\nThe window has not been confirmed.\nYes:\nProceed now.\nNo:\nWork stays blocked until a person confirms the window.\nRecommendation:\nNo, wait for confirmation.";
        let base = [
            "boss",
            "propose",
            "done",
            "--outcome",
            "blocked",
            "--summary",
            "Window not confirmed",
            "--answer-type",
            "yes-no-wait",
            "--question",
            "Proceed now?",
            "--explanation",
            explanation,
        ];
        let payload = |extra: &[&str]| {
            let crate::Commands::Propose(parsed) =
                Cli::try_parse_from(base.iter().copied().chain(extra.iter().copied()))
                    .unwrap()
                    .command
            else {
                panic!("propose expected")
            };
            super::super::payload_for(parsed.command.unwrap())
        };
        assert!(payload(&[]).is_err());
        assert!(payload(&["--prerequisite-name", "Confirm the window"]).is_err());
        let (_, value, _) = payload(&[
            "--prerequisite-name",
            "Confirm the window",
            "--prerequisite-brief",
            "A person confirms the maintenance window is open.",
        ])
        .unwrap();
        let question: boss_protocol::OperatorQuestion = serde_json::from_value(value["question"].clone()).unwrap();
        assert!(matches!(
            question.answer_type,
            boss_protocol::OperatorAnswerType::YesNoWait { .. }
        ));
        assert_eq!(question.explanation, explanation);
        assert!(validate_for(explanation, Shape::YesNo).is_err());
    }

    pub(crate) const VALID: &str = "Context:\nWork is blocked.\nYes:\nApprove a small fix.\nNo:\nShip the smaller change instead.\nRecommendation:\nYes, to finish the work.";
    pub(crate) const REMAIN_BLOCKED: &str = "Context:\nWork is blocked.\nYes:\nApprove a small fix.\nNo:\nWork stays blocked.\nRecommendation:\nYes, to finish the work.";

    #[test]
    fn accepts_optional_details_and_preserves_evidence() {
        for text in [
            VALID.to_owned(),
            format!("{VALID}\nDetails:\nEvidence\nContext:\nverbatim"),
        ] {
            assert_eq!(validate(&text).unwrap(), text);
        }
        assert!(validate(&VALID.replace('\n', "\r\n")).is_ok());
    }

    pub(crate) const VALID_SPLIT: &str = "Context:\nThe change is too big for one PR.\nSplit:\nLand the first capability as its own PR, then finish the rest.\nBypass limit:\nKeep one PR with a one-time exception.\nRecommendation:\nI recommend Bypass limit because the change is one unit.";

    #[test]
    fn leftover_split_explanations_are_accepted_at_clap_time() {
        assert!(
            validate(VALID_SPLIT).is_ok(),
            "a leftover Split/Bypass explanation still parses"
        );
        let with_details = format!("{VALID_SPLIT}\nDetails:\nEvidence\nYes:\nverbatim");
        assert!(validate(&with_details).is_ok());
        assert!(validate_for(VALID_SPLIT, Shape::YesNo).is_err());
        assert!(validate_for(VALID_SPLIT, Shape::SplitOrBypass).is_ok());
        assert!(
            validate_for(VALID_SPLIT, Shape::MultipleChoice).is_ok(),
            "Split/Bypass lines are leftover content under Context"
        );
        for text in [
            VALID_SPLIT.replace("Split:", "Yes:"),
            VALID_SPLIT.replace("Bypass limit:\nKeep one PR with a one-time exception.\n", ""),
            VALID_SPLIT.replace("Land the first capability as its own PR, then finish the rest.", ""),
            format!("{VALID_SPLIT}\nDetails:\n "),
            VALID_SPLIT.replace("Context:", "Preamble\nContext:"),
        ] {
            let error = validate(&text).unwrap_err();
            assert!(
                error.contains("Split:") && error.contains("Bypass limit:"),
                "{text}: {error}"
            );
        }
    }

    pub(crate) const VALID_CHOICE: &str =
        "Context:\nThe rollout needs a strategy.\nRecommendation:\nGradual, to limit risk.";

    #[test]
    fn file_count_flags_mark_an_over_limit_split() {
        let base = [
            "boss",
            "propose",
            "done",
            "--outcome",
            "blocked",
            "--summary",
            "The change is over the file-count limit",
            "--answer-type",
            "create-prerequisite-task",
            "--explanation",
            VALID_CHOICE,
            "--prerequisite-name",
            "Extract the first PR",
            "--prerequisite-brief",
            "Land the first capability as its own PR.",
        ];
        assert!(Cli::try_parse_from(base.iter().copied().chain(["--file-count", "48"])).is_err());
        let flags = ["--file-count", "48", "--file-count-limit", "30"];
        let crate::Commands::Propose(args) = Cli::try_parse_from(base.iter().copied().chain(flags)).unwrap().command
        else {
            panic!("expected propose")
        };
        let (_, payload, _) = super::super::payload_for(args.command.unwrap()).unwrap();
        let answer_type = &payload["question"]["answer_type"];
        assert_eq!(answer_type["kind"], "create_prerequisite_task");
        assert_eq!(answer_type["file_count_bypass"]["files"], 48);
        assert_eq!(answer_type["file_count_bypass"]["limit"], 30);
        assert_eq!(
            payload["question"]["text"],
            "Split this 48-file change (limit 30) by landing 'Extract the first PR' first."
        );
        assert!(
            answer_type.get("option_labels").is_none(),
            "an over-limit split must not offer a bypass option: {answer_type}"
        );
        assert!(
            !payload.to_string().contains("Bypass limit"),
            "an over-limit split must not emit Bypass limit: {payload}"
        );
        let explained_as = |text: &'static str| -> Vec<&'static str> {
            base.iter()
                .map(|arg| if *arg == VALID_CHOICE { text } else { *arg })
                .collect()
        };
        let crate::Commands::Propose(args) = Cli::try_parse_from(explained_as(VALID).into_iter().chain(flags))
            .unwrap()
            .command
        else {
            panic!("expected propose")
        };
        let error = super::super::payload_for(args.command.unwrap())
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("multiple-choice") && error.contains("Recommendation:"),
            "{error}"
        );
        let crate::Commands::Propose(args) = Cli::try_parse_from(explained_as(VALID)).unwrap().command else {
            panic!("expected propose")
        };
        let (_, ordinary, _) = super::super::payload_for(args.command.unwrap()).unwrap();
        assert!(ordinary["question"]["answer_type"].get("option_labels").is_none());
        for bad in [
            ["--file-count", "30", "--file-count-limit", "30"],
            ["--file-count", "0", "--file-count-limit", "30"],
            ["--file-count", "48", "--file-count-limit", "0"],
        ] {
            let crate::Commands::Propose(args) = Cli::try_parse_from(base.iter().copied().chain(bad)).unwrap().command
            else {
                panic!("expected propose")
            };
            assert!(super::super::payload_for(args.command.unwrap()).is_err(), "{bad:?}");
        }
        let crate::Commands::Propose(args) = Cli::try_parse_from([
            "boss",
            "propose",
            "done",
            "--outcome",
            "blocked",
            "--summary",
            "s",
            "--question",
            "Approve?",
            "--answer-type",
            "yes-no",
            "--explanation",
            VALID,
            "--file-count",
            "48",
            "--file-count-limit",
            "30",
        ])
        .unwrap()
        .command
        else {
            panic!("expected propose")
        };
        assert!(super::super::payload_for(args.command.unwrap()).is_err());
    }

    #[test]
    fn clap_reports_choice_headings_for_a_file_count_split() {
        let cli = Cli::try_parse_from([
            "boss",
            "propose",
            "done",
            "--outcome",
            "blocked",
            "--summary",
            "Split needed",
            "--answer-type",
            "create-prerequisite-task",
            "--prerequisite-name",
            "First capability",
            "--prerequisite-brief",
            "Land the first capability",
            "--file-count",
            "48",
            "--file-count-limit",
            "30",
            "--explanation",
            VALID,
        ])
        .unwrap();
        let crate::Commands::Propose(args) = cli.command else {
            panic!("expected propose")
        };
        let error = super::super::payload_for(args.command.unwrap())
            .unwrap_err()
            .to_string();
        assert!(error.contains(EXPECTED_CHOICE), "{error}");
    }

    pub(crate) const VALID_NO_SPLIT: &str = "Context:\nToo tangled to split.\nWhy no split:\nStorage and protocol share generated types.\nYes:\nKeep one PR with a one-time exception.\nNo:\nGo find a split along a capability boundary.\nRecommendation:\nYes, because the generated tree is one unit.";

    fn propose_create_prereq(extra: &[&str]) -> crate::propose::ProposeCommand {
        let mut args = vec![
            "boss",
            "propose",
            "done",
            "--outcome",
            "blocked",
            "--summary",
            "File-count split",
            "--answer-type",
            "create-prerequisite-task",
        ];
        args.extend_from_slice(extra);
        let crate::Commands::Propose(parsed) = Cli::try_parse_from(args).unwrap().command else {
            panic!("expected propose")
        };
        parsed.command.unwrap()
    }

    #[test]
    fn near_limit_clunky_asks_split_or_bypass() {
        let (_, payload, _) = super::super::payload_for(propose_create_prereq(&[
            "--explanation",
            VALID_SPLIT,
            "--prerequisite-name",
            "Extract the first PR",
            "--prerequisite-brief",
            "Land the first capability as its own PR.",
            "--file-count",
            "33",
            "--file-count-limit",
            "30",
            "--split-clunky-reason",
            "shared generated types",
        ]))
        .unwrap();
        let answer_type = &payload["question"]["answer_type"];
        assert_eq!(answer_type["file_count_bypass"]["files"], 33);
        assert_eq!(
            answer_type["file_count_bypass"]["split_clunky_reason"],
            "shared generated types"
        );
        assert_eq!(answer_type["option_labels"]["yes"], "Split");
        assert_eq!(answer_type["option_labels"]["no"], "Bypass limit");
        let text = payload["question"]["text"].as_str().unwrap();
        assert!(text.contains("3 files (10%)"), "{text}");
    }

    #[test]
    fn near_limit_clean_split_has_no_bypass_option() {
        let (_, payload, _) = super::super::payload_for(propose_create_prereq(&[
            "--explanation",
            VALID_CHOICE,
            "--prerequisite-name",
            "Extract the first PR",
            "--prerequisite-brief",
            "Land the first capability as its own PR.",
            "--file-count",
            "33",
            "--file-count-limit",
            "30",
        ]))
        .unwrap();
        let answer_type = &payload["question"]["answer_type"];
        assert!(answer_type.get("option_labels").is_none());
        assert!(answer_type["file_count_bypass"].get("split_clunky_reason").is_none());
    }

    #[test]
    fn far_over_clunky_reason_is_rejected() {
        let error = super::super::payload_for(propose_create_prereq(&[
            "--explanation",
            VALID_SPLIT,
            "--prerequisite-name",
            "Extract the first PR",
            "--prerequisite-brief",
            "Land the first capability.",
            "--file-count",
            "37",
            "--file-count-limit",
            "30",
            "--split-clunky-reason",
            "shared generated types",
        ]))
        .unwrap_err()
        .to_string();
        assert!(error.contains("20%") && error.contains("37"), "{error}");
    }

    #[test]
    fn no_coherent_split_asks_yes_or_no() {
        let (_, payload, _) = super::super::payload_for(propose_create_prereq(&[
            "--explanation",
            VALID_NO_SPLIT,
            "--file-count",
            "48",
            "--file-count-limit",
            "30",
        ]))
        .unwrap();
        assert_eq!(
            payload["question"]["text"],
            "This 48-file change (limit 30) has no coherent split. Keep it in one PR?"
        );
        assert_eq!(payload["question"]["answer_type"]["name"], "");
        assert!(payload["question"]["answer_type"].get("option_labels").is_none());
    }

    #[test]
    fn details_quoting_split_headings_do_not_change_the_shape() {
        let quoted = "\nDetails:\nQuoted question:\nSplit:\nLand the first PR.\nBypass limit:\nKeep one PR.";
        for (text, extra) in [
            (format!("{VALID}{quoted}"), vec!["--question", "Approve the fix?"]),
            (
                format!("{VALID_CHOICE}{quoted}"),
                vec![
                    "--choices",
                    "Gradual",
                    "All at once",
                    "--dispositions",
                    "resume",
                    "resume",
                    "--question",
                    "Which rollout?",
                ],
            ),
        ] {
            assert_eq!(validate(&text).unwrap(), text);
            let kind = if extra.contains(&"--choices") {
                "multiple-choice"
            } else {
                "yes-no"
            };
            let mut args = vec![
                "boss",
                "propose",
                "done",
                "--outcome",
                "blocked",
                "--summary",
                "Blocked",
                "--answer-type",
                kind,
                "--explanation",
                &text,
            ];
            args.extend(extra);
            let cli = Cli::try_parse_from(args).unwrap();
            let crate::Commands::Propose(parsed) = cli.command else {
                panic!("expected propose")
            };
            super::super::payload_for(parsed.command.unwrap()).unwrap();
        }
    }

    #[test]
    fn multiple_choice_requires_the_short_shape_and_rejects_yes_no() {
        assert!(validate_for(VALID_CHOICE, Shape::MultipleChoice).is_ok());
        assert!(
            validate_for(
                &format!("{VALID_CHOICE}\nDetails:\nEvidence\nYes:\nverbatim"),
                Shape::MultipleChoice
            )
            .is_ok()
        );
        assert!(validate_for(VALID, Shape::MultipleChoice).is_err());
        assert!(validate_for(VALID_CHOICE, Shape::YesNo).is_err());
        for text in [
            VALID_CHOICE.replace("Gradual, to limit risk.", ""),
            VALID_CHOICE.replace("Recommendation:", "Yes:\nA\nNo:\nB\nRecommendation:"),
            VALID_CHOICE.replace("Context:", "Preamble\nContext:"),
        ] {
            assert!(validate_for(&text, Shape::MultipleChoice).is_err(), "{text}");
        }
        assert!(validate(VALID_CHOICE).is_ok());
    }

    #[test]
    fn both_question_types_reject_malformed_explanations() {
        let invalid = [
            "Why".to_owned(),
            format!("Preamble\n{VALID}"),
            VALID.replace("Context:", "Context: inline"),
            VALID.replace("Yes:\nApprove a small fix.\n", ""),
            VALID.replace("Yes:", "No:"),
            VALID.replace("Approve a small fix.", "  "),
            VALID.replace("Yes, to finish the work.", ""),
            format!("{VALID}\nDetails:\n  "),
        ];
        for kind in ["yes-no", "create-prerequisite-task"] {
            for text in &invalid {
                let mut args = vec![
                    "boss",
                    "propose",
                    "done",
                    "--outcome",
                    "blocked",
                    "--summary",
                    "Blocked",
                    "--answer-type",
                    kind,
                    "--explanation",
                    text,
                ];
                if kind == "yes-no" {
                    args.extend(["--question", "Approve the fix?"]);
                } else {
                    args.extend([
                        "--prerequisite-name",
                        "Fix fixture",
                        "--prerequisite-brief",
                        "Repair fixture",
                    ]);
                }
                let cli = Cli::try_parse_from(args).expect("malformed explanation still parses");
                let crate::Commands::Propose(parsed) = cli.command else {
                    panic!("expected propose")
                };
                let error = super::super::payload_for(parsed.command.unwrap())
                    .expect_err("must reject malformed explanation")
                    .to_string();
                assert!(error.contains(EXPECTED), "{error}");
            }
        }
    }

    #[test]
    fn rejects_no_equals_remain_blocked() {
        assert_eq!(
            validate_for(REMAIN_BLOCKED, Shape::YesNo).unwrap_err(),
            super::REMAIN_BLOCKED
        );
        assert!(validate_for(VALID, Shape::YesNo).is_ok());
        assert!(validate_for(VALID_CHOICE, Shape::MultipleChoice).is_ok());
        for no in [
            "The work remains blocked.",
            "No leaves the task blocked; a different approach would be needed.",
            "Stay blocked until a split is approved.",
            "The work stays parked.",
            "Leave this on hold until a split is approved.",
        ] {
            let text = VALID.replace("Ship the smaller change instead.", no);
            assert!(
                validate_for(&text, Shape::YesNo)
                    .unwrap_err()
                    .contains("remain blocked"),
                "{no}"
            );
        }
        for no in [
            "Fix the blocked import here and drop the remaining refactor.",
            "Fix the blocked import here and drop the files left over.",
            "Ship the 12 remaining files; the blocked job is fixed separately.",
            "Ship the files left; the blocked job is fixed separately.",
        ] {
            assert!(validate_for(&VALID.replace("Ship the smaller change instead.", no), Shape::YesNo).is_ok());
        }
        let details_no = format!("{VALID}\nDetails:\nEvidence\nNo:\nWork stays blocked.\nverbatim");
        assert!(
            validate_for(&details_no, Shape::YesNo).is_ok(),
            "a No: line inside Details must not re-enter the remain-blocked scan"
        );
    }
}
