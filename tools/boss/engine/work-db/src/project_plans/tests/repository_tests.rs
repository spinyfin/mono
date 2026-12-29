use super::*;
use crate::test_support::{TEST_REPO_REMOTE_URL, create_test_product_with_repo};

fn plan_naming(repo: &str) -> ProjectPlan {
    let mut plan = plan("Cross repo");
    plan.entries[0].target_repo_remote_url = Some(repo.to_owned());
    plan
}

#[test]
fn unowned_or_ambiguous_repository_is_rejected_at_submission() {
    struct Case {
        repo: &'static str,
        extra_owner: bool,
        fragment: &'static str,
    }
    for (index, case) in [
        Case {
            repo: "unowned/repository",
            extra_owner: false,
            fragment: "No active product owns repository",
        },
        Case {
            repo: "spinyfin/mono",
            extra_owner: true,
            fragment: "more than one active product",
        },
    ]
    .into_iter()
    .enumerate()
    {
        let (_dir, db, design, execution) = fixture();
        if case.extra_owner {
            create_test_product_with_repo(&db, "Duplicate", Some(TEST_REPO_REMOTE_URL));
        }
        let submitted = plan_naming(case.repo);
        let rejected = submit(&db, &design, &execution, &submitted, &format!("reject-{index}"));
        assert_eq!(rejected.state, ProposalState::Rejected);
        let reason = rejected.decision_reason.expect("rejection names the field");
        assert!(reason.contains("entries[0].target_repo_remote_url"), "{reason}");
        assert!(reason.contains(case.fragment), "{reason}");
        assert!(db.project_plan_for_design_task(&design).unwrap().is_none());

        db.set_metadata("project_plan_target_repository", "false").unwrap();
        let accepted = submit(&db, &design, &execution, &submitted, &format!("accept-{index}"));
        assert_eq!(accepted.state, ProposalState::Applied, "{:?}", accepted.decision_reason);
        assert_eq!(
            db.project_plan_for_design_task(&design).unwrap().unwrap().plan.entries[0]
                .target_repo_remote_url
                .as_deref(),
            Some(case.repo)
        );
    }
}
