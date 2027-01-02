use clap::Parser;

use super::*;
use crate::{Cli, Commands, commands::TaskCommand};

#[test]
fn refused_done_keeps_exit_six_and_names_the_next_proposal() {
    for reason in [
        "Merge-queue CI verification required: missing evidence",
        "question needs a valid explanation",
    ] {
        let error = proposal_next_action(ProposalKind::RunDone, CliError::application(reason));
        assert_eq!(error.exit_code(), std::process::ExitCode::from(6));
        let message = error.to_string();
        assert!(message.starts_with(reason));
        assert!(message.contains("propose blocked --reason"));
        assert!(message.contains("propose done --outcome blocked --summary"));
        assert!(message.contains("exit code, error output"));
        assert!(message.contains("evidence-unavailable:"));
        assert!(message.contains("does not end the run"));
        assert!(!message.contains("[blocked]"));
    }
}

#[test]
fn a_refusal_at_the_limit_is_recognized_from_the_engine_and_from_the_hub() {
    let refusal = |code| boss_protocol::ProposalSubmissionError::new(code, "refused");
    let hub = |code| FrontendEvent::WorkerGatewayResult {
        status: "hub_decision".to_owned(),
        value: serde_json::json!({ "receipt": { "decision": { "code": 2, "result": refusal(code) } } }),
    };
    let local = |code| FrontendEvent::ProposalRejected { error: refusal(code) };
    assert!(refused_at_limit(&local(ProposalErrorCode::RateLimited)));
    assert!(refused_at_limit(&hub(ProposalErrorCode::RateLimited)));
    assert!(!refused_at_limit(&local(ProposalErrorCode::NotAccepted)));
    assert!(!refused_at_limit(&hub(ProposalErrorCode::NotAccepted)));
}

#[test]
fn proposal_next_action_preserves_validation_and_transport_errors() {
    let error = proposal_next_action(ProposalKind::RunDone, CliError::usage("summary is required"));
    assert_eq!(error.exit_code(), std::process::ExitCode::from(2));
    assert!(error.to_string().contains("correct the reported arguments"));
    let error = proposal_next_action(
        ProposalKind::RunDone,
        CliError::engine_unavailable("socket unavailable"),
    );
    assert_eq!(error.exit_code(), std::process::ExitCode::from(5));
    assert_eq!(error.to_string(), "socket unavailable");
    let error = proposal_next_action(ProposalKind::ReviewGuide, CliError::application("invalid guide"));
    assert_eq!(error.to_string(), "invalid guide");
}

#[test]
fn done_retains_exact_failed_command_from_evidence_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("blocked.json");
    let evidence = serde_json::json!({
        "command": "cube workspace local-rebase --pr 42 --json",
        "exit_code": 255, "output": "packed-refs lock could not be obtained\nretry failed"
    });
    std::fs::write(&path, evidence.to_string()).unwrap();
    let cli = Cli::try_parse_from([
        "boss",
        "propose",
        "done",
        "--outcome",
        "blocked",
        "--summary",
        "Rebase failed",
        "--blocked-command-evidence-file",
        path.to_str().unwrap(),
    ])
    .unwrap();
    let Commands::Propose(args) = cli.command else {
        panic!("expected propose")
    };
    let (_, payload, _) = payload_for(args.command.unwrap()).unwrap();
    assert_eq!(payload["blocked_command_evidence"], evidence);
}

#[test]
fn operator_question_flags_require_a_complete_question_and_typed_answer() {
    let base = [
        "boss",
        "propose",
        "done",
        "--outcome",
        "blocked",
        "--summary",
        "Need approval",
    ];
    for flags in [
        vec!["--question", "Approve?"],
        vec!["--answer-type", "yes-no"],
        vec!["--explanation", explanation::tests::VALID],
        vec![
            "--question",
            "Approve?",
            "--answer-type",
            "prompt",
            "--explanation",
            explanation::tests::VALID,
        ],
    ] {
        assert!(Cli::try_parse_from(base.iter().copied().chain(flags)).is_err());
    }
    let flags = [
        "--question",
        "Approve?",
        "--answer-type",
        "yes-no",
        "--explanation",
        explanation::tests::VALID,
    ];
    let cli = Cli::try_parse_from(base.iter().copied().chain(flags)).unwrap();
    let Commands::Propose(args) = cli.command else {
        panic!("expected propose")
    };
    let (_, payload, _) = payload_for(args.command.unwrap()).unwrap();
    assert_eq!(payload["question"]["answer_type"]["kind"], "yes_no");
    assert_eq!(payload["question"]["text"], "Approve?");
    assert_eq!(payload["question"]["explanation"], explanation::tests::VALID);
    for flags in [vec![], vec!["--yes", "--no"]] {
        assert!(Cli::try_parse_from(["boss", "task", "answer", "oq_example"].into_iter().chain(flags)).is_err());
    }
    for flag in ["--yes", "--no"] {
        assert!(Cli::try_parse_from(["boss", "task", "answer", "oq_example", flag]).is_ok());
    }
}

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
fn prerequisite_answer_types_parse_with_each_explanation_source_without_a_question() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("explanation.txt");
    std::fs::write(&file, explanation::tests::VALID).unwrap();
    let sources = [
        vec!["--explanation", explanation::tests::VALID],
        vec!["--explanation-file", file.to_str().unwrap()],
        std::iter::once("--explanation")
            .chain(explanation::tests::VALID.lines())
            .collect(),
    ];
    let references = [
        vec![],
        vec!["--prerequisite-id", "task_example"],
        vec!["--prerequisite-pr", "https://github.com/acme/widget/pull/9"],
        vec!["--prerequisite-pr", "acme/widget#9"],
        vec!["--prerequisite-pr", "9"],
        vec!["--prerequisite-id", "task_example", "--prerequisite-pr", "9"],
    ];
    for kind in ["link-prerequisite-task", "create-prerequisite-task"] {
        for reference in &references {
            if kind == "link-prerequisite-task" && reference.is_empty() {
                continue;
            }
            for source in &sources {
                let mut argv = vec![
                    "boss",
                    "propose",
                    "done",
                    "--outcome",
                    "blocked",
                    "--summary",
                    "Need other work first",
                    "--answer-type",
                    kind,
                ];
                if kind == "create-prerequisite-task" {
                    argv.extend([
                        "--prerequisite-name",
                        "Fix fixture",
                        "--prerequisite-brief",
                        "Repair fixture",
                    ]);
                }
                argv.extend(reference);
                argv.extend(source);
                let Commands::Propose(args) = Cli::try_parse_from(&argv)
                    .unwrap_or_else(|error| panic!("{argv:?}: {error}"))
                    .command
                else {
                    panic!("expected propose")
                };
                payload_for(args.command.unwrap()).unwrap();

                argv.extend(["--question", "Wait for the other work?"]);
                let Commands::Propose(args) = Cli::try_parse_from(&argv).unwrap().command else {
                    panic!("expected propose")
                };
                let error = payload_for(args.command.unwrap()).unwrap_err();
                let expected = match kind {
                    "link-prerequisite-task" => {
                        "--question does not apply to --answer-type link-prerequisite-task; the engine words the question from the existing task it resolves"
                    }
                    _ => {
                        "--question does not apply to --answer-type create-prerequisite-task; the engine words the question from --prerequisite-name"
                    }
                };
                assert_eq!(error.to_string(), expected);
            }
        }
    }
}

