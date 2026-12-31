//! End-to-end fixtures for background cross-product creation: each test builds
//! its own database with the products it needs.

use super::*;
use crate::gatekeeper_guard::GatekeeperBinding;
use crate::test_support::{create_ready_chore_execution, create_test_chore, create_test_product_with_repo, open_db};
use crate::work_provenance_tests::setup_gatekeeper_event;
use boss_protocol::{
    AddDependencyInput, CreateChoreInput, CreateExecutionInput, CreateProjectInput, CreateTaskInput, ExecutionKind,
    ExecutionStatus, FollowupMemberOverride, FollowupShapeAssessment, FrontendEvent, FrontendRequest,
    GatekeeperFollowupAction, GatekeeperResolution, OperatorAnswer, OperatorAnswerType, OperatorQuestion, Product,
    RequestExecutionInput, Task, TaskKind, WorkItem, WorkItemPatch,
};

const MONO_REPO: &str = "https://github.com/spinyfin/mono";
const NATIVELINK_REPO: &str = "git@github.com:spinyfin/nativelink.git";
const NATIVELINK_SLUG: &str = "spinyfin/nativelink";

struct World {
    _dir: tempfile::TempDir,
    db: WorkDb,
    mono: Product,
    nativelink: Product,
    origin: Task,
}

fn world() -> World {
    let (dir, db) = open_db();
    let mono = create_test_product_with_repo(&db, "mono", Some(MONO_REPO));
    let nativelink = create_test_product_with_repo(&db, "nativelink", Some(NATIVELINK_REPO));
    let origin = create_test_chore(&db, mono.id.clone(), "Origin");
    World {
        _dir: dir,
        db,
        mono,
        nativelink,
        origin,
    }
}

fn task_of(item: WorkItem) -> Task {
    match item {
        WorkItem::Task(task) | WorkItem::Chore(task) => task,
        other => panic!("expected a task or chore, got {other:?}"),
    }
}

fn read(db: &WorkDb, id: &str) -> Task {
    task_of(db.get_work_item(id).unwrap())
}

fn task_count(db: &WorkDb, name: &str) -> i64 {
    db.connect()
        .unwrap()
        .query_row("SELECT COUNT(*) FROM tasks WHERE name = ?1", [name], |row| row.get(0))
        .unwrap()
}

fn shape() -> FollowupShapeAssessment {
    FollowupShapeAssessment {
        estimated_pr_count: 1,
        estimated_file_count: 4,
        single_pr_file_target: 25,
        rationale: "One handler and its tests in four files".into(),
    }
}

