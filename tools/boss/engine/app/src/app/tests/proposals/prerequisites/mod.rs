use crate::app::test_api::proposal_prelude::*;
use boss_protocol::{ProposalKind, ProposalState};

#[tokio::test]
async fn small_overage_counts_are_allowed_and_recorded_without_a_split() {
    for (files, clunky) in [(31, None), (33, Some("shared generated types"))] {
        let (state, _dir, execution, task_id) = live_chore_execution();
        prepare_workspace_teardown(&state, &execution);
        let (proposal, _) = submitted(
            call_with_peer(
                &state,
                Some(std::process::id() as libc::pid_t),
                submit_request(
                    &execution,
                    ProposalKind::RunDone,
                    file_count_split_payload_with(files, 30, clunky),
                ),
            )
            .await,
        );
        assert_eq!(proposal.state, ProposalState::Applied);
        let reason = proposal.decision_reason.as_deref().unwrap_or_default();
        assert!(
            reason.contains("Small-overage allowance recorded"),
            "{files} files must take the allowance path: {reason}"
        );
        assert!(reason.contains(&format!("{files} / 30 files")), "{reason}");
        assert!(
            reason.contains("BYPASS_CHANGE_FILE_COUNT=Small-overage allowance:"),
            "the worker must receive the exact bypass directive: {reason}"
        );
        assert!(
            proposal.payload_json.contains("file_count_allowance"),
            "the stored payload must carry the non-terminal marker: {}",
            proposal.payload_json
        );

        let task = question_task(&state, &task_id);
        assert!(task.operator_question.is_none(), "no owner question for {files} files");
        assert!(
            chore_named(&state, &task.product_id, FILE_COUNT_SPLIT_NAME).is_empty(),
            "no prerequisite split for {files} files"
        );
        let allowance = task
            .file_count_allowance
            .as_ref()
            .unwrap_or_else(|| panic!("{files} files must record an allowance"));
        assert_eq!(allowance.files, files);
        assert_eq!(allowance.limit, 30);
        assert_eq!(
            allowance.summary,
            format!("{files} / 30 files: within small-overage allowance")
        );
        let recorded_rows: i64 = state
            .work_db
            .connect()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM work_item_file_count_allowances WHERE work_item_id = ?1",
                [&task_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(recorded_rows, 1, "the allowance must be durable on the work item");
        state
            .feature_flags
            .set("file_count_small_overage_allowance", false)
            .unwrap();
        assert!(
            crate::app::proposals::Accepted::rederive(&state.inner, &state.work_db, proposal.clone()).is_none(),
            "restart must not finalize a durable acknowledgement after flag-off"
        );
        let (replayed, duplicate) = submitted(
            call_with_peer(
                &state,
                Some(std::process::id() as libc::pid_t),
                submit_request(
                    &execution,
                    ProposalKind::RunDone,
                    file_count_split_payload_with(files, 30, clunky),
                ),
            )
            .await,
        );
        assert!(duplicate);
        assert_eq!(replayed.id, proposal.id);
        assert_eq!(state.work_db.execution_run_done_outcome(&execution).unwrap(), None);
        let stored = state
            .work_db
            .list_executions(Some(&task_id))
            .unwrap()
            .into_iter()
            .find(|item| item.id == execution)
            .unwrap();
        assert!(
            !stored.status.is_terminal(),
            "the allowance acknowledgement must leave the worker running to push"
        );
    }
}