#[test]
fn question_bearing_answer_types_require_question_at_parse_time() {
    for kind in ["yes-no", "yes-no-wait", "multiple-choice"] {
        let mut argv = vec![
            "boss",
            "propose",
            "done",
            "--outcome",
            "blocked",
            "--summary",
            "Need a decision",
            "--answer-type",
            kind,
            "--explanation",
            explanation::tests::VALID,
        ];
        match kind {
            "yes-no-wait" => argv.extend([
                "--prerequisite-name",
                "Confirm window",
                "--prerequisite-brief",
                "Confirm maintenance window",
            ]),
            "multiple-choice" => argv.extend([
                "--choices",
                "Gradual",
                "Immediate",
                "--dispositions",
                "resume",
                "resume",
            ]),
            _ => {}
        }
        let error = Cli::try_parse_from(argv).unwrap_err();
        assert_eq!(error.kind(), clap::error::ErrorKind::MissingRequiredArgument);
        assert!(error.to_string().contains("--question <QUESTION>"), "{error}");
    }
}

#[test]
fn prerequisite_question_flags_travel_together_and_build_the_typed_question() {
    let base = [
        "boss",
        "propose",
        "done",
        "--outcome",
        "blocked",
        "--summary",
        "CI needs a fix on main first",
        "--answer-type",
        "create-prerequisite-task",
        "--explanation",
        explanation::tests::VALID,
    ];
    // Name and brief are required for an ordinary prerequisite. clap
    // cannot express that (they are omitted for a no-coherent-split
    // file-count question), so payload_for refuses the empty pair.
    let Commands::Propose(args) = Cli::try_parse_from(base).unwrap().command else {
        panic!("expected propose")
    };
    assert!(payload_for(args.command.unwrap()).is_err());
    let Commands::Propose(args) =
        Cli::try_parse_from(base.iter().copied().chain(["--prerequisite-name", "Fix fixture"]))
            .unwrap()
            .command
    else {
        panic!("expected propose")
    };
    assert!(payload_for(args.command.unwrap()).is_err());
    let flags = [
        "--prerequisite-name",
        " Fix fixture ",
        "--prerequisite-brief",
        "Stand-alone brief",
    ];
    let cli = Cli::try_parse_from(base.iter().copied().chain(flags)).unwrap();
    let Commands::Propose(args) = cli.command else {
        panic!("expected propose")
    };
    let (_, payload, _) = payload_for(args.command.unwrap()).unwrap();
    let answer_type = &payload["question"]["answer_type"];
    assert_eq!(answer_type["kind"], "create_prerequisite_task");
    assert_eq!(answer_type["brief"], "Stand-alone brief");
    assert_eq!(
        payload["question"]["text"],
        "Create prerequisite task 'Fix fixture'? This task will wait for it."
    );

    // The two shapes do not mix flags.
    let with_question = base.iter().copied().chain(flags).chain(["--question", "Approve?"]);
    let Commands::Propose(args) = Cli::try_parse_from(with_question).unwrap().command else {
        panic!("expected propose")
    };
    assert!(payload_for(args.command.unwrap()).is_err());
    let yes_no_with_prerequisite = [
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
        "--prerequisite-name",
        "x",
        "--prerequisite-brief",
        "y",
    ];
    let Commands::Propose(args) = Cli::try_parse_from(yes_no_with_prerequisite).unwrap().command else {
        panic!("expected propose")
    };
    assert!(payload_for(args.command.unwrap()).is_err());
}

#[test]
fn create_prerequisite_flags_preserve_explicit_pr() {
    let argv = [
        "boss",
        "propose",
        "done",
        "--outcome",
        "blocked",
        "--summary",
        "Need existing work",
        "--answer-type",
        "create-prerequisite-task",
        "--prerequisite-name",
        "Different proposed name",
        "--prerequisite-brief",
        "Finish the existing work",
        "--prerequisite-pr",
        "https://github.com/acme/widget/pull/9",
        "--explanation",
        explanation::tests::VALID,
    ];
    let Commands::Propose(args) = Cli::try_parse_from(argv).unwrap().command else {
        panic!("expected propose")
    };
    let (_, payload, _) = payload_for(args.command.unwrap()).unwrap();
    assert_eq!(
        payload["question"]["answer_type"]["existing_pr"],
        "https://github.com/acme/widget/pull/9"
    );
    assert_eq!(payload["question"]["answer_type"]["kind"], "create_prerequisite_task");
    let blank = argv.map(|arg| {
        if arg == "https://github.com/acme/widget/pull/9" {
            " "
        } else {
            arg
        }
    });
    let Commands::Propose(args) = Cli::try_parse_from(blank).unwrap().command else {
        panic!("expected propose");
    };
    assert!(payload_for(args.command.unwrap()).is_err());
}

#[test]
fn link_prerequisite_flags_require_an_id_or_pr_and_build_the_typed_question() {
    let base = [
        "boss",
        "propose",
        "done",
        "--outcome",
        "blocked",
        "--summary",
        "Need the other PR first",
        "--answer-type",
        "link-prerequisite-task",
        "--explanation",
        explanation::tests::VALID,
    ];
    assert!(Cli::try_parse_from(base).is_ok());
    let Commands::Propose(args) = Cli::try_parse_from(base).unwrap().command else {
        panic!("expected propose")
    };
    assert!(payload_for(args.command.unwrap()).is_err());
    let flags = ["--prerequisite-pr", " https://github.com/acme/widget/pull/9 "];
    let Commands::Propose(args) = Cli::try_parse_from(base.iter().copied().chain(flags)).unwrap().command else {
        panic!("expected propose")
    };
    let (_, payload, _) = payload_for(args.command.unwrap()).unwrap();
    let answer_type = &payload["question"]["answer_type"];
    assert_eq!(answer_type["kind"], "link_prerequisite_task");
    assert_eq!(answer_type["existing_pr"], "https://github.com/acme/widget/pull/9");
    assert_eq!(
        payload["question"]["text"],
        "Wait for the existing work this request names? This task will wait for it."
    );
    let with_name = base
        .iter()
        .copied()
        .chain(flags)
        .chain(["--prerequisite-name", "x", "--prerequisite-brief", "y"]);
    let Commands::Propose(args) = Cli::try_parse_from(with_name).unwrap().command else {
        panic!("expected propose")
    };
    assert!(payload_for(args.command.unwrap()).is_err());
}