/// A follow-up triage event on `item`, with one pending proposal named `name`.
fn followup_event_for(w: &World, item: &Task, name: &str) -> (GatekeeperBinding, String) {
    let execution = create_ready_chore_execution(&w.db, &item.id);
    let payload = serde_json::json!({
        "proposed_name": name,
        "proposed_description": "Exit promptly when SIGTERM arrives during start-up.",
        "proposed_work_kind": "chore",
        "rationale": "Observed while handling the origin item",
    })
    .to_string();
    let proposal =
        w.db.submit_worker_proposal_with_apply_flags(
            SubmitWorkerProposalInput {
                execution_id: &execution.id,
                work_item_id: &item.id,
                kind: boss_protocol::ProposalKind::FollowupTask,
                payload_json: &payload,
                idempotency_key: name,
            },
            ProposalApplyFlags {
                background_coordinator: true,
                bg_coordinator_followup_triage: true,
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap()
        .proposal
        .id;
    let event = w.db.list_gatekeeper_events_for_item(&item.id).unwrap().remove(0);
    w.db.mark_gatekeeper_event_evaluating(&event.id, Some("xp-token"))
        .unwrap()
        .unwrap();
    (
        GatekeeperBinding {
            event_id: event.id,
            spawn_token: "xp-token".into(),
        },
        proposal,
    )
}

/// A follow-up triage event on the world's origin item, with one pending
/// proposal named `name`.
fn followup_event(w: &World, name: &str) -> (GatekeeperBinding, String) {
    followup_event_for(w, &w.origin, name)
}

fn declare_target_repo(w: &World, item_id: &str, repo: &str) {
    w.db.update_task(
        item_id,
        WorkItemPatch::builder().target_repo_remote_url(repo).build(),
        "test",
    )
    .unwrap();
}

fn accept(overrides: FollowupMemberOverride) -> GatekeeperFollowupAction {
    GatekeeperFollowupAction::Accept {
        overrides,
        reason: None,
        shape: shape(),
    }
}

fn error_text(err: anyhow::Error) -> String {
    err.downcast_ref::<crate::gatekeeper_guard::GatekeeperError>()
        .map_or_else(|| err.to_string(), |e| e.message.clone())
}

fn create_chore_request(product_id: &str, repo: Option<&str>, name: &str) -> FrontendRequest {
    FrontendRequest::CreateChore {
        input: CreateChoreInput::builder()
            .product_id(product_id)
            .name(name)
            .maybe_repo_remote_url(repo.map(str::to_owned))
            .build(),
    }
}

fn apply(w: &World, binding: &GatekeeperBinding, request: FrontendRequest) -> anyhow::Result<FrontendEvent> {
    w.db.apply_gatekeeper_mutation(binding, request, |_| false)
        .map(|result| result.response)
}

fn created_task(response: FrontendEvent) -> Task {
    match response {
        FrontendEvent::WorkItemCreated { item } => task_of(item),
        other => panic!("expected a created item, got {other:?}"),
    }
}

// --- accepted follow-ups ---------------------------------------------------

#[test]
fn accepted_followup_lands_in_the_product_that_owns_the_named_repository() {
    let w = world();
    let (binding, proposal) = followup_event(&w, "Exit promptly on SIGTERM during start-up");
    let result =
        w.db.triage_followup_proposal(
            &binding,
            &proposal,
            accept(FollowupMemberOverride {
                target_repo_remote_url: Some(NATIVELINK_SLUG.into()),
                ..Default::default()
            }),
        )
        .unwrap();
    let created = read(&w.db, &result.created_task_id.unwrap());
    assert_eq!(created.product_id, w.nativelink.id);
    assert!(!created.autostart, "accepted follow-ups stay parked");

    let proposals =
        w.db.list_worker_proposals(None, Some(&w.origin.id), None, None, None)
            .unwrap();
    assert_eq!(
        proposals[0].decided_by,
        Some(boss_protocol::ProposalDecider::Coordinator)
    );
    let detail = w.db.gatekeeper_event_detail(&binding.event_id).unwrap();
    let action = detail
        .actions
        .iter()
        .find(|a| a.action_kind == boss_protocol::GatekeeperActionKind::CreateFollowup)
        .expect("the creation is audited");
    let detail_json: serde_json::Value = serde_json::from_str(&action.detail_json).unwrap();
    let routed = &detail_json["routed_target"];
    assert_eq!(routed["product_slug"], "nativelink");
    assert_eq!(routed["originating_item"], w.origin.id);
    assert_eq!(repo_mismatch(&w.db.connect().unwrap(), &created.id).unwrap(), None);
}

#[test]
fn accepted_followup_naming_the_product_lands_there_without_a_repository() {
    let w = world();
    let (binding, proposal) = followup_event(&w, "Name the product, not the repository");
    let result =
        w.db.triage_followup_proposal(
            &binding,
            &proposal,
            accept(FollowupMemberOverride {
                product_id: Some(w.nativelink.id.clone()),
                ..Default::default()
            }),
        )
        .unwrap();
    assert_eq!(
        read(&w.db, &result.created_task_id.unwrap()).product_id,
        w.nativelink.id
    );
}

#[test]
fn followup_for_a_repository_no_product_owns_creates_nothing_and_names_it() {
    let w = world();
    let (binding, proposal) = followup_event(&w, "Fix the widget in the unknown repo");
    let err =
        w.db.triage_followup_proposal(
            &binding,
            &proposal,
            accept(FollowupMemberOverride {
                target_repo_remote_url: Some("spinyfin/unknown".into()),
                ..Default::default()
            }),
        )
        .unwrap_err();
    let text = error_text(err);
    assert!(
        text.contains("spinyfin/unknown") && text.contains("has no product"),
        "{text}"
    );
    assert_eq!(task_count(&w.db, "Fix the widget in the unknown repo"), 0);
    let proposals =
        w.db.list_worker_proposals(None, Some(&w.origin.id), None, None, None)
            .unwrap();
    assert!(proposals[0].decided_by.is_none(), "the proposal stays undecided");
}

#[test]
fn repository_shared_by_two_active_products_is_ambiguous_until_the_product_is_named() {
    let w = world();
    let fork = create_test_product_with_repo(&w.db, "nativelink-fork", Some("https://github.com/spinyfin/nativelink"));
    let (binding, proposal) = followup_event(&w, "Shared repository work");
    let err =
        w.db.triage_followup_proposal(
            &binding,
            &proposal,
            accept(FollowupMemberOverride {
                target_repo_remote_url: Some(NATIVELINK_SLUG.into()),
                ..Default::default()
            }),
        )
        .unwrap_err();
    let text = error_text(err);
    assert!(
        text.contains("more than one active product") && text.contains(&fork.slug),
        "{text}"
    );
    assert_eq!(task_count(&w.db, "Shared repository work"), 0);

    let result =
        w.db.triage_followup_proposal(
            &binding,
            &proposal,
            accept(FollowupMemberOverride {
                product_id: Some(fork.id.clone()),
                target_repo_remote_url: Some(NATIVELINK_SLUG.into()),
                ..Default::default()
            }),
        )
        .unwrap();
    assert_eq!(read(&w.db, &result.created_task_id.unwrap()).product_id, fork.id);
}

#[test]
fn repository_shared_by_two_active_products_stays_home_when_the_asking_product_owns_it() {
    let w = world();
    let _fork = create_test_product_with_repo(&w.db, "nativelink-fork", Some("https://github.com/spinyfin/nativelink"));
    let home = create_test_chore(&w.db, w.nativelink.id.clone(), "Work already in nativelink");
    let (binding, proposal) = followup_event_for(&w, &home, "Stay in the asking product");
    let result =
        w.db.triage_followup_proposal(
            &binding,
            &proposal,
            accept(FollowupMemberOverride {
                target_repo_remote_url: Some(NATIVELINK_SLUG.into()),
                ..Default::default()
            }),
        )
        .unwrap();
    let created = read(&w.db, &result.created_task_id.unwrap());
    assert_eq!(created.product_id, w.nativelink.id);
    let origin = read(&w.db, &home.id);
    assert!(
        !origin.description.contains("Cross-product follow-up"),
        "same-product routing does not note a cross-product filing on the origin"
    );
}

#[test]
fn product_naming_a_repository_it_does_not_own_is_refused() {
    let w = world();
    let (binding, proposal) = followup_event(&w, "Mismatched product and repository");
    let err =
        w.db.triage_followup_proposal(
            &binding,
            &proposal,
            accept(FollowupMemberOverride {
                product_id: Some(w.nativelink.id.clone()),
                target_repo_remote_url: Some("spinyfin/elsewhere".into()),
                ..Default::default()
            }),
        )
        .unwrap_err();
    assert!(error_text(err).contains("does not own repository"));
    assert_eq!(task_count(&w.db, "Mismatched product and repository"), 0);
}

#[test]
fn archived_product_is_not_a_target() {
    let w = world();
    w.db.update_product(
        &w.nativelink.id,
        WorkItemPatch {
            status: Some("archived".to_owned()),
            ..Default::default()
        },
        "test",
    )
    .unwrap();
    let (binding, proposal) = followup_event(&w, "Work for an archived product");
    for overrides in [
        FollowupMemberOverride {
            target_repo_remote_url: Some(NATIVELINK_SLUG.into()),
            ..Default::default()
        },
        FollowupMemberOverride {
            product_id: Some(w.nativelink.id.clone()),
            ..Default::default()
        },
    ] {
        let err =
            w.db.triage_followup_proposal(&binding, &proposal, accept(overrides))
                .unwrap_err();
        let text = error_text(err);
        assert!(
            text.contains("has no product") || text.contains("is archived"),
            "{text}"
        );
    }
    assert_eq!(task_count(&w.db, "Work for an archived product"), 0);
}

#[test]
fn turning_the_flag_off_restores_the_refusal() {
    let w = world();
    w.db.set_bg_cross_product_creation_enabled(false).unwrap();
    let (binding, proposal) = followup_event(&w, "Flag off follow-up");
    let err =
        w.db.triage_followup_proposal(
            &binding,
            &proposal,
            accept(FollowupMemberOverride {
                product_id: Some(w.nativelink.id.clone()),
                ..Default::default()
            }),
        )
        .unwrap_err();
    assert_eq!(
        error_text(err),
        "Follow-up acceptance must stay in the event's product."
    );

    let err = apply(
        &w,
        &binding,
        create_chore_request(&w.nativelink.id, None, "Flag off prerequisite"),
    )
    .unwrap_err();
    assert_eq!(error_text(err), "Creation must stay in the asking product.");
    let err = apply(
        &w,
        &binding,
        create_chore_request(&w.mono.id, Some(NATIVELINK_SLUG), "Flag off repository"),
    )
    .unwrap_err();
    assert_eq!(error_text(err), "Background creation cannot set repo_remote_url.");
    assert_eq!(
        task_count(&w.db, "Flag off prerequisite") + task_count(&w.db, "Flag off repository"),
        0
    );

    {
        let w = world();
        w.db.set_bg_cross_product_creation_enabled(false).unwrap();
        let (binding_repo, proposal_repo) = followup_event(&w, "Flag off repository-only follow-up");
        let err =
            w.db.triage_followup_proposal(
                &binding_repo,
                &proposal_repo,
                accept(FollowupMemberOverride {
                    target_repo_remote_url: Some(NATIVELINK_SLUG.into()),
                    ..Default::default()
                }),
            )
            .unwrap_err();
        assert_eq!(
            error_text(err),
            "Follow-up acceptance must stay in the event's product."
        );
        assert_eq!(task_count(&w.db, "Flag off repository-only follow-up"), 0);
        let proposals =
            w.db.list_worker_proposals(None, Some(&w.origin.id), None, None, None)
                .unwrap();
        assert!(
            proposals
                .iter()
                .find(|p| p.payload_json.contains("Flag off repository-only follow-up"))
                .unwrap()
                .decided_by
                .is_none(),
            "the repository-only proposal stays undecided"
        );
    }

    // The same acceptance stays in the event's product while the flag is off.
    let result =
        w.db.triage_followup_proposal(&binding, &proposal, accept(FollowupMemberOverride::default()))
            .unwrap();
    assert_eq!(read(&w.db, &result.created_task_id.unwrap()).product_id, w.mono.id);
}

// --- prerequisites -----------------------------------------------------------

#[test]
fn prerequisite_for_another_products_repository_is_created_there_and_gates_the_asker() {
    let w = world();
    let (_event_id, binding) = setup_gatekeeper_event(&w.db, &w.mono.id, &w.origin);
    let prerequisite = created_task(
        apply(
            &w,
            &binding,
            create_chore_request(&w.mono.id, Some(NATIVELINK_REPO), "Port the store-lookups patch"),
        )
        .unwrap(),
    );
    assert_eq!(prerequisite.product_id, w.nativelink.id);
    assert!(
        prerequisite.repo_remote_url.is_none(),
        "the product owns the repository"
    );
    assert!(!prerequisite.autostart);

    let provenance = read(&w.db, &prerequisite.id).provenance.expect("creation provenance");
    let origin_link = serde_json::to_string(&provenance).unwrap();
    assert!(origin_link.contains(&w.origin.id), "{origin_link}");

    apply(
        &w,
        &binding,
        FrontendRequest::AddDependency {
            input: AddDependencyInput {
                dependent: w.origin.id.clone(),
                prerequisite: prerequisite.id.clone(),
                relation: None,
            },
        },
    )
    .unwrap();
    let edges = crate::work_dependencies::list_edges_touching(&w.db.connect().unwrap(), &w.origin.id).unwrap();
    assert!(
        edges
            .iter()
            .any(|e| e.dependent_id == w.origin.id && e.prerequisite_id == prerequisite.id),
        "the asking item waits on the new item"
    );

    apply(
        &w,
        &binding,
        FrontendRequest::UpdateWorkItem {
            id: prerequisite.id.clone(),
            patch: Box::new(WorkItemPatch::builder().autostart(true).build()),
        },
    )
    .unwrap();
    assert!(read(&w.db, &prerequisite.id).autostart);
    apply(
        &w,
        &binding,
        FrontendRequest::RequestExecution {
            input: RequestExecutionInput::builder().work_item_id(&prerequisite.id).build(),
        },
    )
    .unwrap();
}

#[test]
fn a_dependency_on_a_cross_product_item_the_event_did_not_create_is_still_refused() {
    let w = world();
    let (_event_id, binding) = setup_gatekeeper_event(&w.db, &w.mono.id, &w.origin);
    let stranger = create_test_chore(&w.db, w.nativelink.id.clone(), "Unrelated native work");
    let err = apply(
        &w,
        &binding,
        FrontendRequest::AddDependency {
            input: AddDependencyInput {
                dependent: w.origin.id.clone(),
                prerequisite: stranger.id,
                relation: None,
            },
        },
    )
    .unwrap_err();
    assert_eq!(error_text(err), "Dependency changes must stay in the asking product.");
}

#[test]
fn prerequisite_for_an_unknown_or_archived_target_is_not_created() {
    let w = world();
    let (_event_id, binding) = setup_gatekeeper_event(&w.db, &w.mono.id, &w.origin);
    let err = apply(
        &w,
        &binding,
        create_chore_request(&w.mono.id, Some("spinyfin/unknown"), "Unknown repository prerequisite"),
    )
    .unwrap_err();
    assert!(error_text(err).contains("spinyfin/unknown"));
    let err = apply(
        &w,
        &binding,
        create_chore_request("prod_missing", None, "Unknown product prerequisite"),
    )
    .unwrap_err();
    assert!(error_text(err).contains("No product `prod_missing` exists"));
    w.db.update_product(
        &w.nativelink.id,
        WorkItemPatch {
            status: Some("archived".to_owned()),
            ..Default::default()
        },
        "test",
    )
    .unwrap();
    let err = apply(
        &w,
        &binding,
        create_chore_request(&w.nativelink.id, None, "Archived product prerequisite"),
    )
    .unwrap_err();
    assert!(error_text(err).contains("is archived"));
    for name in [
        "Unknown repository prerequisite",
        "Unknown product prerequisite",
        "Archived product prerequisite",
    ] {
        assert_eq!(task_count(&w.db, name), 0, "{name}");
    }
}

#[test]
fn naming_the_asking_products_own_repository_stays_home() {
    let w = world();
    let (_event_id, binding) = setup_gatekeeper_event(&w.db, &w.mono.id, &w.origin);
    let created = created_task(
        apply(
            &w,
            &binding,
            create_chore_request(
                &w.mono.id,
                Some("git@github.com:spinyfin/mono.git"),
                "Home repository work",
            ),
        )
        .unwrap(),
    );
    assert_eq!(created.product_id, w.mono.id);
    assert!(created.repo_remote_url.is_none());
}

// --- dispatch ---------------------------------------------------------------

#[test]
fn item_declared_for_another_repository_is_never_dispatched() {
    let w = world();
    let misplaced = create_test_chore(&w.db, w.mono.id.clone(), "Port the patch to nativelink");
    declare_target_repo(&w, &misplaced.id, NATIVELINK_SLUG);

    let mismatch = repo_mismatch(&w.db.connect().unwrap(), &misplaced.id).unwrap().unwrap();
    assert_eq!(mismatch.declared, NATIVELINK_SLUG);
    assert_eq!(mismatch.product_slug, w.mono.slug);
    let before_request = read(&w.db, &misplaced.id);
    assert_ne!(before_request.status, TaskStatus::Blocked);

    let err =
        w.db.request_execution(
            RequestExecutionInput::builder()
                .work_item_id(&misplaced.id)
                .explicit_start(true)
                .build(),
        )
        .unwrap_err();
    assert!(err.to_string().contains("is not dispatched"), "{err}");
    let held = read(&w.db, &misplaced.id);
    assert_eq!(held.status, TaskStatus::Blocked);
    assert_eq!(held.blocked_reason.as_deref(), Some(BLOCKED_REASON_REPO_MISMATCH));

    let claimed = create_test_chore(&w.db, w.mono.id.clone(), "Claim path also holds");
    let execution = create_ready_chore_execution(&w.db, &claimed.id);
    declare_target_repo(&w, &claimed.id, NATIVELINK_SLUG);
    let outcome = w.db.claim_execution_for_dispatch(&execution.id).unwrap();
    assert_eq!(outcome, crate::DispatchClaimOutcome::Rejected);
    let held = read(&w.db, &claimed.id);
    assert_eq!(held.status, TaskStatus::Blocked);
    assert_eq!(held.blocked_reason.as_deref(), Some(BLOCKED_REASON_REPO_MISMATCH));
    assert_eq!(query_status(&w, "work_executions", &execution.id), "cancelled");

    // An item declared for its own product's repository dispatches normally.
    let home = create_test_chore(&w.db, w.mono.id.clone(), "Work in mono");
    declare_target_repo(&w, &home.id, "git@github.com:spinyfin/mono.git");
    assert_eq!(repo_mismatch(&w.db.connect().unwrap(), &home.id).unwrap(), None);
}

#[test]
fn spellings_of_one_repository_share_a_key() {
    let spellings = [
        "spinyfin/nativelink",
        "git@github.com:spinyfin/nativelink.git",
        "https://github.com/spinyfin/nativelink",
        "https://github.com/Spinyfin/NativeLink/",
    ];
    let keys: std::collections::HashSet<_> = spellings.iter().map(|s| repo_key(s)).collect();
    assert_eq!(keys.len(), 1, "{keys:?}");
    assert_ne!(repo_key("spinyfin/nativelink"), repo_key("spinyfin/mono"));
}

// --- repair of an item already in the wrong product --------------------------

fn repair_request(item: &str, product: Option<&str>, repo: Option<&str>) -> FrontendRequest {
    FrontendRequest::RepairMisfiledItem {
        event_id: String::new(),
        item_id: item.to_owned(),
        product_id: product.map(str::to_owned),
        target_repo: repo.map(str::to_owned),
        reason: "Work belongs to the nativelink repository".to_owned(),
    }
}

fn sql(w: &World, statement: &str, params: impl rusqlite::Params) {
    w.db.connect().unwrap().execute(statement, params).unwrap();
}

fn query_status(w: &World, table: &str, id: &str) -> String {
    w.db.connect()
        .unwrap()
        .query_row(&format!("SELECT status FROM {table} WHERE id = ?1"), [id], |r| r.get(0))
        .unwrap()
}

fn edge_exists(w: &World, dependent: &str, prerequisite: &str) -> bool {
    crate::work_dependencies::list_edges_touching(&w.db.connect().unwrap(), dependent)
        .unwrap()
        .iter()
        .any(|e| e.dependent_id == dependent && e.prerequisite_id == prerequisite)
}

fn edges_touching(w: &World, id: &str) -> usize {
    crate::work_dependencies::list_edges_touching(&w.db.connect().unwrap(), id)
        .unwrap()
        .len()
}

fn open_question_on(w: &World, item: &str) -> String {
    let id = next_id("oq");
    let question = serde_json::to_string(&boss_protocol::OperatorQuestion {
        text: "Port the patch?".into(),
        explanation: "Context:\nWorker asked.\nYes:\nPort.\nNo:\nSkip.\nRecommendation:\nYes.".into(),
        answer_type: boss_protocol::OperatorAnswerType::YesNo,
    })
    .unwrap();
    w.db.connect()
        .unwrap()
        .execute(
            "INSERT INTO operator_questions (id, work_item_id, execution_id, proposal_id, question_json, status, created_at, gatekeeper_event_id, complete_item_on_yes)
             VALUES (?1, ?2, NULL, NULL, ?3, 'open', ?4, NULL, 0)",
            rusqlite::params![id, item, question, now_string()],
        )
        .unwrap();
    id
}

/// An item filed in mono that waits on `blocker` and gates `w.origin`.
fn misfiled_with_edges(w: &World) -> (Task, Task) {
    let misfiled = create_test_chore(&w.db, w.mono.id.clone(), "Port store-lookups patch to nativelink");
    let blocker = create_test_chore(&w.db, w.mono.id.clone(), "Unfinished blocker");
    for (dependent, prerequisite) in [(&w.origin.id, &misfiled.id), (&misfiled.id, &blocker.id)] {
        w.db.add_dependency(AddDependencyInput {
            dependent: dependent.clone(),
            prerequisite: prerequisite.clone(),
            relation: None,
        })
        .unwrap();
    }
    (read(&w.db, &misfiled.id), blocker)
}

#[test]
fn repair_replaces_the_item_in_the_owning_product_and_carries_every_edge() {
    let w = world();
    let (misfiled, blocker) = misfiled_with_edges(&w);
    let question = open_question_on(&w, &misfiled.id);
    let queued = create_ready_chore_execution(&w.db, &misfiled.id);
    let before = read(&w.db, &misfiled.id);
    let (_event_id, binding) = setup_gatekeeper_event(&w.db, &w.mono.id, &w.origin);

    let replacement =
        created_task(apply(&w, &binding, repair_request(&misfiled.id, None, Some(NATIVELINK_SLUG))).unwrap());
    assert_eq!(replacement.product_id, w.nativelink.id);
    assert_eq!(replacement.name, before.name);
    assert_eq!(replacement.description, before.description);
    assert_eq!(replacement.autostart, before.autostart);
    assert_eq!(replacement.effort_level, before.effort_level);
    assert_eq!(replacement.priority, before.priority);

    // Dependencies on both sides moved; nothing is left on the old item.
    assert!(
        edge_exists(&w, &w.origin.id, &replacement.id),
        "the asker now waits on the replacement"
    );
    assert!(
        edge_exists(&w, &replacement.id, &blocker.id),
        "the replacement waits on the old blocker"
    );
    assert_eq!(edges_touching(&w, &misfiled.id), 0);
    assert!(
        !w.db.gating_prereqs_for(&w.origin.id).unwrap().contains(&misfiled.id)
            && w.db.gating_prereqs_for(&w.origin.id).unwrap().contains(&replacement.id),
        "the asker is still gated"
    );

    // The old item is closed with a reason naming the replacement, and its
    // question and queued run are retired.
    let old = read(&w.db, &misfiled.id);
    assert_eq!(old.status, TaskStatus::Archived);
    assert!(old.archived_reason.as_deref().unwrap().contains(&replacement.id));
    assert_eq!(query_status(&w, "operator_questions", &question), "withdrawn");
    assert_eq!(query_status(&w, "work_executions", &queued.id), "cancelled");

    // Who did it and why shows on both items.
    let replacement_provenance = read(&w.db, &replacement.id).provenance.unwrap();
    assert_eq!(
        replacement_provenance.trigger,
        Some(boss_protocol::CreationTrigger::GatekeeperAction {
            gatekeeper_event_id: binding.event_id.clone(),
        })
    );
    let provenance = serde_json::to_string(&replacement_provenance).unwrap();
    assert!(provenance.contains(&misfiled.id), "{provenance}");
    let detail = w.db.gatekeeper_event_detail(&binding.event_id).unwrap();
    let repair = detail
        .actions
        .iter()
        .find(|a| a.action_kind == boss_protocol::GatekeeperActionKind::RepairMisfiledItem)
        .expect("the repair is audited");
    assert_eq!(repair.target_id, replacement.id);
    assert_eq!(repo_mismatch(&w.db.connect().unwrap(), &replacement.id).unwrap(), None);
}

#[test]
fn repaired_item_response_converts_to_the_declared_rpc_reply() {
    use boss_protocol::rpc::{RepairMisfiledItem, RpcRequest};

    let w = world();
    let (misfiled, _) = misfiled_with_edges(&w);
    let (_, binding) = setup_gatekeeper_event(&w.db, &w.mono.id, &w.origin);
    let response = apply(&w, &binding, repair_request(&misfiled.id, None, Some(NATIVELINK_SLUG))).unwrap();
    let replacement = created_task(response.clone());
    let reply = <RepairMisfiledItem as RpcRequest>::Reply::try_from(response).unwrap();
    assert_eq!(reply.item.primary_id(), replacement.id);
    assert_eq!(read(&w.db, &misfiled.id).status, TaskStatus::Archived);
}

#[test]
fn repair_that_fails_part_way_changes_nothing() {
    let w = world();
    let (misfiled, _blocker) = misfiled_with_edges(&w);
    let question = open_question_on(&w, &misfiled.id);
    let (_event_id, binding) = setup_gatekeeper_event(&w.db, &w.mono.id, &w.origin);
    // The replacement is created and its first edge is written before the
    // cross-product edge for the asker is refused.
    w.db.set_cross_product_dependencies_enabled(false).unwrap();

    let err = apply(&w, &binding, repair_request(&misfiled.id, None, Some(NATIVELINK_SLUG))).unwrap_err();
    assert!(format!("{err:#}").contains("single product"), "{err:#}");

    assert_eq!(task_count(&w.db, &misfiled.name), 1, "no replacement was left behind");
    assert_eq!(read(&w.db, &misfiled.id).status, misfiled.status);
    assert!(edge_exists(&w, &w.origin.id, &misfiled.id));
    assert_eq!(edges_touching(&w, &misfiled.id), 2);
    assert_eq!(query_status(&w, "operator_questions", &question), "open");
    let detail = w.db.gatekeeper_event_detail(&binding.event_id).unwrap();
    assert!(detail.actions.is_empty(), "no action was recorded");
}

#[test]
fn repair_is_refused_for_a_live_run_or_a_pull_request() {
    let w = world();
    let (_event_id, binding) = setup_gatekeeper_event(&w.db, &w.mono.id, &w.origin);

    let live = create_test_chore(&w.db, w.mono.id.clone(), "Item with a live run");
    let execution = create_ready_chore_execution(&w.db, &live.id);
    sql(
        &w,
        "UPDATE work_executions SET status = 'running' WHERE id = ?1",
        [&execution.id],
    );
    let with_pr = create_test_chore(&w.db, w.mono.id.clone(), "Item with a pull request");
    sql(
        &w,
        "UPDATE tasks SET pr_url = 'https://github.com/spinyfin/mono/pull/1' WHERE id = ?1",
        [&with_pr.id],
    );
    for item in [&live, &with_pr] {
        sql(
            &w,
            "INSERT OR IGNORE INTO work_item_dependencies (dependent_id, prerequisite_id, created_at, relation)
             VALUES (?1, ?2, ?3, 'blocks')",
            params![w.origin.id, item.id, now_string()],
        );
    }

    for (item, needle) in [(&live, "live or starting run"), (&with_pr, "pull request")] {
        let err = apply(&w, &binding, repair_request(&item.id, None, Some(NATIVELINK_SLUG))).unwrap_err();
        let text = error_text(err);
        assert!(text.contains(needle) && text.contains("owner"), "{text}");
        assert_eq!(
            task_count(&w.db, &item.name),
            1,
            "nothing was created for {}",
            item.name
        );
        assert_ne!(read(&w.db, &item.id).status, TaskStatus::Archived);
    }
}

#[test]
fn repair_replaces_a_project_member_placeholder_created_from_a_prerequisite_answer() {
    let w = world();
    let project =
        w.db.create_project(
            CreateProjectInput::builder()
                .product_id(&w.mono.id)
                .name("Lookup port")
                .no_design_task(true)
                .autostart(false)
                .build(),
        )
        .unwrap();
    let asking =
        w.db.create_task(
            CreateTaskInput::builder()
                .product_id(&w.mono.id)
                .project_id(&project.id)
                .name("Ship the lookup patch")
                .autostart(false)
                .build(),
        )
        .unwrap();
    let execution =
        w.db.create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&asking.id)
                .kind(ExecutionKind::TaskImplementation)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    let question = OperatorQuestion {
        text: "Create the nativelink prerequisite?".into(),
        answer_type: OperatorAnswerType::CreatePrerequisiteTask {
            name: "Port store-lookups to nativelink".into(),
            brief: "The nativelink repository owns this change.".into(),
            file_count_bypass: None,
            option_labels: None,
            existing_id: None,
            existing_pr: None,
        },
        explanation: "Context:\nThe project is blocked on a nativelink change.\nYes:\nCreate the prerequisite.\nNo:\nDo not create it.\nRecommendation:\nYes.".into(),
    };
    crate::pr_flow::insert_question(&w.db.connect().unwrap(), &execution.id, "prop_prereq", &question).unwrap();
    sql(
        &w,
        "UPDATE tasks SET status = 'blocked', blocked_reason = 'awaiting_operator_answer' WHERE id = ?1",
        [&asking.id],
    );
    w.db.answer_operator_question(&asking.id, OperatorAnswer::YesNo { value: true })
        .unwrap();
    let asking = read(&w.db, &asking.id);

    let prereqs = w.db.gating_prereqs_for(&asking.id).unwrap();
    assert_eq!(prereqs.len(), 1, "Yes created one placeholder");
    let placeholder = read(&w.db, &prereqs[0]);
    assert_eq!(placeholder.project_id.as_deref(), Some(project.id.as_str()));
    assert_eq!(placeholder.product_id, w.mono.id);

    let (_event_id, binding) = setup_gatekeeper_event(&w.db, &w.mono.id, &asking);
    let replacement = created_task(
        apply(
            &w,
            &binding,
            repair_request(&placeholder.id, None, Some(NATIVELINK_SLUG)),
        )
        .unwrap(),
    );
    assert_eq!(replacement.product_id, w.nativelink.id);
    assert_eq!(replacement.kind, TaskKind::Chore);
    assert!(replacement.project_id.is_none(), "replacement is outside the project");
    assert!(
        edge_exists(&w, &asking.id, &replacement.id),
        "the project's dependent stays gated on the replacement"
    );
    assert_eq!(edges_touching(&w, &placeholder.id), 0);
    assert!(w.db.gating_prereqs_for(&asking.id).unwrap().contains(&replacement.id));

    let old = read(&w.db, &placeholder.id);
    assert_eq!(old.status, TaskStatus::Archived);
    let detail = w.db.gatekeeper_event_detail(&binding.event_id).unwrap();
    let repair = detail
        .actions
        .iter()
        .find(|a| a.action_kind == boss_protocol::GatekeeperActionKind::RepairMisfiledItem)
        .expect("the repair is audited");
    let repair_detail: serde_json::Value = serde_json::from_str(&repair.detail_json).unwrap();
    assert_eq!(repair_detail["repair"]["left_project"], project.id);
    assert_eq!(repair_detail["repair"]["replacement_outside_project"], true);
}

#[test]
fn routed_followup_records_who_and_why_on_the_originating_item() {
    let w = world();
    let (binding, proposal) = followup_event(&w, "Port the lookup patch");
    let result =
        w.db.triage_followup_proposal(
            &binding,
            &proposal,
            accept(FollowupMemberOverride {
                target_repo_remote_url: Some(NATIVELINK_SLUG.into()),
                ..Default::default()
            }),
        )
        .unwrap();
    let created_id = result.created_task_id.unwrap();
    let origin = read(&w.db, &w.origin.id);
    assert_eq!(
        origin.description, w.origin.description,
        "routing preserves the origin brief"
    );
    let snapshot = w.db.work_item_history_snapshot(&w.origin.id).unwrap();
    let decision = snapshot
        .decisions
        .iter()
        .find(|d| d.source == "gatekeeper_routed_followup")
        .expect("origin history includes the routed follow-up");
    assert!(decision.title.contains(&w.nativelink.slug), "{}", decision.title);
    assert!(
        decision
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains(&created_id)),
        "{:?}",
        decision.detail
    );
}

