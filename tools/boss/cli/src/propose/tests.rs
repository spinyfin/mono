use clap::Parser;

use super::*;
use crate::{Cli, Commands, commands::TaskCommand};

#[test]
fn multiple_choice_flags_build_the_typed_question_and_enforce_the_choice_rules() {
    let base = [
        "boss",
        "propose",
        "done",
        "--outcome",
        "blocked",
        "--summary",
        "Need a decision",
        "--question",
        "Which rollout should I use?",
        "--answer-type",
        "multiple-choice",
        "--explanation",
        explanation::tests::VALID_CHOICE,
    ];
    let payload = |extra: &[&str]| {
        let Commands::Propose(args) = Cli::try_parse_from(base.iter().chain(extra)).ok()?.command else {
            panic!("expected propose")
        };
        payload_for(args.command.unwrap()).ok().map(|(_, payload, _)| payload)
    };
    // The options and dispositions are required with the multiple-choice type.
    assert!(Cli::try_parse_from(base).is_err());
    assert!(Cli::try_parse_from(base.iter().chain(&["--choices", "a", "b"])).is_err());
    // A multiple-choice explanation has no Yes/No sections.
    let mut with_yes_no = base;
    *with_yes_no.last_mut().unwrap() = explanation::tests::VALID;
    let Commands::Propose(args) =
        Cli::try_parse_from(
            with_yes_no
                .iter()
                .chain(&["--choices", "a", "b", "--dispositions", "resume", "resume"]),
        )
        .unwrap()
        .command
    else {
        panic!("expected propose")
    };
    assert!(payload_for(args.command.unwrap()).is_err());
    let built = payload(&[
        "--choices",
        " Gradual ",
        "Chore is obsolete, archive it",
        "--dispositions",
        "resume",
        "archive",
    ])
    .unwrap();
    assert_eq!(
        built["question"]["answer_type"],
        serde_json::json!({
            "kind": "multiple_choice",
            "choices": ["Gradual", "Chore is obsolete, archive it"],
            "options": [
                {"disposition": "resume", "label": "Gradual"},
                {"disposition": "archive", "label": "Chore is obsolete, archive it"}
            ]
        })
    );
    assert_eq!(built["question"]["text"], "Which rollout should I use?");
    // Repeating the flag accumulates, like listing the values after one flag.
    let repeated = payload(&[
        "--choices",
        "a",
        "--choices",
        "b",
        "--dispositions",
        "resume",
        "--dispositions",
        "park",
    ])
    .unwrap();
    assert_eq!(
        repeated["question"]["answer_type"]["choices"],
        serde_json::json!(["a", "b"])
    );
    for bad in [
        vec!["--choices", "only one", "--dispositions", "resume"],
        vec!["--choices", "a", "a", "--dispositions", "resume", "resume"],
        vec!["--choices", "a", " ", "--dispositions", "resume", "resume"],
        vec!["--choices", "a", "b", "--dispositions", "resume"],
        vec!["--choices", "a", "b", "--dispositions", "resume", "merge"],
        vec![
            "--choices",
            "a",
            "b",
            "--dispositions",
            "archive",
            "resume",
            "--choice-addendums",
            "not executable on archive",
            "",
        ],
        vec![
            "--choices",
            "a",
            "b",
            "c",
            "d",
            "e",
            "f",
            "g",
            "--dispositions",
            "resume",
            "resume",
            "resume",
            "resume",
            "resume",
            "resume",
            "resume",
        ],
    ] {
        assert!(payload(&bad).is_none(), "{bad:?}");
    }
    // The options belong to the multiple-choice type only.
    let yes_no_with_choices = [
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
        explanation::tests::VALID,
        "--choices",
        "a",
        "b",
    ];
    let Commands::Propose(args) = Cli::try_parse_from(yes_no_with_choices).unwrap().command else {
        panic!("expected propose")
    };
    assert!(payload_for(args.command.unwrap()).is_err());
    for flag in [vec!["--yes"], vec!["--choice", "Gradual"]] {
        assert!(Cli::try_parse_from(["boss", "task", "answer", "oq_example"].into_iter().chain(flag)).is_ok());
    }
    assert!(Cli::try_parse_from(["boss", "task", "answer", "oq_example", "--yes", "--choice", "a"]).is_err());
    // A named option answers a question whose answers are named actions.
    let Commands::Task {
        command: TaskCommand::Answer(args),
    } = Cli::try_parse_from(["boss", "task", "answer", "oq_example", "--choice", "Bypass limit"])
        .unwrap()
        .command
    else {
        panic!("expected task answer")
    };
    assert_eq!(args.choice.as_deref(), Some("Bypass limit"));
    assert!(!args.yes && !args.no);
    let targeted = payload(&[
        "--choices",
        "Remove the wait and start the worker",
        "Archive this follow-up",
        "--dispositions",
        "remove_dependency",
        "archive",
        "--choice-targets",
        "task_prereq",
        "",
    ])
    .unwrap();
    assert_eq!(
        targeted["question"]["answer_type"]["options"],
        serde_json::json!([
            {
                "disposition": "remove_dependency",
                "label": "Remove the wait and start the worker",
                "target": "task_prereq"
            },
            {"disposition": "archive", "label": "Archive this follow-up"}
        ])
    );
    let mut instruct = base;
    instruct[8] = "Run 'boss task depend rm' on it now, or archive?";
    assert!(
        payload_for({
            let Commands::Propose(args) = Cli::try_parse_from(instruct.iter().chain(&[
                "--choices",
                "a",
                "b",
                "--dispositions",
                "resume",
                "archive",
            ]))
            .unwrap()
            .command
            else {
                panic!("expected propose")
            };
            args.command.unwrap()
        })
        .is_err()
    );
}

#[test]
fn done_same_as_preserves_the_question_reference() {
    let (_, payload, _) = payload_for(command_for(&[
        "done",
        "--outcome",
        "blocked",
        "--summary",
        "Needs host setup",
        "--question",
        "Install the host script?",
        "--answer-type",
        "yes-no",
        "--same-as",
        "oq_existing",
        "--explanation",
        "Context:\nHost setup is missing.\nYes:\nResume.\nNo:\nTry another setup.\nRecommendation:\nYes.",
    ]))
    .unwrap();
    assert_eq!(payload["same_as"], "oq_existing");
}

#[test]
fn payload_for_finding_disposition_pins_wire_shapes() {
    for disposition in [
        "rejected_premise",
        "not_reproducible",
        "already_handled",
        "scope_disposition",
    ] {
        let (kind, payload, _) = payload_for(command_for(&[
            "finding-disposition",
            "--finding",
            "f_1",
            "--disposition",
            disposition,
            "--evidence",
            "src/lib.rs:42 already guards null",
        ]))
        .unwrap();
        assert_eq!(kind, ProposalKind::FindingDisposition);
        assert_eq!(
            payload,
            serde_json::json!({
                "finding_id": "f_1",
                "disposition": disposition,
                "evidence": "src/lib.rs:42 already guards null",
            })
        );
    }
}

fn command_for(args: &[&str]) -> ProposeCommand {
    let mut full = vec!["boss", "propose"];
    full.extend_from_slice(args);
    let Commands::Propose(args) = Cli::parse_from(full).command else {
        panic!("expected propose")
    };
    args.command.expect("expected a subcommand")
}