#[test]
fn blocked_question_rejects_a_remain_blocked_no() {
    let args = [
        "boss",
        "propose",
        "done",
        "--outcome",
        "blocked",
        "--summary",
        "The scope needs authorization",
        "--question",
        "Approve the extra files?",
        "--answer-type",
        "yes-no",
        "--explanation",
        explanation::tests::REMAIN_BLOCKED,
    ];
    let Commands::Propose(args) = Cli::try_parse_from(args).unwrap().command else {
        panic!("expected propose")
    };
    let err = payload_for(args.command.unwrap()).unwrap_err();
    assert!(err.to_string().contains("remain blocked"), "{err}");
}

fn parse_propose(args: &[&str]) -> ProposeArgs {
    let mut full = vec!["boss", "propose"];
    full.extend_from_slice(args);
    match Cli::parse_from(full).command {
        Commands::Propose(args) => args,
        other => panic!("expected Commands::Propose, got {other:?}"),
    }
}

#[test]
fn effort_escalation_parses() {
    let args = parse_propose(&[
        "effort-escalation",
        "--level",
        "large",
        "--reason",
        "multi-subsystem race",
    ]);
    match args.command {
        Some(ProposeCommand::EffortEscalation(a)) => {
            assert_eq!(a.level, EffortLevelArg::Large);
            assert_eq!(a.reason, "multi-subsystem race");
        }
        other => panic!("expected EffortEscalation, got {other:?}"),
    }
}

#[test]
fn effort_escalation_help_says_max_is_human_only() {
    use clap::CommandFactory;
    let mut cmd = Cli::command();
    let propose = cmd.find_subcommand_mut("propose").expect("propose");
    let sub = propose
        .find_subcommand_mut("effort-escalation")
        .expect("effort-escalation");
    let mut buf = Vec::new();
    sub.write_long_help(&mut buf).unwrap();
    let help = String::from_utf8(buf).unwrap();
    assert!(help.contains("Automatic application stops at `large`"), "{help}");
    assert!(help.contains("only a human can set `max`"), "{help}");
}

#[test]
fn project_plan_parses_file_and_render_only_mode() {
    let submit = parse_propose(&["project-plan", "--file", "plan.json"]);
    match submit.command {
        Some(ProposeCommand::ProjectPlan(args)) => {
            assert_eq!(args.file, PathBuf::from("plan.json"));
            assert!(args.render_markdown.is_none());
        }
        other => panic!("expected ProjectPlan, got {other:?}"),
    }

    let render = parse_propose(&[
        "project-plan",
        "--file",
        "plan.json",
        "--render-markdown",
        "breakdown.md",
    ]);
    match render.command {
        Some(ProposeCommand::ProjectPlan(args)) => {
            assert_eq!(args.render_markdown, Some(PathBuf::from("breakdown.md")));
        }
        other => panic!("expected ProjectPlan render, got {other:?}"),
    }

    let stdout = parse_propose(&["project-plan", "--file", "plan.json", "--render-markdown"]);
    match stdout.command {
        Some(ProposeCommand::ProjectPlan(args)) => {
            assert_eq!(args.render_markdown, Some(PathBuf::from("-")));
        }
        other => panic!("expected ProjectPlan stdout render, got {other:?}"),
    }
}

#[test]
fn blocked_parses() {
    let args = parse_propose(&["blocked", "--reason", "need direction"]);
    match args.command {
        Some(ProposeCommand::Blocked(a)) => assert_eq!(a.reason, "need direction"),
        other => panic!("expected Blocked, got {other:?}"),
    }
}

#[test]
fn attention_body_and_body_file_are_mutually_exclusive() {
    let result = Cli::try_parse_from([
        "boss",
        "propose",
        "attention",
        "--title",
        "t",
        "--body",
        "b",
        "--body-file",
        "b.md",
    ]);
    assert!(result.is_err());
}

#[test]
fn attention_body_file_parses() {
    let args = parse_propose(&["attention", "--title", "t", "--body-file", "b.md"]);
    match args.command {
        Some(ProposeCommand::Attention(a)) => {
            assert_eq!(a.title, "t");
            assert_eq!(a.body, None);
            assert_eq!(a.body_file, Some(PathBuf::from("b.md")));
        }
        other => panic!("expected Attention, got {other:?}"),
    }
}

#[test]
fn design_question_parses_all_fields() {
    let args = parse_propose(&[
        "design-question",
        "--type",
        "yes-no",
        "--question",
        "Gate behind a flag?",
        "--heading",
        "rollout",
        "--recommendation",
        "Yes, so it can be turned off.",
    ]);
    match args.command {
        Some(ProposeCommand::DesignQuestion(a)) => {
            assert_eq!(a.question, "Gate behind a flag?");
            assert_eq!(a.heading, "rollout");
            assert_eq!(a.recommendation, "Yes, so it can be turned off.");
            assert!(a.choices.is_empty());
        }
        other => panic!("expected DesignQuestion, got {other:?}"),
    }
    let mc = parse_propose(&[
        "design-question",
        "--type",
        "multiple-choice",
        "--question",
        "One table or two?",
        "--heading",
        "data-model",
        "--recommendation",
        "One table.",
        "--choices",
        "one",
        "--choices",
        "two",
    ]);
    match mc.command {
        Some(ProposeCommand::DesignQuestion(a)) => {
            assert_eq!(a.choices, vec!["one".to_owned(), "two".to_owned()]);
        }
        other => panic!("expected DesignQuestion multiple-choice, got {other:?}"),
    }
}