#[test]
fn repair_needs_a_named_target_and_the_flag() {
    let w = world();
    let (misfiled, _) = misfiled_with_edges(&w);
    let (_event_id, binding) = setup_gatekeeper_event(&w.db, &w.mono.id, &w.origin);

    let err = apply(&w, &binding, repair_request(&misfiled.id, None, None)).unwrap_err();
    assert!(error_text(err).contains("Name the product or repository"));
    let err = apply(
        &w,
        &binding,
        repair_request(&misfiled.id, None, Some("spinyfin/unknown")),
    )
    .unwrap_err();
    assert!(error_text(err).contains("has no product"));

    w.db.set_bg_cross_product_creation_enabled(false).unwrap();
    let err = apply(&w, &binding, repair_request(&misfiled.id, None, Some(NATIVELINK_SLUG))).unwrap_err();
    assert!(error_text(err).contains("is disabled"));
    assert_eq!(read(&w.db, &misfiled.id).status, misfiled.status);

    w.db.set_bg_cross_product_creation_enabled(true).unwrap();
    let text = error_text(apply(&w, &binding, repair_request(&misfiled.id, Some(&w.mono.id), None)).unwrap_err());
    assert!(text.contains("already in the product it names"), "{text}");
    let text = error_text(
        apply(
            &w,
            &binding,
            repair_request(&misfiled.id, None, Some("git@github.com:spinyfin/mono.git")),
        )
        .unwrap_err(),
    );
    assert!(text.contains("already in the product it names"), "{text}");
    assert_eq!(read(&w.db, &misfiled.id).status, misfiled.status);
}

