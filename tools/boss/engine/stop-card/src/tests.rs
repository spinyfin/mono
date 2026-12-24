use super::*;
use boss_protocol::validate_gatekeeper_card;

const ADD_PROVENANCE: &str = "Add the stored provenance and withdraw the link when code appears.";

fn doc_link_question() -> OperatorQuestion {
    OperatorQuestion {
        text: "Add persisted provenance for doc-only pointers so they can be withdrawn?".into(),
        answer_type: OperatorAnswerType::YesNo,
        explanation: format!(
            "Context:\nA doc-only PR gets a doc link. If a later revision adds code, the link stays.\n\
             Yes:\n{ADD_PROVENANCE}\n\
             No:\nShip without it; a stale doc link can remain after a revision adds code.\n\
             Recommendation:\nNo, the stale link is rare and low impact, and the schema cost is real."
        ),
    }
}

fn assert_valid(question: &OperatorQuestion) {
    validate_gatekeeper_card(question).unwrap();
    let OperatorAnswerType::MultipleChoice { options, .. } = &question.answer_type else {
        panic!("a stop card is multiple choice");
    };
    for option in options {
        if let Some(addendum) = &option.addendum {
            assert!(
                question.explanation.contains(addendum),
                "`{}` adds text the card does not show",
                option.label
            );
        }
    }
}

fn option<'a>(question: &'a OperatorQuestion, label: &str) -> &'a OperatorChoiceOption {
    question.answer_type.choice_option(label).unwrap()
}

#[test]
fn a_finding_question_becomes_fix_it_or_leave_it() {
    let card = paired_card(&doc_link_question(), Some(Decline::Archive), "evidence").unwrap();
    assert_valid(&card);
    assert_eq!(card.text, doc_link_question().text);
    assert_eq!(option(&card, FIX_IT).disposition, ChoiceDisposition::Restart);
    assert_eq!(option(&card, FIX_IT).addendum.as_deref(), Some(ADD_PROVENANCE));
    assert_eq!(option(&card, LEAVE_IT).disposition, ChoiceDisposition::Archive);
    assert!(card.explanation.contains("this item is archived"));
    assert!(
        card.explanation
            .contains("Recommendation:\nLeave it, the stale link is rare")
    );
    assert!(!card.explanation.to_lowercase().contains("edit brief"));
}

#[test]
fn declining_keeps_a_pull_request_and_the_other_findings() {
    let parked = paired_card(&doc_link_question(), Some(Decline::Park), "evidence").unwrap();
    assert_valid(&parked);
    assert_eq!(option(&parked, LEAVE_IT).disposition, ChoiceDisposition::Park);

    let rest = paired_card(&doc_link_question(), Some(Decline::FinishRest), "evidence").unwrap();
    assert_valid(&rest);
    assert_eq!(option(&rest, LEAVE_IT).disposition, ChoiceDisposition::Restart);
    assert_eq!(option(&rest, LEAVE_IT).addendum.as_deref(), Some(FINISH_REST));
}

#[test]
fn a_question_about_no_finding_keeps_yes_and_no() {
    let card = paired_card(&doc_link_question(), None, "evidence").unwrap();
    assert_valid(&card);
    for label in ["Yes", "No"] {
        assert_eq!(option(&card, label).disposition, ChoiceDisposition::Restart);
        assert!(option(&card, label).addendum.is_some());
    }
}

#[test]
fn a_choice_question_keeps_its_buttons_and_executable_actions() {
    let asked = OperatorQuestion {
        text: "Which rollout?".into(),
        answer_type: OperatorAnswerType::multiple_choice(vec![
            OperatorChoiceOption::resume_with_addendum("Gradual", "Roll out to one product first."),
            OperatorChoiceOption::park("Wait"),
        ]),
        explanation: "Context:\nA migration is needed.\nGradual:\nOne product first.\nWait:\nNothing happens.\n\
                      Recommendation:\nGradual.\nDetails:\nnotes"
            .into(),
    };
    let card = paired_card(&asked, None, "evidence").unwrap();
    assert_valid(&card);
    assert_eq!(option(&card, "Gradual").disposition, ChoiceDisposition::Restart);
    assert_eq!(option(&card, "Wait").disposition, ChoiceDisposition::Park);
    assert!(
        card.explanation
            .contains("Added to the brief: Roll out to one product first.")
    );
    assert!(card.explanation.ends_with("Details:\nnotes\n\nevidence"));
}

#[test]
fn a_stop_with_nothing_prepared_takes_a_typed_answer() {
    let card = open_card("Worker explanation (verbatim):\nStopped.");
    assert_valid(&card);
    assert!(card.answer_type.accepts_typed_reply());
    assert!(card.answer_type.choice_option(RERUN).is_none());
}

#[test]
fn only_a_temporary_failure_offers_a_rerun() {
    let card = temporary_card("The runner lost its network.");
    assert_valid(&card);
    assert_eq!(option(&card, RERUN).disposition, ChoiceDisposition::Restart);
}

#[test]
fn a_prepared_change_is_shown_even_when_the_wording_omits_it() {
    let answer_type = prepared_answer_type("Include the missing column.");
    let explanation = "Context:\nThe brief omits a column.\nFix it:\nIt is added.\nLeave it:\nThe item is parked.\n\
                       Recommendation:\nFix it.";
    let shown = with_visible_changes(explanation, &answer_type);
    assert!(shown.contains("Added to the brief: Include the missing column.\nLeave it:"));
    assert_eq!(with_visible_changes(&shown, &answer_type), shown);
}