#[test]
fn followup_task_parses_all_fields() {
    let args = parse_propose(&[
        "followup-task",
        "--name",
        "n",
        "--description-file",
        "d.md",
        "--effort",
        "small",
        "--work-kind",
        "chore",
        "--rationale",
        "r",
    ]);
    match args.command {
        Some(ProposeCommand::FollowupTask(a)) => {
            assert!(!a.list);
            assert_eq!(a.name.as_deref(), Some("n"));
            assert_eq!(a.description_file, Some(PathBuf::from("d.md")));
            assert_eq!(a.effort, Some(EffortLevelArg::Small));
            assert_eq!(a.work_kind, Some(ProposedWorkKindArg::Chore));
            assert_eq!(a.rationale.as_deref(), Some("r"));
        }
        other => panic!("expected FollowupTask, got {other:?}"),
    }
}

#[test]
fn followup_task_catalogue_shape_parses_and_brief_is_not_a_flag() {
    // The progression verb catalogue teaches this invocation; clap must
    // accept it so a progression agent following its brief does not get a
    // usage error.
    assert!(
        Cli::try_parse_from([
            "boss",
            "propose",
            "followup-task",
            "--name",
            "n",
            "--description",
            "d",
            "--rationale",
            "r",
        ])
        .is_ok()
    );
    assert!(
        Cli::try_parse_from(["boss", "propose", "followup-task", "--name", "n", "--brief", "d"]).is_err(),
        "followup-task takes --description, not --brief"
    );
    let list_args = parse_propose(&["followup-task", "--list", "--state", "rejected"]);
    match list_args.command {
        Some(ProposeCommand::FollowupTask(a)) => {
            assert!(a.list);
            assert_eq!(a.state, Some(ProposalStateArg::Rejected));
            assert!(a.name.is_none());
            assert!(a.rationale.is_none());
        }
        other => panic!("expected FollowupTask --list, got {other:?}"),
    }
}

#[test]
fn automation_outcome_produced_task_parses() {
    let args = parse_propose(&["automation-outcome", "--produced-task", "task_abc"]);
    match args.command {
        Some(ProposeCommand::AutomationOutcome(a)) => {
            assert_eq!(a.produced_task, Some("task_abc".to_owned()));
            assert!(!a.skip);
        }
        other => panic!("expected AutomationOutcome, got {other:?}"),
    }
}

#[test]
fn automation_outcome_skip_requires_reason() {
    let result = Cli::try_parse_from(["boss", "propose", "automation-outcome", "--skip"]);
    assert!(result.is_err());
}

#[test]
fn automation_outcome_produced_task_and_skip_conflict() {
    let result = Cli::try_parse_from([
        "boss",
        "propose",
        "automation-outcome",
        "--produced-task",
        "task_abc",
        "--skip",
    ]);
    assert!(result.is_err());
}

#[test]
fn pr_created_parses() {
    let args = parse_propose(&["pr-created", "--url", "https://github.com/o/r/pull/123"]);
    match args.command {
        Some(ProposeCommand::PrCreated(a)) => {
            assert_eq!(a.url, "https://github.com/o/r/pull/123");
            assert_eq!(a.branch, None);
        }
        other => panic!("expected PrCreated, got {other:?}"),
    }
}

#[test]
fn review_guide_payload_uses_literal_markdown_without_an_execution_flag() {
    let body = "# Guide\n## Problem\nA `code` example and an apostrophe.";
    let (kind, payload, key) = payload_for(command_for(&["review-guide", "--body", body])).unwrap();
    assert_eq!(kind, ProposalKind::ReviewGuide);
    assert_eq!(payload["body_markdown"], body);
    assert!(key.is_none());
    assert!(Cli::try_parse_from(["boss", "propose", "review-guide", "--body", body, "--run-id", "other"]).is_err());
}

#[test]
fn review_ingress_commands_parse() {
    let args = parse_propose(&[
        "review-report",
        "--batch-id",
        "rvb_1",
        "--target-sha",
        "head_1",
        "--body-file",
        "report.json",
    ]);
    match args.command {
        Some(ProposeCommand::ReviewReport(args)) => {
            assert_eq!(args.batch, "rvb_1");
            assert_eq!(args.target_sha, "head_1");
            assert_eq!(args.body_file, PathBuf::from("report.json"));
        }
        other => panic!("expected ReviewReport, got {other:?}"),
    }

    let args = parse_propose(&[
        "review-verdict",
        "--batch-id",
        "rvb_1",
        "--verdict-file",
        "verdict.json",
    ]);
    match args.command {
        Some(ProposeCommand::ReviewVerdict(args)) => {
            assert_eq!(args.batch, "rvb_1");
            assert_eq!(args.verdict_file, PathBuf::from("verdict.json"));
        }
        other => panic!("expected ReviewVerdict, got {other:?}"),
    }
}

#[test]
fn list_parses_with_kind_and_state_filters() {
    let args = parse_propose(&["--list", "--kind", "blocked", "--state", "rejected"]);
    assert!(args.list);
    assert_eq!(args.kind, Some(ProposalKindArg::Blocked));
    assert_eq!(args.state, Some(ProposalStateArg::Rejected));
    assert!(args.command.is_none());
}

#[test]
fn list_kind_filter_without_list_flag_is_rejected() {
    let result = Cli::try_parse_from(["boss", "propose", "--kind", "blocked"]);
    assert!(result.is_err());
}

#[test]
fn idempotency_key_override_parses() {
    let args = parse_propose(&["blocked", "--reason", "r", "--idempotency-key", "my-key"]);
    match args.command {
        Some(ProposeCommand::Blocked(a)) => assert_eq!(a.common.idempotency_key, Some("my-key".to_owned())),
        other => panic!("expected Blocked, got {other:?}"),
    }
}

#[test]
fn resolve_text_or_file_reads_file_contents() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("body.md");
    std::fs::write(&path, "hello\nworld\n").unwrap();
    let resolved = resolve_text_or_file("body", None, Some(path)).unwrap();
    assert_eq!(resolved, "hello\nworld\n");
}

#[test]
fn resolve_text_or_file_requires_one() {
    let err = resolve_text_or_file("body", None, None).unwrap_err();
    assert!(matches!(err, CliError::Usage(_)));
}

#[test]
fn read_json_object_file_requires_a_json_object() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("report.json");
    std::fs::write(&path, "[]").unwrap();
    assert!(matches!(read_json_object_file("report", path), Err(CliError::Usage(_))));
}

#[test]
fn flag_hint_maps_known_fields() {
    assert_eq!(
        flag_hint_for_field(ProposalKind::EffortEscalation, "requested_level"),
        Some("--level")
    );
    for (kind, field, flag) in [
        (ProposalKind::RunDone, "question", "--question"),
        (ProposalKind::RunDone, "question.text", "--question"),
        (ProposalKind::RunDone, "question.answer_type.kind", "--answer-type"),
        (
            ProposalKind::RunDone,
            "question.explanation",
            "--explanation / --explanation-file",
        ),
        (ProposalKind::Wait, "reason", "--reason"),
        (ProposalKind::Wait, "duration_secs", "--duration"),
        (ProposalKind::Wait, "waiting_on", "--waiting-on"),
    ] {
        assert_eq!(flag_hint_for_field(kind, field), Some(flag));
    }
    assert_eq!(flag_hint_for_field(ProposalKind::PrCreated, "unknown_field"), None);
}