#[test]
fn flag_off_does_not_hold_an_item_declared_for_another_repository() {
    let w = world();
    w.db.set_bg_cross_product_creation_enabled(false).unwrap();
    let misplaced = create_test_chore(&w.db, w.mono.id.clone(), "Declared for nativelink while flag is off");
    let execution = create_ready_chore_execution(&w.db, &misplaced.id);
    declare_target_repo_in_tx(&w.db.connect().unwrap(), &misplaced.id, NATIVELINK_SLUG, "test", None).unwrap();
    assert_eq!(repo_mismatch(&w.db.connect().unwrap(), &misplaced.id).unwrap(), None);
    assert_eq!(
        w.db.claim_execution_for_dispatch(&execution.id).unwrap(),
        crate::DispatchClaimOutcome::Won
    );

    let other = create_test_chore(&w.db, w.mono.id.clone(), "Request while flag is off");
    declare_target_repo_in_tx(&w.db.connect().unwrap(), &other.id, NATIVELINK_SLUG, "test", None).unwrap();
    w.db.request_execution(
        RequestExecutionInput::builder()
            .work_item_id(&other.id)
            .explicit_start(true)
            .build(),
    )
    .unwrap();
}

#[test]
fn accepted_cross_product_followup_keeps_the_unfinished_source_edge() {
    let w = world();
    let (binding, proposal) = followup_event(&w, "Wait on the unfinished origin");
    let result =
        w.db.triage_followup_proposal(
            &binding,
            &proposal,
            accept(FollowupMemberOverride {
                target_repo_remote_url: Some(NATIVELINK_SLUG.into()),
                ..Default::default()
            }),
        )
        .unwrap();
    let created = read(&w.db, &result.created_task_id.unwrap());
    assert_eq!(created.product_id, w.nativelink.id);
    assert!(edge_exists(&w, &created.id, &w.origin.id));
    assert!(
        w.db.gating_prereqs_for(&created.id).unwrap().contains(&w.origin.id),
        "the follow-up waits on the unfinished origin"
    );

    sql(&w, "UPDATE tasks SET autostart = 1 WHERE id = ?1", [&created.id]);
    w.db.reconcile_product_executions(&w.nativelink.id).unwrap();
    let exec = w.db.latest_execution_for_work_item(&created.id).unwrap().unwrap();
    assert_eq!(exec.status, ExecutionStatus::WaitingDependency);

    sql(&w, "UPDATE tasks SET status = 'done' WHERE id = ?1", [&w.origin.id]);
    w.db.reconcile_product_executions(&w.nativelink.id).unwrap();
    assert!(
        w.db.gating_prereqs_for(&created.id).unwrap().is_empty(),
        "the follow-up is free once the origin is satisfied"
    );
}

