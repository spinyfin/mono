use super::*;

fn is_bulk_read(request: &boss_protocol::FrontendRequest) -> bool {
    read_lane(request) == ReadLane::Bulk
}

#[test]
fn live_status_and_worker_writes_do_not_use_bulk_lane() {
    use boss_protocol::FrontendRequest as R;
    assert!(!is_bulk_read(&R::ListWorkerLiveStates));
    assert!(!is_bulk_read(&R::ListTmuxWorkerStatuses));
    assert!(!is_bulk_read(&R::SubmitProposal {
        run_id: "run".into(),
        kind: boss_protocol::ProposalKind::FollowupTask,
        payload: serde_json::json!({}),
        idempotency_key: None,
    }));
    assert!(is_bulk_read(&R::ListProposals {
        run_id: "run".into(),
        kind: None,
        state: None,
    }));
}

#[test]
fn pr_status_refresh_probe_does_not_hold_a_bulk_slot() {
    use boss_protocol::FrontendRequest as R;
    let status = |refresh| R::GetPrStatus {
        run_id: "run".into(),
        refresh,
    };
    assert!(is_bulk_read(&status(false)));
    assert!(!is_bulk_read(&status(true)));
}

#[test]
fn pr_checks_wait_does_not_hold_a_bulk_slot() {
    use boss_protocol::FrontendRequest as R;
    let checks = |wait, timeout_secs| R::GetPrChecks {
        run_id: "run".into(),
        wait,
        timeout_secs,
        pushed_head: None,
    };
    assert!(is_bulk_read(&checks(false, None)));
    assert!(!is_bulk_read(&checks(true, None)));
    assert!(!is_bulk_read(&checks(false, Some(30))));
}

#[test]
fn omitted_and_network_reads_use_bulk() {
    use boss_protocol::FrontendRequest as R;
    for request in [
        R::ListOperatorQuestions { id: "task".into() },
        R::ListCoordinatorGuidance { product_id: None },
        R::TrunkStatus,
        R::GitHubAuthStatus,
    ] {
        assert_eq!(read_lane(&request), ReadLane::Bulk);
    }
}

#[test]
fn live_lane_uses_the_audited_local_only_set() {
    use boss_protocol::FrontendRequest as R;
    // Full Live membership is audited in `boss_protocol`'s request contract
    // tests. This only checks that the engine consumes that contract.
    assert_eq!(read_lane(&R::GetEngineHealth), ReadLane::Live);
    assert_eq!(read_lane(&R::TrunkStatus), ReadLane::Bulk);
}

#[test]
fn execution_options_do_not_change_diagnostic_view_identity() {
    use boss_protocol::FrontendRequest as R;
    let tree = |delta, fetch_seq, done_sections| R::GetWorkTree {
        product_id: "a".into(),
        delta,
        fetch_seq,
        done_sections,
    };
    assert_eq!(key_id(&tree(false, None, None)), key_id(&tree(true, Some(2), None)));
    let sel_today = boss_protocol::DoneSectionSelection::for_local_day(1_775_611_800, 0, 1, ["today".into()]);
    let sel_more =
        boss_protocol::DoneSectionSelection::for_local_day(1_775_611_800, 0, 1, ["today".into(), "yesterday".into()]);
    let sel_next_day =
        boss_protocol::DoneSectionSelection::for_local_day(1_775_611_800 + 86_400, 0, 1, ["today".into()]);
    assert_ne!(
        key_id(&tree(false, None, None)),
        key_id(&tree(false, None, Some(sel_today.clone())))
    );
    assert_ne!(
        key_id(&tree(false, None, Some(sel_today.clone()))),
        key_id(&tree(false, None, Some(sel_more)))
    );
    assert_ne!(
        key_id(&tree(false, None, Some(sel_today))),
        key_id(&tree(false, None, Some(sel_next_day)))
    );
    assert_eq!(
        key_id(&R::GetDriverQuotaUsage {
            driver: None,
            refresh: false,
            since_epoch_s: None,
            until_epoch_s: None,
        }),
        key_id(&R::GetDriverQuotaUsage {
            driver: None,
            refresh: true,
            since_epoch_s: None,
            until_epoch_s: None,
        })
    );
    assert_ne!(
        key_id(&R::GetDriverQuotaUsage {
            driver: None,
            refresh: false,
            since_epoch_s: Some(1),
            until_epoch_s: None,
        }),
        key_id(&R::GetDriverQuotaUsage {
            driver: None,
            refresh: false,
            since_epoch_s: Some(2),
            until_epoch_s: None,
        })
    );
}