fn command_for(args: &[&str]) -> ProposeCommand {
    parse_propose(args).command.expect("expected a subcommand")
}

#[test]
fn progression_verbs_pin_their_wire_shapes() {
    let dir = tempfile::tempdir().unwrap();
    let brief = dir.path().join("brief.md");
    std::fs::write(&brief, "Fix the fixture.\n").unwrap();
    let brief = brief.to_str().unwrap();
    let shape = |args: &[&str]| {
        let (kind, payload, key) = payload_for(command_for(args)).unwrap();
        assert!(key.is_none());
        (kind, payload)
    };
    assert_eq!(
        shape(&["supersede-revision", "task_revision", "--reason", "Unstarted wait"]),
        (
            ProposalKind::SupersedeRevision,
            serde_json::json!({"revision":"task_revision", "reason":"Unstarted wait"})
        )
    );
    assert_eq!(
        shape(&["revise", "--brief-file", brief]),
        (ProposalKind::Revise, serde_json::json!({"brief": "Fix the fixture.\n"}))
    );
    assert_eq!(
        shape(&["precursor", "--name", "Fix it on main", "--brief", "Standalone."]),
        (
            ProposalKind::Precursor,
            serde_json::json!({"name": "Fix it on main", "brief": "Standalone."})
        )
    );
    assert_eq!(
        shape(&["depend", "--on", "task_12"]),
        (ProposalKind::Depend, serde_json::json!({"on": "task_12"}))
    );
    assert_eq!(
        shape(&["undepend", "--on", "task_x"]),
        (ProposalKind::Undepend, serde_json::json!({"on": "task_x"}))
    );
    assert_eq!(
        shape(&["redispatch"]),
        (ProposalKind::Redispatch, serde_json::json!({}))
    );
    assert_eq!(
        shape(&["redispatch", "--brief-addendum", "The blocker is stale."]),
        (
            ProposalKind::Redispatch,
            serde_json::json!({"brief_addendum": "The blocker is stale."})
        )
    );
    assert_eq!(
        shape(&["clear-signal", "--reason", "merge_conflict"]),
        (
            ProposalKind::ClearSignal,
            serde_json::json!({"reason": "merge_conflict"})
        )
    );
    let revision = "T9";
    assert_eq!(
        shape(&["archive-revision", revision, "--reason", "dead; parent is green"]),
        (
            ProposalKind::ArchiveRevision,
            serde_json::json!({"revision": revision, "reason": "dead; parent is green"})
        )
    );
    assert_eq!(shape(&["unblock"]), (ProposalKind::Unblock, serde_json::json!({})));
}

#[test]
fn supersede_revision_help_describes_replacement() {
    use clap::CommandFactory;
    let mut cmd = Cli::command();
    let propose = cmd.find_subcommand_mut("propose").expect("propose");
    let sub = propose
        .find_subcommand_mut("supersede-revision")
        .expect("supersede-revision");
    let mut buf = Vec::new();
    sub.write_long_help(&mut buf).unwrap();
    let help = String::from_utf8(buf).unwrap();
    assert!(help.contains("replace an unstarted automatic revision"), "{help}");
    assert!(help.contains("queued rebase has made no progress"), "{help}");
    assert!(!help.contains("Why it is dead."), "{help}");
    assert!(!help.contains("The revision to archive"), "{help}");
}

#[test]
fn progression_verbs_reject_malformed_invocations() {
    for args in [
        vec!["revise", "--brief", "a", "--brief-file", "b.md"],
        vec!["precursor", "--brief", "no name"],
        vec!["depend"],
        vec!["clear-signal", "--reason", "worker_failed"],
        vec!["archive-revision", "T1"],
        vec!["redispatch", "--brief-addendum", "a", "--brief-addendum-file", "b.md"],
    ] {
        let mut full = vec!["boss", "propose"];
        full.extend(&args);
        assert!(Cli::try_parse_from(full).is_err(), "{args:?} should not parse");
    }
    // A brief is required, as text or as a readable file.
    assert!(payload_for(command_for(&["revise"])).is_err());
    assert!(payload_for(command_for(&["revise", "--brief-file", "/nonexistent/brief.md"])).is_err());
}

#[test]
fn explanation_file_builds_the_same_question_as_inline_explanation() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("explanation.txt");
    std::fs::write(&file, explanation::tests::VALID).unwrap();
    let path = file.to_str().unwrap();
    let question_from = |args: &[&str]| {
        let (_, payload, _) = payload_for(command_for(args)).unwrap();
        payload["question"].clone()
    };
    let inline = [
        "done",
        "--outcome",
        "blocked",
        "--summary",
        "Need a decision",
        "--question",
        "Approve the retry?",
        "--answer-type",
        "yes-no",
        "--explanation",
        explanation::tests::VALID,
    ];
    let from_file = [
        "done",
        "--outcome",
        "blocked",
        "--summary",
        "Need a decision",
        "--question",
        "Approve the retry?",
        "--answer-type",
        "yes-no",
        "--explanation-file",
        path,
    ];
    assert_eq!(question_from(&inline), question_from(&from_file));
    let mut from_lines = vec![
        "done",
        "--outcome",
        "blocked",
        "--summary",
        "Need a decision",
        "--question",
        "Approve the retry?",
        "--answer-type",
        "yes-no",
        "--explanation",
    ];
    from_lines.extend(explanation::tests::VALID.lines());
    assert_eq!(question_from(&inline), question_from(&from_lines));
    assert!(
        Cli::try_parse_from([
            "boss",
            "propose",
            "done",
            "--outcome",
            "blocked",
            "--summary",
            "Need a decision",
            "--question",
            "Approve the retry?",
            "--answer-type",
            "yes-no",
            "--explanation",
            explanation::tests::VALID,
            "--explanation-file",
            path,
        ])
        .is_err(),
        "inline and file forms are mutually exclusive"
    );
    std::fs::write(&file, "not a labelled explanation").unwrap();
    let error = payload_for(command_for(&from_file)).unwrap_err();
    assert!(error.to_string().contains("Context:"), "{error}");
}