#[test]
fn repair_carries_deferred_human_driven_and_kind() {
    let w = world();

    let origin_deferred = create_test_chore(&w.db, w.mono.id.clone(), "Asker for deferred repair");
    let deferred = create_test_chore(&w.db, w.mono.id.clone(), "Deferred autostart repair");
    sql(
        &w,
        "UPDATE tasks SET deferred = 1, autostart = 1 WHERE id = ?1",
        [&deferred.id],
    );
    sql(
        &w,
        "INSERT OR IGNORE INTO work_item_dependencies (dependent_id, prerequisite_id, created_at, relation)
         VALUES (?1, ?2, ?3, 'blocks')",
        params![origin_deferred.id, deferred.id, now_string()],
    );
    let (_event_id, binding) = setup_gatekeeper_event(&w.db, &w.mono.id, &origin_deferred);
    let replacement =
        created_task(apply(&w, &binding, repair_request(&deferred.id, None, Some(NATIVELINK_SLUG))).unwrap());
    assert!(replacement.deferred);
    assert!(replacement.autostart);
    assert_eq!(replacement.kind, TaskKind::Chore);
    w.db.reconcile_product_executions(&w.nativelink.id).unwrap();
    assert!(
        w.db.latest_execution_for_work_item(&replacement.id).unwrap().is_none(),
        "a deferred replacement must not auto-dispatch"
    );

    let origin_human = create_test_chore(&w.db, w.mono.id.clone(), "Asker for human-driven repair");
    let human = create_test_chore(&w.db, w.mono.id.clone(), "Human-driven repair");
    sql(
        &w,
        "UPDATE tasks SET human_driven = 1, autostart = 1 WHERE id = ?1",
        [&human.id],
    );
    sql(
        &w,
        "INSERT OR IGNORE INTO work_item_dependencies (dependent_id, prerequisite_id, created_at, relation)
         VALUES (?1, ?2, ?3, 'blocks')",
        params![origin_human.id, human.id, now_string()],
    );
    let (_event_id, binding) = setup_gatekeeper_event(&w.db, &w.mono.id, &origin_human);
    let replacement =
        created_task(apply(&w, &binding, repair_request(&human.id, None, Some(NATIVELINK_SLUG))).unwrap());
    assert!(replacement.human_driven);
    assert!(!replacement.autostart);
    let err =
        w.db.request_execution(
            RequestExecutionInput::builder()
                .work_item_id(&replacement.id)
                .explicit_start(true)
                .build(),
        )
        .unwrap_err();
    assert!(err.to_string().contains("human-driven"), "{err}");

    let origin_followup = create_test_chore(&w.db, w.mono.id.clone(), "Asker for kind repair");
    let followup = create_test_chore(&w.db, w.mono.id.clone(), "Non-chore repair");
    sql(&w, "UPDATE tasks SET kind = 'followup' WHERE id = ?1", [&followup.id]);
    sql(
        &w,
        "INSERT OR IGNORE INTO work_item_dependencies (dependent_id, prerequisite_id, created_at, relation)
         VALUES (?1, ?2, ?3, 'blocks')",
        params![origin_followup.id, followup.id, now_string()],
    );
    let (_event_id, binding) = setup_gatekeeper_event(&w.db, &w.mono.id, &origin_followup);
    let replacement =
        created_task(apply(&w, &binding, repair_request(&followup.id, None, Some(NATIVELINK_SLUG))).unwrap());
    assert_eq!(replacement.kind, TaskKind::Followup);
}

