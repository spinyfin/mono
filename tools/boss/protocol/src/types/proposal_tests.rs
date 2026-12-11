use super::*;

#[test]
fn ambiguous_operator_question_error_round_trips_and_lists_every_open_question() {
    let err = OperatorQuestionError::Ambiguous {
        work_item_id: "task_alpha".into(),
        questions: vec![
            OpenOperatorQuestionSummary {
                id: "oq_first".into(),
                execution_id: "exec_1".into(),
                text: "Retry or park?".into(),
            },
            OpenOperatorQuestionSummary {
                id: "oq_second".into(),
                execution_id: String::new(),
                text: "Approve shared change?".into(),
            },
        ],
    };
    let json = serde_json::to_value(&err).unwrap();
    assert_eq!(json["code"], "ambiguous");
    assert_eq!(json["work_item_id"], "task_alpha");
    assert_eq!(json["questions"][0]["id"], "oq_first");
    assert_eq!(json["questions"][0]["execution_id"], "exec_1");
    assert!(json["questions"][1].get("execution_id").is_none());
    assert_eq!(serde_json::from_value::<OperatorQuestionError>(json).unwrap(), err);

    let rendered = err.to_string();
    assert!(
        rendered.contains("work item task_alpha has 2 open operator questions; pass a specific question id:"),
        "{rendered}"
    );
    assert!(
        rendered.contains("oq_first [exec_1] (\"Retry or park?\")"),
        "{rendered}"
    );
    assert!(
        rendered.contains("oq_second (\"Approve shared change?\")"),
        "{rendered}"
    );
}