#[test]
fn explanation_dash_is_the_stdin_sentinel() {
    let cli = Cli::try_parse_from([
        "boss",
        "propose",
        "done",
        "--outcome",
        "blocked",
        "--summary",
        "Need a decision",
        "--question",
        "Approve the retry?",
        "--answer-type",
        "yes-no",
        "--explanation",
        "-",
    ])
    .unwrap();
    let Commands::Propose(args) = cli.command else {
        panic!("expected propose")
    };
    let ProposeCommand::Done(done) = args.command.unwrap() else {
        panic!("expected done")
    };
    assert_eq!(done.explanation_source.explanation, vec!["-".to_owned()]);
    assert!(done.explanation_source.explanation_file.is_none());
    let from_file = Cli::try_parse_from([
        "boss",
        "propose",
        "done",
        "--outcome",
        "blocked",
        "--summary",
        "Need a decision",
        "--question",
        "Approve the retry?",
        "--answer-type",
        "yes-no",
        "--explanation-file",
        "-",
    ])
    .unwrap();
    let Commands::Propose(args) = from_file.command else {
        panic!("expected propose")
    };
    let ProposeCommand::Done(done) = args.command.unwrap() else {
        panic!("expected done")
    };
    assert!(done.explanation_source.explanation.is_empty());
    assert_eq!(
        done.explanation_source.explanation_file.as_deref(),
        Some(Path::new("-"))
    );
}