#[test]
fn repair_of_the_events_own_item_withdraws_its_question_and_resolves() {
    let w = world();
    let (_event_id, binding) = setup_gatekeeper_event(&w.db, &w.mono.id, &w.origin);
    let question = next_id("oq");
    let question_json = serde_json::to_string(&boss_protocol::OperatorQuestion {
        text: "Port the patch?".into(),
        explanation: "Context:\nWorker asked.\nYes:\nPort.\nNo:\nSkip.\nRecommendation:\nYes.".into(),
        answer_type: boss_protocol::OperatorAnswerType::YesNo,
    })
    .unwrap();
    sql(
        &w,
        "INSERT INTO operator_questions (id, work_item_id, execution_id, proposal_id, question_json, status, created_at, gatekeeper_event_id, complete_item_on_yes)
         VALUES (?1, ?2, NULL, NULL, ?3, 'pending_gatekeeper', ?4, ?5, 0)",
        params![question, w.origin.id, question_json, now_string(), binding.event_id],
    );
    sql(
        &w,
        "UPDATE gatekeeper_events SET operator_question_id = ?2 WHERE id = ?1",
        params![binding.event_id, question],
    );

    let replacement =
        created_task(apply(&w, &binding, repair_request(&w.origin.id, None, Some(NATIVELINK_SLUG))).unwrap());
    assert_eq!(replacement.product_id, w.nativelink.id);
    assert_eq!(query_status(&w, "operator_questions", &question), "withdrawn");
    assert_eq!(read(&w.db, &w.origin.id).status, TaskStatus::Archived);

    w.db.resolve_gatekeeper_event(
        &binding,
        "Repaired the origin into the product that owns the repository.",
        GatekeeperResolution::Answer { answer: None },
    )
    .unwrap();
    let event = w.db.gatekeeper_event_detail(&binding.event_id).unwrap().event;
    assert_eq!(event.state, boss_protocol::GatekeeperEventState::Resolved);
}