#[test]
fn done_criterion_is_carried_beside_the_typed_payload_and_needs_a_question() {
    let base = [
        "done",
        "--outcome",
        "blocked",
        "--summary",
        "Needs the owner",
        "--question",
        "Merge it?",
        "--answer-type",
        "yes-no",
        "--explanation",
    ];
    let explanation = "Context:\nThe PR is ready.\nYes:\nMerge it.\nNo:\nLeave it.\nRecommendation:\nI recommend Yes because CI is green.";
    let mut args = base.to_vec();
    args.extend([explanation, "--criterion", "1"]);
    let (kind, payload, _) = payload_for(command_for(&args)).unwrap();
    assert_eq!(kind, ProposalKind::RunDone);
    assert_eq!(payload["criterion"], "1");
    assert_eq!(payload["question"]["text"], "Merge it?");
    // Without the flag the payload is unchanged.
    let mut plain = base.to_vec();
    plain.push(explanation);
    let (_, payload, _) = payload_for(command_for(&plain)).unwrap();
    assert!(payload.get("criterion").is_none());
    // The criterion only accompanies a question, and only 1 to 4 are meaningful.
    assert!(
        Cli::try_parse_from([
            "boss",
            "propose",
            "done",
            "--outcome",
            "delivered",
            "--summary",
            "s",
            "--criterion",
            "1"
        ])
        .is_err()
    );
    let mut out_of_range = base.to_vec();
    out_of_range.extend([explanation, "--criterion", "5"]);
    let mut full = vec!["boss", "propose"];
    full.extend(&out_of_range);
    assert!(Cli::try_parse_from(full).is_err());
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
fn done_on_answer_binds_a_board_change_to_an_answer() {
    let base = [
        "done",
        "--outcome",
        "blocked",
        "--summary",
        "Needs the owner",
        "--question",
        "Skip the build-fix?",
        "--answer-type",
        "yes-no",
        "--criterion",
        "2",
        "--explanation",
        "Context:\nc\nYes:\nIt is skipped.\nNo:\nIt runs first.\nRecommendation:\nI recommend Yes because CI is green.",
    ];
    let revision = String::from("task-rev");
    let archive = format!("yes=archive-revision {revision}");
    let start = format!("no=start {revision}");
    let mut args = base.to_vec();
    args.extend(["--on-answer", archive.as_str(), "--on-answer", start.as_str()]);
    let (kind, payload, _) = payload_for(command_for(&args)).unwrap();
    assert_eq!(kind, ProposalKind::RunDone);
    let bound = boss_protocol::run_done_answer_actions(&payload.to_string()).unwrap();
    assert_eq!(bound.len(), 2);
    assert_eq!(bound[0].answer, "yes");
    assert_eq!(
        bound[0].action,
        boss_protocol::OwnerAction::ArchiveRevision {
            revision: revision.clone()
        }
    );
    assert_eq!(
        bound[1].action,
        boss_protocol::OwnerAction::Start { item: revision.clone() }
    );
    // Without the flag the payload carries no key.
    let (_, payload, _) = payload_for(command_for(&base)).unwrap();
    assert!(payload.get(boss_protocol::ANSWER_ACTIONS_KEY).is_none());
    // A change the engine cannot make is a usage error naming the ones it can.
    let mut unknown = base.to_vec();
    let delete = format!("yes=delete {revision}");
    unknown.extend(["--on-answer", delete.as_str()]);
    let error = payload_for(command_for(&unknown)).unwrap_err().to_string();
    assert!(error.contains("archive-revision <id>"), "{error}");
    // A change is bound to an answer, so it needs a question.
    let start_only = format!("yes=start {revision}");
    assert!(
        Cli::try_parse_from([
            "boss",
            "propose",
            "done",
            "--outcome",
            "delivered",
            "--summary",
            "s",
            "--on-answer",
            start_only.as_str()
        ])
        .is_err()
    );
}

#[test]
fn payload_for_effort_escalation_pins_wire_shape() {
    let (kind, payload, _) = payload_for(command_for(&[
        "effort-escalation",
        "--level",
        "large",
        "--reason",
        "multi-subsystem race",
    ]))
    .unwrap();
    assert_eq!(kind, ProposalKind::EffortEscalation);
    assert_eq!(
        payload,
        serde_json::json!({ "requested_level": "large", "reason": "multi-subsystem race" })
    );
}

#[test]
fn payload_for_blocked_pins_wire_shape() {
    let (kind, payload, _) = payload_for(command_for(&["blocked", "--reason", "need direction"])).unwrap();
    assert_eq!(kind, ProposalKind::Blocked);
    assert_eq!(payload, serde_json::json!({ "reason": "need direction" }));
}

#[test]
fn required_human_setup_file_is_validated_and_carried_with_a_blocked_gap() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("setup.json");
    let setup = serde_json::json!({
        "action": "Enable distribution signing", "nonfunctional_without": "Releases cannot be signed",
        "human_only_reason": "Only the account owner can export the credential",
        "steps": ["Sign in and export the distribution credential", "Store the credential in Buildkite"],
        "before_merge": "The credential can be created before merge", "completion": "Buildkite has the signing credential"
    });
    std::fs::write(&path, setup.to_string()).unwrap();
    let args = [
        "deferred-scope",
        "--category",
        "blocked",
        "--blocker-kind",
        "credentials",
        "--summary",
        "Distribution setup",
        "--reason",
        "Owner account needed",
        "--unblock",
        "Export signing credential",
        "--human-setup-file",
        path.to_str().unwrap(),
    ];
    let (_, payload, _) = payload_for(command_for(&args)).unwrap();
    assert_eq!(payload["human_setup"]["steps"], setup["steps"]);
    std::fs::write(&path, r#"{"action":"Verify the release"}"#).unwrap();
    assert!(
        payload_for(command_for(&args))
            .unwrap_err()
            .to_string()
            .contains("invalid human setup")
    );
}

#[test]
fn payload_for_deferred_scope_pins_wire_shape() {
    let (kind, payload, _) = payload_for(command_for(&[
        "deferred-scope",
        "--category",
        "later",
        "--summary",
        "wiring for the third data source",
        "--reason",
        "needs a new ingestion pipeline",
    ]))
    .unwrap();
    assert_eq!(kind, ProposalKind::DeferredScope);
    assert_eq!(
        payload,
        serde_json::json!({
            "category": "later",
            "summary": "wiring for the third data source",
            "reason": "needs a new ingestion pipeline",
        })
    );

    // Missing --category is rejected by clap.
    assert!(Cli::try_parse_from(["boss", "propose", "deferred-scope", "--summary", "s", "--reason", "r",]).is_err());

    // Blocked capability gap requires --blocker-kind and --unblock.
    let (_, blocked_gap, _) = payload_for(command_for(&[
        "deferred-scope",
        "--category",
        "blocked",
        "--blocker-kind",
        "hardware/environment",
        "--unblock",
        "Run on a physical macOS GUI session",
        "--summary",
        "live restart interruption check",
        "--reason",
        "headless worker has no GUI session",
    ]))
    .unwrap();
    assert_eq!(
        blocked_gap,
        serde_json::json!({
            "category": "blocked",
            "blocker_kind": "hardware_environment",
            "unblock_condition": "Run on a physical macOS GUI session",
            "summary": "live restart interruption check",
            "reason": "headless worker has no GUI session",
        })
    );

    // Blocked owner-decision requires a structured decision question.
    assert!(
        payload_for(command_for(&[
            "deferred-scope",
            "--category",
            "blocked",
            "--blocker-kind",
            "owner-decision",
            "--unblock",
            "Owner decides policy",
            "--summary",
            "s",
            "--reason",
            "r",
        ]))
        .is_err()
    );

    let (_, decision_gap, _) = payload_for(command_for(&[
        "deferred-scope",
        "--category",
        "blocked",
        "--blocker-kind",
        "owner-decision",
        "--unblock",
        "Repo owner chooses whether staging writes are permitted",
        "--summary",
        "staging write check",
        "--reason",
        "needs policy choice",
        "--question",
        "Allow staging write checks?",
        "--explanation",
        "Context:\nVerification needs staging writes.\nYes:\nWrite to staging.\nNo:\nKeep read-only checks.\nRecommendation:\nI recommend Yes because staging is isolated.",
    ]))
    .unwrap();
    assert_eq!(decision_gap["category"], "blocked");
    assert_eq!(decision_gap["blocker_kind"], "owner_decision");
    assert_eq!(decision_gap["question"]["answer_type"]["kind"], "yes_no");
}

#[test]
fn payload_for_attention_pins_wire_shape() {
    let (kind, payload, _) = payload_for(command_for(&["attention", "--title", "t", "--body", "b"])).unwrap();
    assert_eq!(kind, ProposalKind::Attention);
    assert_eq!(payload, serde_json::json!({ "title": "t", "body_markdown": "b" }));
}

#[test]
fn payload_for_followup_task_pins_wire_shape() {
    let (kind, payload, _) = payload_for(command_for(&[
        "followup-task",
        "--name",
        "n",
        "--description",
        "d",
        "--effort",
        "small",
        "--work-kind",
        "chore",
        "--rationale",
        "r",
    ]))
    .unwrap();
    assert_eq!(kind, ProposalKind::FollowupTask);
    assert_eq!(
        payload,
        serde_json::json!({
            "proposed_name": "n",
            "proposed_description": "d",
            "rationale": "r",
            "proposed_effort": "small",
            "proposed_work_kind": "chore",
        })
    );
}

#[test]
fn payload_for_automation_outcome_produced_task_pins_wire_shape() {
    let (kind, payload, _) = payload_for(command_for(&["automation-outcome", "--produced-task", "task_abc"])).unwrap();
    assert_eq!(kind, ProposalKind::AutomationOutcome);
    assert_eq!(
        payload,
        serde_json::json!({ "outcome": "produced_task", "task_id": "task_abc" })
    );
}

#[test]
fn payload_for_automation_outcome_skip_pins_wire_shape() {
    let (kind, payload, _) = payload_for(command_for(&[
        "automation-outcome",
        "--skip",
        "--reason",
        "repo is clean",
    ]))
    .unwrap();
    assert_eq!(kind, ProposalKind::AutomationOutcome);
    assert_eq!(
        payload,
        serde_json::json!({ "outcome": "skip", "reason": "repo is clean" })
    );
}

#[test]
fn payload_for_pr_created_pins_wire_shape() {
    let (kind, payload, _) =
        payload_for(command_for(&["pr-created", "--url", "https://github.com/o/r/pull/123"])).unwrap();
    assert_eq!(kind, ProposalKind::PrCreated);
    assert_eq!(
        payload,
        serde_json::json!({ "pr_url": "https://github.com/o/r/pull/123" })
    );
}

#[test]
fn payload_for_review_ingress_pins_wire_shapes() {
    let dir = tempfile::tempdir().unwrap();
    let report = dir.path().join("report.json");
    let verdict = dir.path().join("verdict.json");
    std::fs::write(
        &report,
        r#"{"batch_id":"rvb_1","pr_url":"https://github.com/o/r/pull/1","target_sha":"head_1","phase":"pre_merge","summary":"Clean.","coverage":{"files_inspected":[],"files_omitted":[],"limitations":[]},"findings":[]}"#,
    )
    .unwrap();
    std::fs::write(&verdict, r#"{"outcome":"approved"}"#).unwrap();

    let (kind, payload, _) = payload_for(command_for(&[
        "review-report",
        "--batch-id",
        "rvb_1",
        "--target-sha",
        "head_1",
        "--body-file",
        report.to_str().unwrap(),
    ]))
    .unwrap();
    assert_eq!(kind, ProposalKind::ReviewReport);
    assert_eq!(
        payload,
        serde_json::json!({"batch_id":"rvb_1","target_sha":"head_1","report":{"batch_id":"rvb_1","pr_url":"https://github.com/o/r/pull/1","target_sha":"head_1","phase":"pre_merge","summary":"Clean.","coverage":{"files_inspected":[],"files_omitted":[],"limitations":[]},"findings":[]}})
    );

    let (kind, payload, _) = payload_for(command_for(&[
        "review-verdict",
        "--batch-id",
        "rvb_1",
        "--verdict-file",
        verdict.to_str().unwrap(),
    ]))
    .unwrap();
    assert_eq!(kind, ProposalKind::ReviewVerdict);
    assert_eq!(
        payload,
        serde_json::json!({"batch_id":"rvb_1","verdict":{"outcome":"approved"}})
    );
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

#[test]
fn payload_for_merge_intent_review_reads_the_review_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("review.json");
    std::fs::write(&path, r#"{"repaired_head":"abc","decision":"equivalent"}"#).unwrap();

    let (kind, body, _) = payload_for(command_for(&["merge-intent-review", "--file", path.to_str().unwrap()])).unwrap();
    assert_eq!(kind, ProposalKind::MergeIntentReview);
    assert_eq!(
        body,
        serde_json::json!({"repaired_head": "abc", "decision": "equivalent"})
    );
}

#[test]
fn payload_for_finding_decision_reads_decisions_file_and_checks_question_id() {
    let dir = tempfile::tempdir().unwrap();
    let decisions_path = dir.path().join("decisions.json");
    std::fs::write(
        &decisions_path,
        r#"{"decisions":[{"id":"confirmation","title":"Clean up?","asking":"A","wants":"W","increase":"I","drop":"D","choice":"Accept","reason":"R"}]}"#,
    )
    .unwrap();
    let (kind, payload, _) = payload_for(command_for(&[
        "finding-decision",
        "--question-id",
        "oq_42",
        "--file",
        decisions_path.to_str().unwrap(),
    ]))
    .unwrap();
    assert_eq!(kind, ProposalKind::FindingDecision);
    assert_eq!(payload["question_id"], serde_json::json!("oq_42"));
    assert_eq!(payload["decisions"][0]["id"], serde_json::json!("confirmation"));

    let mismatched_path = dir.path().join("mismatch.json");
    std::fs::write(&mismatched_path, r#"{"question_id":"oq_other","decisions":[]}"#).unwrap();
    let err = payload_for(command_for(&[
        "finding-decision",
        "--question-id",
        "oq_42",
        "--file",
        mismatched_path.to_str().unwrap(),
    ]))
    .unwrap_err();
    assert!(matches!(err, CliError::Usage(_)), "{err:?}");
}

#[test]
fn payload_for_wait_parses_compact_duration() {
    let (kind, payload, _) = payload_for(command_for(&[
        "wait",
        "--reason",
        "bazel test still compiling",
        "--duration",
        "30m",
        "--waiting-on",
        "pid:12",
    ]))
    .unwrap();
    assert_eq!(kind, ProposalKind::Wait);
    assert_eq!(
        payload,
        serde_json::json!({
            "duration_secs": 1800,
            "reason": "bazel test still compiling",
            "waiting_on": "pid:12",
        })
    );
}

#[test]
fn parse_wait_duration_accepts_units_and_compounds() {
    assert_eq!(parse_wait_duration_secs("90").unwrap(), 90);
    assert_eq!(parse_wait_duration_secs("30s").unwrap(), 30);
    assert_eq!(parse_wait_duration_secs("5m").unwrap(), 300);
    assert_eq!(parse_wait_duration_secs("2h").unwrap(), 7200);
    assert_eq!(parse_wait_duration_secs("1h30m").unwrap(), 5400);
    assert!(parse_wait_duration_secs("0").is_err());
    assert_eq!(parse_wait_duration_secs("2d").unwrap(), 172_800);
    assert!(parse_wait_duration_secs("").is_err());
}

#[test]
fn require_run_id_rejects_empty_value() {
    // SAFETY: single-threaded test setting/removing an env var scoped to this test.
    unsafe {
        std::env::set_var("BOSS_RUN_ID", "");
    }
    let result = require_run_id();
    unsafe {
        std::env::remove_var("BOSS_RUN_ID");
    }
    assert!(matches!(result, Err(CliError::Usage(_))));
}

#[test]
fn waiting_prerequisites_is_a_structured_done_outcome() {
    let (kind, payload, _) = payload_for(command_for(&[
        "done",
        "--outcome",
        "waiting-prerequisites",
        "--summary",
        "Waiting for recorded dependencies",
    ]))
    .unwrap();
    assert_eq!(kind, ProposalKind::RunDone);
    assert_eq!(payload["outcome"], "waiting_prerequisites");
    assert!(payload.get("question").is_none_or(serde_json::Value::is_null));
}

#[test]
fn spoke_rejection_reports_each_field_error() {
    let value = serde_json::json!({"receipt": {"decision": {
        "code": 2,
        "reason": "proposal payload is invalid: 2 field errors",
        "result": {"field_errors": [
            {"field": "entries[0]", "message": "too many files"},
            {"field": "entries[1]", "message": "missing deliverables"}
        ]}
    }}});
    let error = hub_rejection_error(&value).to_string();
    assert!(error.contains("entries[0]: too many files"));
    assert!(error.contains("entries[1]: missing deliverables"));
}

#[test]
fn main_red_flags_require_both_and_serialize_claim() {
    let base = [
        "boss",
        "propose",
        "done",
        "--outcome",
        "blocked",
        "--summary",
        "Reproduces on unmodified main",
    ];
    // Missing pair partner fails at clap parse time.
    assert!(Cli::try_parse_from(base.iter().copied().chain(["--main-red-commit", "98d12bff94ab"])).is_err());
    assert!(Cli::try_parse_from(base.iter().copied().chain(["--main-red-check", "bazel-build-test"])).is_err());

    let (kind, payload, _) = payload_for(command_for(&[
        "done",
        "--outcome",
        "blocked",
        "--summary",
        "Reproduces on unmodified main",
        "--main-red-commit",
        "98d12bff94ab",
        "--main-red-check",
        "bazel-build-test",
    ]))
    .unwrap();
    assert_eq!(kind, ProposalKind::RunDone);
    assert_eq!(payload["outcome"], "blocked");
    assert_eq!(payload["main_red"]["main_commit"], "98d12bff94ab");
    assert_eq!(payload["main_red"]["check_name"], "bazel-build-test");
}