#[test]
fn repair_skips_archived_neighbours_instead_of_rolling_back() {
    let w = world();
    let (misfiled, blocker) = misfiled_with_edges(&w);
    sql(
        &w,
        "UPDATE tasks SET status = 'archived', archived_reason = 'already shipped' WHERE id = ?1",
        [&blocker.id],
    );
    let (_event_id, binding) = setup_gatekeeper_event(&w.db, &w.mono.id, &w.origin);
    let replacement =
        created_task(apply(&w, &binding, repair_request(&misfiled.id, None, Some(NATIVELINK_SLUG))).unwrap());
    assert!(edge_exists(&w, &w.origin.id, &replacement.id));
    assert!(!edge_exists(&w, &replacement.id, &blocker.id));
    let detail = w.db.gatekeeper_event_detail(&binding.event_id).unwrap();
    let repair = detail
        .actions
        .iter()
        .find(|a| a.action_kind == boss_protocol::GatekeeperActionKind::RepairMisfiledItem)
        .unwrap();
    let detail_json: serde_json::Value = serde_json::from_str(&repair.detail_json).unwrap();
    assert_eq!(detail_json["repair"]["edges_not_carried"][0]["reason"], "archived");
}

#[test]
fn repair_of_an_autostart_item_is_allowed_under_a_followup_event() {
    let w = world();
    let (misfiled, _) = misfiled_with_edges(&w);
    let (binding, _proposal) = followup_event(&w, "Unrelated follow-up");
    assert!(read(&w.db, &misfiled.id).autostart);
    let replacement =
        created_task(apply(&w, &binding, repair_request(&misfiled.id, None, Some(NATIVELINK_SLUG))).unwrap());
    assert!(replacement.autostart);
    assert_eq!(replacement.product_id, w.nativelink.id);
}

#[test]
fn repair_can_replace_the_item_this_event_created() {
    let w = world();
    let (_event_id, binding) = setup_gatekeeper_event(&w.db, &w.mono.id, &w.origin);
    let created = created_task(
        apply(
            &w,
            &binding,
            create_chore_request(&w.mono.id, None, "Placeholder filed in the asking product"),
        )
        .unwrap(),
    );
    assert_eq!(created.product_id, w.mono.id);
    let replacement =
        created_task(apply(&w, &binding, repair_request(&created.id, None, Some(NATIVELINK_SLUG))).unwrap());
    assert_eq!(replacement.product_id, w.nativelink.id);
    assert_eq!(read(&w.db, &created.id).status, TaskStatus::Archived);
}

#[test]
fn coordinator_update_declares_repository_and_start_commits_the_hold() {
    let w = world();
    let execution = create_ready_chore_execution(&w.db, &w.origin.id);
    let (_, binding) = setup_gatekeeper_event(&w.db, &w.mono.id, &read(&w.db, &w.origin.id));
    apply(
        &w,
        &binding,
        FrontendRequest::UpdateWorkItem {
            id: w.origin.id.clone(),
            patch: Box::new(WorkItemPatch::builder().target_repo_remote_url(NATIVELINK_SLUG).build()),
        },
    )
    .unwrap();
    let err = apply(
        &w,
        &binding,
        FrontendRequest::RequestExecution {
            input: RequestExecutionInput::builder().work_item_id(&w.origin.id).build(),
        },
    )
    .unwrap_err();
    assert!(err.downcast_ref::<RepoMismatch>().is_some(), "{err:#}");
    let held = read(&w.db, &w.origin.id);
    assert_eq!(held.status, TaskStatus::Blocked);
    assert_eq!(held.blocked_reason.as_deref(), Some(BLOCKED_REASON_REPO_MISMATCH));
    assert!(!held.autostart);
    assert_eq!(query_status(&w, "work_executions", &execution.id), "cancelled");
    assert!(
        w.db.request_execution(RequestExecutionInput::builder().work_item_id(&w.origin.id).build())
            .is_err()
    );
    assert_eq!(
        read(&w.db, &w.origin.id).blocked_reason.as_deref(),
        Some(BLOCKED_REASON_REPO_MISMATCH)
    );
}

// --- removing cross-product waits --------------------------------------------

fn remove_request(dependent: &str, prerequisite: &str) -> FrontendRequest {
    FrontendRequest::RemoveDependency {
        input: boss_protocol::RemoveDependencyInput {
            dependent: dependent.to_owned(),
            prerequisite: prerequisite.to_owned(),
            relation: None,
            reason: Some("The new item unblocks the origin, so the wait is backwards".into()),
        },
    }
}

/// Accept a follow-up into nativelink, which makes it wait on the origin.
fn accepted_cross_product_followup(w: &World) -> (GatekeeperBinding, Task) {
    let (binding, proposal) = followup_event(w, "Investigate the failure blocking the origin");
    let result =
        w.db.triage_followup_proposal(
            &binding,
            &proposal,
            accept(FollowupMemberOverride {
                product_id: Some(w.nativelink.id.clone()),
                ..Default::default()
            }),
        )
        .unwrap();
    let created = read(&w.db, &result.created_task_id.unwrap());
    assert_eq!(
        w.db.gating_prereqs_for(&created.id).unwrap(),
        std::slice::from_ref(&w.origin.id)
    );
    (binding, created)
}

#[test]
fn the_wait_a_cross_product_followup_was_created_with_can_be_removed() {
    let w = world();
    let (binding, created) = accepted_cross_product_followup(&w);
    assert_eq!(created.status, TaskStatus::Blocked);

    apply(&w, &binding, remove_request(&created.id, &w.origin.id)).unwrap();

    assert!(w.db.gating_prereqs_for(&created.id).unwrap().is_empty());
    assert_eq!(read(&w.db, &created.id).status, TaskStatus::Todo);
    let detail = w.db.gatekeeper_event_detail(&binding.event_id).unwrap();
    let action = detail
        .actions
        .iter()
        .find(|a| a.action_kind == boss_protocol::GatekeeperActionKind::RemoveDependency)
        .expect("the removal is audited");
    let audit: serde_json::Value = serde_json::from_str(&action.detail_json).unwrap();
    assert_eq!(
        audit["reason"],
        "The new item unblocks the origin, so the wait is backwards"
    );
    assert_eq!(audit["before"]["edge_present"], true, "{audit}");
    assert_eq!(audit["before"]["dependent_status"], "blocked", "{audit}");
    assert_eq!(audit["after"]["edge_present"], false, "{audit}");
    assert_eq!(audit["after"]["dependent_status"], "todo", "{audit}");
    assert_eq!(audit["product_id"], w.nativelink.id.as_str(), "{audit}");
}

#[test]
fn an_unrelated_cross_product_edge_cannot_be_removed() {
    let w = world();
    let native = create_test_chore(&w.db, w.nativelink.id.clone(), "Unrelated native work");
    let other = create_test_chore(&w.db, w.mono.id.clone(), "Unrelated mono work");
    w.db.add_dependency(AddDependencyInput {
        dependent: native.id.clone(),
        prerequisite: other.id.clone(),
        relation: None,
    })
    .unwrap();
    let (_event_id, binding) = setup_gatekeeper_event(&w.db, &w.mono.id, &w.origin);

    let err = apply(&w, &binding, remove_request(&native.id, &other.id)).unwrap_err();

    assert_eq!(
        error_text(err),
        "The edge does not touch the active event's item or its pull request chain."
    );
    assert_eq!(w.db.gating_prereqs_for(&native.id).unwrap(), [other.id]);
}

#[test]
fn a_cross_product_wait_offered_on_an_open_card_stays_the_owners_choice() {
    let w = world();
    let (binding, created) = accepted_cross_product_followup(&w);
    let question: OperatorQuestion = serde_json::from_value(serde_json::json!({
        "text": "Drop the wait?",
        "explanation": "Context:\nThe new item waits.\nRecommendation:\nDrop it.",
        "answer_type": {"kind": "multiple_choice", "choices": ["Remove the wait", "Keep waiting"], "options": [
            {"label": "Remove the wait", "disposition": "remove_dependency", "target": w.origin.id},
            {"label": "Keep waiting", "disposition": "resume"}
        ]},
    }))
    .unwrap();
    w.db.connect()
        .unwrap()
        .execute(
            "INSERT INTO operator_questions (id, work_item_id, question_json, status, created_at)
             VALUES (?1, ?2, ?3, 'open', ?4)",
            rusqlite::params![
                next_id("oq"),
                created.id,
                serde_json::to_string(&question).unwrap(),
                now_string()
            ],
        )
        .unwrap();

    let err = apply(&w, &binding, remove_request(&created.id, &w.origin.id)).unwrap_err();

    assert_eq!(
        error_text(err),
        "An open card offers removing this wait as the owner's choice; forward it instead."
    );
    assert_eq!(
        w.db.gating_prereqs_for(&created.id).unwrap(),
        std::slice::from_ref(&w.origin.id)
    );
}

#[test]
fn turning_cross_product_removal_off_restores_the_refusal() {
    let w = world();
    let (binding, created) = accepted_cross_product_followup(&w);
    w.db.set_metadata(
        boss_feature_flags::BG_COORDINATOR_CROSS_PRODUCT_EDGE_REMOVAL_FLAG,
        "false",
    )
    .unwrap();

    let err = apply(&w, &binding, remove_request(&created.id, &w.origin.id)).unwrap_err();

    assert_eq!(error_text(err), "Dependency changes must stay in the asking product.");
    assert_eq!(
        w.db.gating_prereqs_for(&created.id).unwrap(),
        std::slice::from_ref(&w.origin.id)
    );
}
