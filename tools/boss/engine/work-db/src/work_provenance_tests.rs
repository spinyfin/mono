use crate::WorkDbTestCreators;
use crate::task_status_audit::WriteAttribution;
use std::cell::Cell;

use boss_protocol::{
    BossBugComponent, CREATED_VIA_ATTENTION, CREATED_VIA_BOSSCTL, CREATED_VIA_CI_FIX_PREFIX, CREATED_VIA_CLI,
    CREATED_VIA_DEFERRED_SCOPE_PREFIX, CREATED_VIA_ENGINE_AUTO, CREATED_VIA_IDEA_GRADUATION_PREFIX,
    CREATED_VIA_MAC_APP, CREATED_VIA_MERGE_CONFLICT_PREFIX, CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX,
    CREATED_VIA_UNKNOWN, CreateChoreInput, CreateProjectInput, CreateRevisionInput, EffortLevel, GatekeeperBugAction,
    GatekeeperBugReport, GatekeeperTriggerKind, LAST_STATUS_ACTOR_BOSS, LAST_STATUS_ACTOR_HUMAN, ReasoningMode,
    WorkItem, WorkItemPatch, WorkProvenanceAvailability, WorkProvenanceCreatorKind, WorkProvenanceSource,
};
use rusqlite::params;

use crate::gatekeeper_guard::GatekeeperBinding;
use crate::test_support::{create_test_product_named, open_db};
use crate::work_provenance::CreationProvenance;
use crate::{FakePrStateChecker, PrOpenState, WorkDb, next_id, now_string};

fn task_from_item(item: WorkItem) -> boss_protocol::Task {
    match item {
        WorkItem::Task(t) | WorkItem::Chore(t) => t,
        other => panic!("expected task or chore, got {other:?}"),
    }
}

fn find_tree_task<'a>(tree: &'a boss_protocol::WorkTree, id: &str) -> &'a boss_protocol::Task {
    tree.tasks
        .iter()
        .chain(tree.chores.iter())
        .find(|t| t.id == id)
        .unwrap_or_else(|| panic!("task {id} missing from work tree"))
}

pub(crate) fn setup_gatekeeper_event(
    db: &WorkDb,
    product_id: &str,
    handled: &boss_protocol::Task,
) -> (String, GatekeeperBinding) {
    let conn = db.connect().unwrap();
    let event_id = next_id("gke");
    let exec_id = next_id("exec");
    let token = next_id("tok");
    let now = now_string();
    let desc_sha = crate::gatekeeper::task_description_sha256(&handled.description);
    conn.execute(
        "INSERT INTO gatekeeper_events (
             id, work_item_id, product_id, execution_id, trigger_kind,
             original_payload_json, task_snapshot_updated_at, task_description_sha256,
             state, coordinator_spawn_token, created_at, started_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, '{}', ?6, ?7, 'evaluating', ?8, ?9, ?9)",
        params![
            event_id,
            handled.id,
            product_id,
            exec_id,
            GatekeeperTriggerKind::OperatorQuestion.as_str(),
            handled.updated_at,
            desc_sha,
            token,
            now
        ],
    )
    .unwrap();
    (
        event_id.clone(),
        GatekeeperBinding {
            event_id,
            spawn_token: token,
        },
    )
}

#[test]
fn cli_mac_app_and_coordinator_attribution_are_distinct_and_never_invent_message_id() {
    let (_dir, db) = open_db();
    let product = create_test_product_named(&db, "Attribution");

    // 1. User CLI chore (with positive human terminal evidence).
    let cli_ctx = CreationProvenance::builder().source_kind("human_rpc").build();
    let cli_chore = db
        .create_chore_with_creation_provenance(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("User CLI chore")
                .created_via(CREATED_VIA_CLI)
                .build(),
            LAST_STATUS_ACTOR_HUMAN,
            Some("rpc:create_chore peer=socket_client human_evidence=tty"),
            Some(&cli_ctx),
            crate::insert_helpers::RowTrigger::fixture(),
        )
        .unwrap();
    let cli_prov = cli_chore.provenance.as_ref().expect("CLI provenance");
    assert_eq!(cli_prov.creator_kind, WorkProvenanceCreatorKind::HumanCli);
    assert_eq!(cli_prov.creator_label, "CLI");
    assert_eq!(cli_prov.creator_actor.as_deref(), Some(LAST_STATUS_ACTOR_HUMAN));
    assert_eq!(cli_prov.availability, WorkProvenanceAvailability::Recorded);

    // 2. Coordinator using the exact same `created_via = "cli"` transport.
    let coord_ctx = CreationProvenance::builder()
        .source_kind("coordinator_rpc")
        .coordinator_session_id("sess_coord_1")
        .coordinator_generation_id("gen_chat_9")
        .coordinator_sent_at("1765740100")
        .coordinator_transport("chat")
        .build();
    let coord_chore = db
        .create_chore_with_creation_provenance(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("Coordinator CLI chore")
                .created_via(CREATED_VIA_CLI)
                .build(),
            LAST_STATUS_ACTOR_BOSS,
            Some("rpc:create_chore"),
            Some(&coord_ctx),
            crate::insert_helpers::RowTrigger::fixture(),
        )
        .unwrap();
    let coord_prov = coord_chore.provenance.as_ref().expect("coordinator provenance");
    assert_eq!(coord_prov.creator_kind, WorkProvenanceCreatorKind::CoordinatorChat);
    assert_eq!(coord_prov.creator_label, "Coordinator chat");
    assert_eq!(coord_prov.creator_actor.as_deref(), Some(LAST_STATUS_ACTOR_BOSS));
    assert!(coord_prov.sources.iter().any(|s| matches!(
        s,
        WorkProvenanceSource::CoordinatorChat {
            session_id: Some(sess),
            generation_id: Some(gen_id),
            message_id: None,
            sent_at: Some(sent),
            transport: Some(tr),
        } if sess == "sess_coord_1" && gen_id == "gen_chat_9" && sent == "1765740100" && tr == "chat"
    )));

    // 3. macOS app and bossctl.
    let app_chore = db
        .create_chore_with_attribution(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("Mac app chore")
                .created_via(CREATED_VIA_MAC_APP)
                .build(),
            WriteAttribution {
                actor: LAST_STATUS_ACTOR_HUMAN,
                provenance: None,
            },
        )
        .unwrap();
    assert_eq!(
        app_chore.provenance.as_ref().unwrap().creator_kind,
        WorkProvenanceCreatorKind::HumanApp
    );

    let bossctl_chore = db
        .create_chore_with_creation_provenance(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("Bossctl chore")
                .created_via(CREATED_VIA_BOSSCTL)
                .build(),
            LAST_STATUS_ACTOR_HUMAN,
            Some("rpc:create_chore peer=socket_client human_evidence=tty"),
            Some(&cli_ctx),
            crate::insert_helpers::RowTrigger::fixture(),
        )
        .unwrap();
    assert_eq!(
        bossctl_chore.provenance.as_ref().unwrap().creator_kind,
        WorkProvenanceCreatorKind::HumanCli
    );
    assert_eq!(bossctl_chore.provenance.as_ref().unwrap().creator_label, "bossctl");

    // Equivalence across create response, get_work_item, get_work_tree, and get_work_runtime_patch.
    let single = task_from_item(db.get_work_item(&coord_chore.id).unwrap());
    let tree = db.get_work_tree(&product.id).unwrap();
    let tree_item = find_tree_task(&tree, &coord_chore.id);
    let patch = db
        .get_work_runtime_patch(&product.id, std::slice::from_ref(&coord_chore.id))
        .unwrap();
    let patch_item = task_from_item(patch.items.into_iter().next().unwrap().item);
    assert_eq!(coord_chore.provenance, single.provenance);
    assert_eq!(single.provenance, tree_item.provenance);
    assert_eq!(single.provenance, patch_item.provenance);
}

#[test]
fn legacy_unknown_never_guesses_from_description_or_mutable_last_status_actor() {
    let (_dir, db) = open_db();
    let product = create_test_product_named(&db, "Legacy");
    let chore = db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("Old item")
                .description("Filed by background coordinator from PR #999")
                .created_via(CREATED_VIA_UNKNOWN)
                .build(),
        )
        .unwrap();
    // Simulate a legacy row predating work_item_creation_provenance, whose mutable
    // last_status_actor was later rewritten to 'boss'.
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "DELETE FROM work_item_creation_provenance WHERE work_item_id = ?1",
            [&chore.id],
        )
        .unwrap();
    }
    db.update_work_item_as_actor(
        &chore.id,
        WorkItemPatch {
            status: Some("active".into()),
            ..Default::default()
        },
        LAST_STATUS_ACTOR_BOSS,
    )
    .unwrap();

    let fetched = task_from_item(db.get_work_item(&chore.id).unwrap());
    let prov = fetched.provenance.as_ref().expect("legacy provenance");
    assert_eq!(prov.creator_kind, WorkProvenanceCreatorKind::LegacyUnknown);
    assert_eq!(prov.availability, WorkProvenanceAvailability::Legacy);
    assert_eq!(prov.creator_actor.as_deref(), Some("engine"));
    assert!(prov.sources.is_empty());
    assert!(prov.summary.contains("legacy"));
}

#[test]
fn gatekeeper_boss_bug_records_event_and_handled_item_and_recovers_legacy_filings() {
    let (_dir, db) = open_db();
    let boss_product = db
        .create_product(
            boss_protocol::CreateProductInput::builder()
                .name("Boss")
                .description("Boss product")
                .repo_remote_url("git@github.com:spinyfin/mono.git")
                .build(),
        )
        .unwrap();
    let handled = db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(&boss_product.id)
                .name("Handled target item")
                .created_via(CREATED_VIA_CLI)
                .build(),
        )
        .unwrap();
    let (event_id, binding) = setup_gatekeeper_event(&db, &boss_product.id, &handled);

    // Search first (required by gatekeeper_boss_bug).
    db.gatekeeper_boss_bug(&binding, true, GatekeeperBugAction::Search { query: None })
        .unwrap();
    let detail = db
        .gatekeeper_boss_bug(
            &binding,
            true,
            GatekeeperBugAction::File {
                report: Box::new(GatekeeperBugReport {
                    name: "Missing digest provenance".into(),
                    component: BossBugComponent::Engine,
                    observed: "Bug chores lacked event links".into(),
                    expected: "Bug chores carry digest event and handled item".into(),
                    evidence: "Observed in work_item_id task_abc".into(),
                    dedup_reason: "No matching open bug".into(),
                    effort: EffortLevel::Small,
                    reasoning: ReasoningMode::Standard,
                    effort_matched_rule: "rule 1".into(),
                    effort_reasons: "scoped fix".into(),
                }),
            },
        )
        .unwrap();
    let filed_action = detail
        .actions
        .iter()
        .find(|a| a.action_kind == boss_protocol::GatekeeperActionKind::FileBossBug)
        .expect("file_boss_bug action");
    let filed_id = &filed_action.target_id;

    // 1. Freshly filed bug has Recorded DigestEvent with both event_id and handled item.
    let fetched = task_from_item(db.get_work_item(filed_id).unwrap());
    let prov = fetched.provenance.as_ref().expect("bug provenance");
    assert_eq!(prov.creator_kind, WorkProvenanceCreatorKind::BackgroundCoordinator);
    assert_eq!(prov.availability, WorkProvenanceAvailability::Recorded);
    assert!(prov.sources.iter().any(|s| matches!(
        s,
        WorkProvenanceSource::DigestEvent {
            event_id: eid,
            handled_work_item_id: Some(hid),
            handled_work_item_name: Some(hname),
            handled_work_item_unavailable: false,
            ..
        } if eid == &event_id && hid == &handled.id && hname == "Handled target item"
    )));

    // 2. Simulate a legacy boss_bug row (no work_item_creation_provenance row) — recovers from gatekeeper_actions.
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "DELETE FROM work_item_creation_provenance WHERE work_item_id = ?1",
            [filed_id],
        )
        .unwrap();
    }
    let recovered = task_from_item(db.get_work_item(filed_id).unwrap());
    let rec_prov = recovered.provenance.as_ref().expect("recovered bug provenance");
    assert_eq!(rec_prov.creator_kind, WorkProvenanceCreatorKind::BackgroundCoordinator);
    assert_eq!(rec_prov.availability, WorkProvenanceAvailability::Recovered);
    assert!(rec_prov.sources.iter().any(|s| matches!(
        s,
        WorkProvenanceSource::DigestEvent {
            event_id: eid,
            handled_work_item_id: Some(hid),
            ..
        } if eid == &event_id && hid == &handled.id
    )));

    // 3. Soft-deleting the handled work item marks it unavailable without fabricating.
    db.delete_work_item(&handled.id).unwrap();
    let after_delete = task_from_item(db.get_work_item(filed_id).unwrap());
    let del_prov = after_delete.provenance.as_ref().unwrap();
    assert!(del_prov.sources.iter().any(|s| matches!(
        s,
        WorkProvenanceSource::DigestEvent {
            handled_work_item_unavailable: true,
            ..
        }
    )));
}

#[test]
fn post_merge_review_with_finding_count_and_pr_link() {
    let (_dir, db) = open_db();
    let product = create_test_product_named(&db, "ReviewOrigin");
    let root = db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("Original PR task")
                .created_via(CREATED_VIA_CLI)
                .build(),
        )
        .unwrap();
    let proposal_id = next_id("prp");
    let batch_id = next_id("prb");
    let exec_id = next_id("exec");
    let now = now_string();
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET pr_url = 'https://github.com/spinyfin/mono/pull/4200' WHERE id = ?1",
            [&root.id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, priority, created_at)
             VALUES (?1, ?2, 'pr_review', 'completed', 'git@github.com:spinyfin/mono.git', 0, ?3)",
            params![exec_id, root.id, now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pr_review_batches (
                 id, cycle_root_id, base_sha, classification_json, created_at, phase,
                 pr_number, pr_url, status, target_sha, updated_at, final_verdict_proposal_id
             ) VALUES (?1, ?2, 'base', '{}', ?3, 'post_merge', 4200,
                       'https://github.com/spinyfin/mono/pull/4200', 'completed', 'head', ?3, ?4)",
            params![batch_id, root.id, now, proposal_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO pr_review_verdicts (
                 id, execution_id, work_item_id, head_sha, findings_count, revision_warranted,
                 gate_outcome, created_at, batch_id, proposal_id
             ) VALUES (?1, ?2, ?3, 'head', 3, 1, 'findings', ?4, ?5, ?6)",
            params![next_id("prv"), exec_id, root.id, now, batch_id, proposal_id],
        )
        .unwrap();
    }

    for stamp in [
        format!("{CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX}{proposal_id}"),
        format!(
            "{}{}:{proposal_id}",
            crate::review_scope_gate::CREATED_VIA_PREFIX,
            root.id
        ),
        format!("{}{proposal_id}", crate::review_scope_gate::CREATED_VIA_ACCEPTED_PREFIX),
        format!("{}{proposal_id}", crate::review_scope_gate::CREATED_VIA_FOLLOWUP_PREFIX),
    ] {
        let followup = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(&product.id)
                    .name(format!("Address {stamp}"))
                    .kind_override(boss_protocol::TaskKind::Followup)
                    .created_via(stamp)
                    .maybe_origin_task_short_id(root.short_id)
                    .origin_pr_number(4200)
                    .build(),
            )
            .unwrap();

        assert_creation_matches_reads(&db, &followup);
        let prov = followup.provenance.as_ref().expect("post-merge provenance");
        assert_eq!(prov.creator_kind, WorkProvenanceCreatorKind::PrReview);
        assert!(prov.summary.contains("PR #4200"));
        assert!(prov.summary.contains("3 findings"));
        assert!(prov.sources.iter().any(|s| matches!(
            s,
            WorkProvenanceSource::ReviewBatch {
                batch_id: Some(bid),
                phase: Some(phase),
                finding_count: Some(3),
                ..
            } if bid == &batch_id && phase == "post_merge"
        )));
        assert!(prov.sources.iter().any(|s| matches!(
            s,
            WorkProvenanceSource::PullRequest {
                url: Some(url),
                number: Some(4200),
                ..
            } if url == "https://github.com/spinyfin/mono/pull/4200"
        )));
        assert!(prov.sources.iter().any(|s| matches!(
            s,
            WorkProvenanceSource::WorkItem { id, .. } if id == &root.id
        )));
    }
}

#[test]
fn automation_ci_fix_merge_conflict_deferred_scope_idea_and_split_origins() {
    let (_dir, db) = open_db();
    let product = create_test_product_named(&db, "Origins");
    let project = db
        .create_project(
            CreateProjectInput::builder()
                .product_id(&product.id)
                .name("Seed project")
                .build(),
        )
        .unwrap();

    // Project-seeded design task -> EngineAuto.
    let tree = db.get_work_tree(&product.id).unwrap();
    let design = tree
        .tasks
        .iter()
        .find(|t| t.project_id.as_deref() == Some(project.id.as_str()) && t.kind == boss_protocol::TaskKind::Design)
        .unwrap();
    assert_eq!(
        design.provenance.as_ref().unwrap().creator_kind,
        WorkProvenanceCreatorKind::EngineAuto
    );

    // Automation-produced task + deleted automation fallback.
    let automation = db
        .create_automation(
            boss_protocol::CreateAutomationInput::builder()
                .product_id(&product.id)
                .name("Nightly lint")
                .trigger(boss_protocol::AutomationTrigger::Schedule {
                    cron: "0 14 * * *".into(),
                    timezone: "UTC".into(),
                })
                .standing_instruction("check")
                .build(),
        )
        .unwrap();
    let auto_id = automation.id;
    let auto_chore = db.create_automation_task(&auto_id, "Fix lint", None, &[], &[]).unwrap();
    assert_creation_matches_reads(&db, &auto_chore);
    let fetched_auto = task_from_item(db.get_work_item(&auto_chore.id).unwrap());
    let auto_prov = fetched_auto.provenance.as_ref().unwrap();
    assert_eq!(auto_prov.creator_kind, WorkProvenanceCreatorKind::Automation);
    assert!(auto_prov.sources.iter().any(|s| matches!(
        s,
        WorkProvenanceSource::Automation {
            automation_id,
            name: Some(name),
            unavailable: false,
        } if automation_id == &auto_id && name == "Nightly lint"
    )));

    // Idea graduation (missing/deleted idea -> unavailable = true).
    let idea_chore = db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("From deleted idea")
                .created_via(format!("{CREATED_VIA_IDEA_GRADUATION_PREFIX}idea_deleted"))
                .build(),
        )
        .unwrap();
    let idea_prov = idea_chore.provenance.as_ref().unwrap();
    assert_eq!(idea_prov.creator_kind, WorkProvenanceCreatorKind::IdeaGraduation);
    assert_eq!(idea_prov.availability, WorkProvenanceAvailability::Unavailable);
    assert!(idea_prov.sources.iter().any(|s| matches!(
        s,
        WorkProvenanceSource::SplitFollowup {
            relation,
            idea_id: Some(id),
            unavailable: true,
            ..
        } if relation == "idea_graduation" && id == "idea_deleted"
    )));

    // Deferred scope.
    let origin = db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("Origin work")
                .created_via(CREATED_VIA_CLI)
                .build(),
        )
        .unwrap();
    let deferred = db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("Deferred follow-up")
                .created_via(format!(
                    "{CREATED_VIA_DEFERRED_SCOPE_PREFIX}{}:{}:exec_1:prov_1",
                    origin.id, origin.id
                ))
                .build(),
        )
        .unwrap();
    let def_prov = deferred.provenance.as_ref().unwrap();
    assert_eq!(def_prov.creator_kind, WorkProvenanceCreatorKind::DeferredScope);
    assert!(def_prov.sources.iter().any(|s| matches!(
        s,
        WorkProvenanceSource::SplitFollowup {
            relation,
            origin_work_item_id: Some(oid),
            unavailable: false,
            ..
        } if relation == "deferred_scope" && oid == &origin.id
    )));

    // CI fix and merge conflict revisions.
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/spinyfin/mono/pull/77' WHERE id = ?1",
            [&origin.id],
        )
        .unwrap();
    }
    let ci_rev = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(&origin.id)
                .description("Fix red CI")
                .created_via(format!("{CREATED_VIA_CI_FIX_PREFIX}cir_1"))
                .build(),
            &FakePrStateChecker::always(PrOpenState::Open),
        )
        .unwrap();
    assert_eq!(
        ci_rev.provenance.as_ref().unwrap().creator_kind,
        WorkProvenanceCreatorKind::CiFix
    );
    let mc_rev = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(&origin.id)
                .description("Resolve conflict")
                .created_via(format!("{CREATED_VIA_MERGE_CONFLICT_PREFIX}crz_1"))
                .build(),
            &FakePrStateChecker::always(PrOpenState::Open),
        )
        .unwrap();
    assert_eq!(
        mc_rev.provenance.as_ref().unwrap().creator_kind,
        WorkProvenanceCreatorKind::MergeConflict
    );

    // File-limit split provenance.
    let split_ctx = CreationProvenance::builder()
        .source_kind("file_limit_split")
        .source_work_item_id(&origin.id)
        .build();
    let split_task = db
        .create_chore_with_creation_provenance(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("Prerequisite split")
                .created_via(CREATED_VIA_ENGINE_AUTO)
                .build(),
            "engine",
            Some("over_limit_split"),
            Some(&split_ctx),
            crate::insert_helpers::RowTrigger::fixture(),
        )
        .unwrap();
    let split_prov = split_task.provenance.as_ref().unwrap();
    assert_eq!(split_prov.creator_kind, WorkProvenanceCreatorKind::FileLimitSplit);
    assert!(split_prov.sources.iter().any(|s| matches!(
        s,
        WorkProvenanceSource::SplitFollowup {
            relation,
            origin_work_item_id: Some(oid),
            ..
        } if relation == "file_limit_split" && oid == &origin.id
    )));

    // Accepted follow-up via attention.
    let attn_followup = db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("Accepted follow-up")
                .kind_override(boss_protocol::TaskKind::Followup)
                .created_via(CREATED_VIA_ATTENTION)
                .maybe_origin_task_short_id(origin.short_id)
                .origin_pr_number(77)
                .build(),
        )
        .unwrap();
    let attn_prov = attn_followup.provenance.as_ref().unwrap();
    assert_eq!(attn_prov.creator_kind, WorkProvenanceCreatorKind::Followup);
    assert!(
        attn_prov
            .sources
            .iter()
            .any(|s| matches!(s, WorkProvenanceSource::PullRequest { number: Some(77), .. }))
    );
}

#[test]
fn provenance_writes_are_journaled_for_the_board() {
    let (_dir, db) = open_db();
    let product = create_test_product_named(&db, "KillSwitch");
    let item = db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("Journal probe")
                .build(),
        )
        .unwrap();

    // 1. Provenance writes are journaled for the board.
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "DELETE FROM work_item_creation_provenance WHERE work_item_id = ?1",
            [&item.id],
        )
        .unwrap();
        for sql in [
            "INSERT INTO work_item_creation_provenance(work_item_id, creator_actor, created_via, recorded_at) VALUES (?1, 'human', 'cli', '1')",
            "UPDATE work_item_creation_provenance SET reason = 'changed' WHERE work_item_id = ?1",
            "DELETE FROM work_item_creation_provenance WHERE work_item_id = ?1",
        ] {
            conn.execute("DELETE FROM board_changes", []).unwrap();
            conn.execute(sql, [&item.id]).unwrap();
            let changed: String = conn
                .query_row(
                    "SELECT item_id FROM board_changes WHERE source = 'work_item_creation_provenance'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(changed, item.id);
        }
    }
    // 2. Kill switch OFF: omits provenance and skips side-table writes.
    db.set_work_item_provenance_enabled(false).unwrap();
    assert!(!db.work_item_provenance_enabled().unwrap());
    let off_chore = db
        .create_chore_with_creation_provenance(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("Created while flag off")
                .created_via(CREATED_VIA_CLI)
                .build(),
            LAST_STATUS_ACTOR_HUMAN,
            Some("rpc:create_chore peer=socket_client pid=1234 session=s1 request=r1 human_evidence=tty"),
            None,
            crate::insert_helpers::RowTrigger::fixture(),
        )
        .unwrap();
    assert!(off_chore.provenance.is_none());
    assert!(
        task_from_item(db.get_work_item(&off_chore.id).unwrap())
            .provenance
            .is_none()
    );
    let tree_off = db.get_work_tree(&product.id).unwrap();
    assert!(find_tree_task(&tree_off, &off_chore.id).provenance.is_none());
    {
        let conn = db.connect().unwrap();
        let row_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM work_item_creation_provenance WHERE work_item_id = ?1",
                [&off_chore.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(row_count, 0);
    }

    // 3. Kill switch back ON: immediately projects provenance again.
    db.set_work_item_provenance_enabled(true).unwrap();
    let on_item = task_from_item(db.get_work_item(&off_chore.id).unwrap());
    assert_eq!(
        on_item.provenance.as_ref().unwrap().creator_kind,
        WorkProvenanceCreatorKind::HumanCli
    );
}

#[test]
fn board_provenance_assembly_uses_bounded_queries_independent_of_card_count() {
    let (_dir, db) = open_db();
    let product = create_test_product_named(&db, "Bounded");
    let mut chores = Vec::new();
    for i in 0..40 {
        let chore = db
            .create_chore_with_attribution(
                CreateChoreInput::builder()
                    .product_id(&product.id)
                    .name(format!("Item {i}"))
                    .created_via(CREATED_VIA_CLI)
                    .build(),
                WriteAttribution {
                    actor: LAST_STATUS_ACTOR_HUMAN,
                    provenance: None,
                },
            )
            .unwrap();
        chores.push(chore);
    }

    thread_local! {
        static TRACE_COUNT: Cell<usize> = const { Cell::new(0) };
    }
    fn count_stmt(_event: rusqlite::trace::TraceEvent<'_>) {
        TRACE_COUNT.with(|c| c.set(c.get() + 1));
    }

    let conn = db.connect().unwrap();
    TRACE_COUNT.with(|c| c.set(0));
    conn.trace_v2(rusqlite::trace::TraceEventCodes::SQLITE_TRACE_STMT, Some(count_stmt));
    crate::work_provenance::attach(&conn, &mut [], &mut chores, "bounded_test");
    conn.trace_v2(rusqlite::trace::TraceEventCodes::empty(), None);

    let executed = TRACE_COUNT.with(Cell::get);
    assert!(
        executed <= 6,
        "expected O(1) batched queries for 40 cards, got {executed}"
    );
    assert!(chores.iter().all(|c| c.provenance.is_some()));
}

pub(crate) fn assert_creation_matches_reads(db: &WorkDb, created: &boss_protocol::Task) {
    let read = task_from_item(db.get_work_item(&created.id).unwrap());
    assert!(created.provenance.is_some(), "creator must attach provenance");
    assert_eq!(created.provenance, read.provenance);
    let tree = db.get_work_tree(&created.product_id).unwrap();
    assert_eq!(created.provenance, find_tree_task(&tree, &created.id).provenance);
    assert_eq!(
        created.provenance.as_ref().unwrap().created_via.as_deref(),
        Some(created.created_via.as_str())
    );
}

#[test]
fn legacy_cli_uses_creation_audit_and_never_mutable_actor_or_transport_alone() {
    let (_dir, db) = open_db();
    let product = create_test_product_named(&db, "Legacy actors");
    let chore = db
        .create_chore_with_attribution(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("Coordinator legacy CLI")
                .created_via(CREATED_VIA_CLI)
                .build(),
            WriteAttribution {
                actor: LAST_STATUS_ACTOR_BOSS,
                provenance: None,
            },
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "DELETE FROM work_item_creation_provenance WHERE work_item_id = ?1",
            [&chore.id],
        )
        .unwrap();
    db.update_work_item_as_actor(
        &chore.id,
        WorkItemPatch {
            status: Some("active".into()),
            ..Default::default()
        },
        LAST_STATUS_ACTOR_HUMAN,
    )
    .unwrap();
    let read = task_from_item(db.get_work_item(&chore.id).unwrap());
    let prov = read.provenance.unwrap();
    assert_eq!(prov.creator_kind, WorkProvenanceCreatorKind::CoordinatorChat);
    assert_eq!(prov.creator_actor.as_deref(), Some(LAST_STATUS_ACTOR_BOSS));
    assert_eq!(prov.availability, WorkProvenanceAvailability::Recovered);
    db.connect()
        .unwrap()
        .execute("DELETE FROM task_status_audit WHERE work_item_id = ?1", [&chore.id])
        .unwrap();
    let read = task_from_item(db.get_work_item(&chore.id).unwrap());
    let prov = read.provenance.unwrap();
    assert_eq!(prov.creator_kind, WorkProvenanceCreatorKind::LegacyUnknown);
    assert_eq!(prov.creator_actor, None);
    assert_eq!(prov.created_via.as_deref(), Some("cli"));
}

#[test]
fn imported_chore_and_project_seed_return_final_provenance() {
    let (_dir, db) = open_db();
    let product = create_test_product_named(&db, "Creator boundaries");
    let imported = db
        .import_chore_with_external_ref(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("Imported issue")
                .created_via(boss_protocol::CREATED_VIA_EXTERNAL_TRACKER_SYNC)
                .build(),
            "github",
            "acme/widget#12",
            &serde_json::json!({"html_url": "https://github.com/acme/widget/issues/12"}),
            "Imported issue",
            "details",
        )
        .unwrap();
    assert_creation_matches_reads(&db, &imported);
    assert!(imported.provenance.unwrap().sources.iter().any(
        |s| matches!(s, WorkProvenanceSource::ExternalTracker { canonical_id, .. } if canonical_id == "acme/widget#12")
    ));
    let conn = db.connect().unwrap();
    let seed = crate::followup_shape::create_project_seed(
        &conn,
        CreateChoreInput::builder()
            .product_id(&product.id)
            .name("Follow-up project")
            .created_via(CREATED_VIA_ATTENTION)
            .build(),
        LAST_STATUS_ACTOR_HUMAN,
        None,
        boss_protocol::CreationTrigger::WorkerFollowupProposal {
            proposal_id: "proposal_fixture".to_owned(),
            origin_work_item_id: None,
        },
    )
    .unwrap();
    drop(conn);
    assert_creation_matches_reads(&db, &seed);
    let project = db
        .create_project_with_attribution(
            CreateProjectInput::builder()
                .product_id(&product.id)
                .name("Coordinator project")
                .build(),
            WriteAttribution {
                actor: LAST_STATUS_ACTOR_BOSS,
                provenance: None,
            },
            crate::insert_helpers::RowTrigger::fixture(),
        )
        .unwrap();
    let tree = db.get_work_tree(&product.id).unwrap();
    let design = tree
        .tasks
        .iter()
        .find(|t| t.project_id.as_deref() == Some(&project.id))
        .unwrap();
    assert_eq!(
        design.provenance.as_ref().unwrap().creator_kind,
        WorkProvenanceCreatorKind::EngineAuto
    );
    assert_eq!(
        design.provenance.as_ref().unwrap().creator_actor.as_deref(),
        Some(LAST_STATUS_ACTOR_BOSS)
    );
}

#[test]
fn provenance_metadata_triggers_journal_changes_and_lookups_use_indexes() {
    let (_dir, db) = open_db();
    let conn = db.connect().unwrap();
    for sql in [
        "INSERT INTO metadata(key, value) VALUES ('work_item_provenance', 'false')",
        "UPDATE metadata SET value = 'true' WHERE key = 'work_item_provenance'",
        "DELETE FROM metadata WHERE key = 'work_item_provenance'",
    ] {
        conn.execute("DELETE FROM board_changes", []).unwrap();
        conn.execute(sql, []).unwrap();
        let source: String = conn
            .query_row("SELECT source FROM board_changes", [], |r| r.get(0))
            .unwrap();
        assert_eq!(source, "metadata");
    }
    for (table, column) in [
        ("pr_review_batches", "final_verdict_proposal_id"),
        ("pr_review_verdicts", "revision_task_id"),
        ("followup_materializations", "task_id"),
    ] {
        let plan: Vec<String> = conn
            .prepare(&format!(
                "EXPLAIN QUERY PLAN SELECT * FROM {table} WHERE {column} IN (SELECT value FROM json_each(?1))"
            ))
            .unwrap()
            .query_map(["[\"requested\"]"], |r| r.get(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            plan.iter().any(|line| line.contains("SEARCH") && line.contains(column)),
            "{plan:?}"
        );
        assert!(
            !plan.iter().any(|line| line.contains(&format!("SCAN {table}"))),
            "{plan:?}"
        );
    }
    let plan: Vec<String> = conn
        .prepare(
            "EXPLAIN QUERY PLAN SELECT work_item_id, actor, basis, id FROM task_status_audit
         WHERE work_item_id IN (SELECT value FROM json_each(?1))
           AND property = 'status' AND old_value IS NULL
           AND age_is_lower_bound = 0 AND basis != 'unknown_legacy'",
        )
        .unwrap()
        .query_map(["[\"requested\"]"], |r| r.get(3))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert!(
        plan.iter()
            .any(|line| line.contains("COVERING INDEX idx_task_status_audit_creation_provenance")),
        "{plan:?}"
    );
}

#[test]
fn retained_projection_refreshes_provenance_when_sources_change() {
    use crate::board_caches::BoardCaches;
    use boss_metrics::population_timing::PopulationTrace;
    let (_dir, db) = open_db();
    let product = create_test_product_named(&db, "Retained provenance");
    let automation = db
        .create_automation(
            boss_protocol::CreateAutomationInput::builder()
                .product_id(&product.id)
                .name("Original automation")
                .trigger(boss_protocol::AutomationTrigger::Schedule {
                    cron: "0 14 * * *".into(),
                    timezone: "UTC".into(),
                })
                .standing_instruction("check")
                .build(),
        )
        .unwrap();
    let created = db
        .create_automation_task(&automation.id, "Produced chore", None, &[], &[])
        .unwrap();
    let mut retained = None;
    let caches = BoardCaches::default();
    for expected in ["Original automation", "Renamed automation"] {
        if expected == "Renamed automation" {
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE automations SET name = 'Renamed automation' WHERE id = ?1",
                    [&automation.id],
                )
                .unwrap();
        }
        let (tree, _) = db
            .refresh_board_projection(
                &product.id,
                &mut retained,
                &mut PopulationTrace::disabled(),
                &caches,
                100,
            )
            .unwrap();
        assert!(retained.is_some());
        let card = find_tree_task(&tree, &created.id);
        assert_eq!(
            card.provenance,
            find_tree_task(&db.get_work_tree_at(&product.id, 100).unwrap(), &created.id).provenance
        );
        assert!(card.provenance.as_ref().unwrap().summary.contains(expected));
    }
}

#[test]
fn accepted_followups_use_final_materialization_for_chore_task_and_project() {
    let (_dir, db) = open_db();
    let product = create_test_product_named(&db, "Followup creators");
    let project = db
        .create_project(
            CreateProjectInput::builder()
                .product_id(&product.id)
                .name("Followup parent")
                .build(),
        )
        .unwrap();
    let origin = db
        .create_task(
            boss_protocol::CreateTaskInput::builder()
                .product_id(&product.id)
                .project_id(&project.id)
                .name("Origin")
                .build(),
        )
        .unwrap();
    for kind in ["chore", "task", "project"] {
        let (member, _) = db
            .create_attention(
                boss_protocol::CreateAttentionInput::builder()
                    .kind("followup")
                    .association_task_id(&origin.id)
                    .source_kind("task_transcript")
                    .source_task_id(&origin.id)
                    .proposed_name(format!("Accepted {kind}"))
                    .proposed_description("Improve handling")
                    .proposed_work_kind(kind)
                    .build(),
            )
            .unwrap();
        let conn = db.connect().unwrap();
        let (created, _) = crate::attentions::create_followup_task_for_member_in_tx(
            &conn,
            crate::attentions::FollowupCreationContext {
                origin: &origin,
                unfinished_source: None,
                actor: LAST_STATUS_ACTOR_HUMAN,
                provenance: None,
            },
            &member,
            &Default::default(),
            crate::attentions::FollowupAcceptMode::Human,
        )
        .unwrap();
        drop(conn);
        assert_creation_matches_reads(&db, &created);
        assert!(created.provenance.unwrap().sources.iter().any(|s| matches!(s,
            WorkProvenanceSource::SplitFollowup { attention_id: Some(id), .. } if id == &member.id)));
    }
}

#[test]
fn owner_prerequisite_and_automatic_split_use_real_creation_path() {
    use crate::prerequisite_question::{Approval, SplitOrigin};
    let (_dir, db) = open_db();
    let product = create_test_product_named(&db, "Split creators");
    let origin = db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("Split source")
                .build(),
        )
        .unwrap();
    let question = boss_protocol::OperatorQuestionView::builder()
        .id("split-question")
        .text("Create a prerequisite?")
        .answer_type(boss_protocol::OperatorAnswerType::YesNo)
        .explanation("Create the first capability")
        .asked_at("100")
        .execution_id("split-exec")
        .build();
    for (name, kind, expected) in [
        (
            "Owner prerequisite",
            SplitOrigin::OwnerApproved,
            WorkProvenanceCreatorKind::Prerequisite,
        ),
        (
            "Automatic split",
            SplitOrigin::OverLimitAuto,
            WorkProvenanceCreatorKind::FileLimitSplit,
        ),
    ] {
        let conn = db.connect().unwrap();
        let linked = crate::prerequisite_question::approve_in_tx(
            &mut crate::event_publish::PendingEvents::new(),
            &conn,
            &origin,
            Approval::builder()
                .question(&question)
                .proposed((name, "Implement the first capability"))
                .answered_at(chrono::DateTime::from_timestamp(100, 0).unwrap())
                .now("100")
                .origin(kind)
                .park(false)
                .build(),
            WriteAttribution {
                actor: LAST_STATUS_ACTOR_HUMAN,
                provenance: None,
            },
        )
        .unwrap();
        drop(conn);
        let read = task_from_item(db.get_work_item(&linked.id).unwrap());
        let prov = read.provenance.unwrap();
        assert_eq!(prov.creator_kind, expected);
        assert!(prov.sources.iter().any(|s| matches!(s, WorkProvenanceSource::SplitFollowup { origin_work_item_id: Some(id), .. } if id == &origin.id)));
    }
}

#[test]
fn gatekeeper_mutation_returns_same_provenance_as_later_reads() {
    let (_dir, db) = open_db();
    let product = create_test_product_named(&db, "Gatekeeper creator");
    let origin = db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("Handled work")
                .build(),
        )
        .unwrap();
    let (event_id, binding) = setup_gatekeeper_event(&db, &product.id, &origin);
    let result = db
        .apply_gatekeeper_mutation(
            &binding,
            boss_protocol::FrontendRequest::CreateChore {
                input: CreateChoreInput::builder()
                    .product_id(&product.id)
                    .name("Gatekeeper followup")
                    .build(),
            },
            |_| false,
        )
        .unwrap();
    let created = match result.response {
        boss_protocol::FrontendEvent::WorkItemCreated { item } => task_from_item(item),
        other => panic!("unexpected response {other:?}"),
    };
    assert_creation_matches_reads(&db, &created);
    assert!(
        created
            .provenance
            .unwrap()
            .sources
            .iter()
            .any(|s| matches!(s, WorkProvenanceSource::DigestEvent { event_id: id, .. } if id == &event_id))
    );
}

#[test]
fn pr_comment_revision_is_human_feedback_and_has_no_review_batch() {
    let (_dir, db) = open_db();
    let product = create_test_product_named(&db, "Comment revisions");
    let origin = db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("PR owner")
                .build(),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/acme/widget/pull/8' WHERE id = ?1",
            [&origin.id],
        )
        .unwrap();
    let revision = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(&origin.id)
                .description("Apply human feedback")
                .created_via("pr-comment:acme/widget#8:12345")
                .build(),
            &FakePrStateChecker::always(PrOpenState::Open),
        )
        .unwrap();
    assert_creation_matches_reads(&db, &revision);
    let prov = revision.provenance.unwrap();
    assert_eq!(prov.creator_kind, WorkProvenanceCreatorKind::HumanPrComment);
    assert!(
        !prov
            .sources
            .iter()
            .any(|s| matches!(s, WorkProvenanceSource::ReviewBatch { .. }))
    );
    assert!(prov.sources.iter().any(|s| matches!(s, WorkProvenanceSource::PrComment { url, comment_id } if url == "https://github.com/acme/widget/pull/8#issuecomment-12345" && comment_id == "12345")));
}

#[test]
fn deferred_scope_and_design_insert_responses_match_later_reads() {
    let (_dir, db) = open_db();
    let product = create_test_product_named(&db, "Deferred creator");
    let input = CreateProjectInput::builder()
        .product_id(&product.id)
        .name("Design container")
        .no_design_task(true)
        .build();
    let project = db.create_project(input.clone()).unwrap();
    let conn = db.connect().unwrap();
    let design = crate::revision_helpers::insert_design_task_for_project_in_tx(
        &conn,
        &project.id,
        &input,
        "Design brief",
        LAST_STATUS_ACTOR_BOSS,
        None,
    )
    .unwrap();
    drop(conn);
    assert_creation_matches_reads(&db, &design);
    let conn = db.connect().unwrap();
    let execution_id = next_id("exec");
    conn.execute("INSERT INTO work_executions(id, work_item_id, repo_remote_url, kind, status, priority, created_at) VALUES (?1, ?2, ?4, 'task_implementation', 'completed', 0, ?3)", params![execution_id, design.id, now_string(), "git@github.com:acme/widget.git"]).unwrap();
    let line = boss_protocol::DeferredScopeProposalPayload::builder()
        .summary("Improve source handling")
        .reason("A separate capability")
        .build()
        .marker_line();
    let followup =
        crate::deferred_scope::create_followup_in_tx(&conn, None, &execution_id, "source-provenance", &line).unwrap();
    drop(conn);
    assert_creation_matches_reads(&db, &followup);
}

#[test]
fn linked_summary_matches_parts_for_document_and_coordinator_revisions() {
    let (_dir, db) = open_db();
    let product = create_test_product_named(&db, "Revision labels");
    for (name, via, context) in [
        ("Document", "doc-comment:design:comment", None),
        (
            "Coordinator",
            CREATED_VIA_CLI,
            Some(
                CreationProvenance::builder()
                    .source_kind("coordinator_rpc")
                    .coordinator_transport("chat")
                    .build(),
            ),
        ),
    ] {
        let origin = db
            .create_chore(CreateChoreInput::builder().product_id(&product.id).name(name).build())
            .unwrap();
        db.connect().unwrap().execute("UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/acme/widget/pull/42' WHERE id = ?1", [&origin.id]).unwrap();
        let revision = db
            .create_revision_with_creation_provenance(
                CreateRevisionInput::builder()
                    .parent_task_id(&origin.id)
                    .description("Apply feedback")
                    .created_via(via)
                    .build(),
                &FakePrStateChecker::always(PrOpenState::Open),
                LAST_STATUS_ACTOR_BOSS,
                None,
                context.as_ref(),
                crate::insert_helpers::RowTrigger::fixture(),
            )
            .unwrap();
        let prov = revision.provenance.unwrap();
        let text: String = prov
            .parts
            .iter()
            .map(|part| match part {
                boss_protocol::WorkProvenancePart::Text { text } => text.as_str(),
                boss_protocol::WorkProvenancePart::Source { label, .. } => label.as_str(),
                boss_protocol::WorkProvenancePart::Timestamp { value } => value.as_str(),
            })
            .collect();
        if name == "Document" {
            assert!(!prov.parts.is_empty(), "document revision should have linked parts");
            assert_eq!(prov.summary, text);
        } else {
            assert!(
                prov.parts.is_empty(),
                "coordinator text-only parts should be compacted away"
            );
        }
        assert!(prov.summary.contains(if name == "Coordinator" {
            "Coordinator created a revision"
        } else {
            "for "
        }));
    }
}

#[test]
fn creation_provenance_creator_actor_override_and_worker_assembly_and_kill_switch_writes() {
    let (_dir, db) = open_db();
    let product = create_test_product_named(&db, "Actor override and worker");
    let origin = db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("Origin chore")
                .build(),
        )
        .unwrap();

    // Batch write actor "engine" with CreationProvenance::creator_actor("human")
    // and positive `source_kind = "human_rpc"` -> HumanCli.
    let human_override = CreationProvenance::builder()
        .creator_actor(boss_protocol::LAST_STATUS_ACTOR_HUMAN)
        .source_kind("human_rpc")
        .build();
    let batch_items = db
        .create_many_chores_with_creation_provenance(
            boss_protocol::CreateManyChoresInput {
                items: vec![
                    CreateChoreInput::builder()
                        .product_id(&product.id)
                        .name("Batch human chore")
                        .created_via(CREATED_VIA_CLI)
                        .build(),
                ],
            },
            boss_protocol::LAST_STATUS_ACTOR_ENGINE,
            None,
            Some(&human_override),
            crate::insert_helpers::RowTrigger::fixture(),
        )
        .unwrap();
    let batch_chore = &batch_items[0];
    assert_creation_matches_reads(&db, batch_chore);
    let batch_prov = batch_chore.provenance.as_ref().unwrap();
    assert_eq!(batch_prov.creator_kind, WorkProvenanceCreatorKind::HumanCli);
    assert_eq!(
        batch_prov.creator_actor.as_deref(),
        Some(boss_protocol::LAST_STATUS_ACTOR_HUMAN)
    );

    // Worker peer provenance reports Worker instead of HumanCli.
    let worker_extra = CreationProvenance::builder()
        .creator_actor("worker")
        .source_kind("worker")
        .source_execution_id("exec_worker_42")
        .source_work_item_id(&origin.id)
        .build();
    let worker_chore = db
        .create_chore_with_creation_provenance(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("Worker chore")
                .created_via(CREATED_VIA_CLI)
                .build(),
            boss_protocol::LAST_STATUS_ACTOR_HUMAN,
            None,
            Some(&worker_extra),
            crate::insert_helpers::RowTrigger::fixture(),
        )
        .unwrap();
    assert_creation_matches_reads(&db, &worker_chore);
    let worker_prov = worker_chore.provenance.as_ref().unwrap();
    assert_eq!(worker_prov.creator_kind, WorkProvenanceCreatorKind::Worker);
    assert_eq!(worker_prov.creator_label, "Worker");
    assert_eq!(worker_prov.creator_actor.as_deref(), Some("worker"));
    assert!(worker_prov.sources.iter().any(|s| matches!(
        s,
        WorkProvenanceSource::WorkerExecution {
            execution_id,
            work_item_id: Some(item_id),
        } if execution_id == "exec_worker_42" && item_id == &origin.id
    )));
}

#[test]
fn live_revision_and_merge_decision_stamps_link_their_origin() {
    let (_dir, db) = open_db();
    let product = create_test_product_named(&db, "Live origin stamps");
    for (via, actor, kind, summary) in [
        (
            "operator",
            "human",
            WorkProvenanceCreatorKind::HumanApp,
            "You created a revision in the app",
        ),
        (
            "major-deferred-scope-continue:question",
            "human",
            WorkProvenanceCreatorKind::DeferredScope,
            "Owner-requested revision to finish deferred scope",
        ),
        (
            "major-deferred-scope-continue:engine-question",
            "engine",
            WorkProvenanceCreatorKind::DeferredScope,
            "Owner-requested revision to finish deferred scope",
        ),
        (
            "merge-decision",
            "engine",
            WorkProvenanceCreatorKind::EngineAuto,
            "Merge request awaiting owner confirmation",
        ),
    ] {
        let origin = db
            .create_chore(
                CreateChoreInput::builder()
                    .product_id(&product.id)
                    .name("Origin")
                    .force_duplicate(true)
                    .build(),
            )
            .unwrap();
        db.connect().unwrap().execute(
            "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/acme/widget/pull/42' WHERE id = ?1",
            [&origin.id],
        ).unwrap();
        let created = if via == "merge-decision" {
            db.create_chore_with_creation_provenance(
                CreateChoreInput::builder()
                    .product_id(&product.id)
                    .name("Confirm merge")
                    .created_via(crate::merge::merge_intent_decision::created_via_for_decision(
                        &origin.id,
                        "intent",
                        Some("head"),
                    ))
                    .build(),
                actor,
                None,
                None,
                crate::insert_helpers::RowTrigger::fixture(),
            )
            .unwrap()
        } else {
            db.create_revision_with_creation_provenance(
                CreateRevisionInput::builder()
                    .parent_task_id(&origin.id)
                    .description("Finish work")
                    .created_via(via)
                    .build(),
                &FakePrStateChecker::always(PrOpenState::Open),
                actor,
                None,
                None,
                crate::insert_helpers::RowTrigger::fixture(),
            )
            .unwrap()
        };
        assert_creation_matches_reads(&db, &created);
        // Existing rows without the creation side table must resolve these live stamps too.
        for legacy in [false, true] {
            if legacy {
                db.connect()
                    .unwrap()
                    .execute(
                        "DELETE FROM work_item_creation_provenance WHERE work_item_id = ?1",
                        [&created.id],
                    )
                    .unwrap();
            }
            let read = task_from_item(db.get_work_item(&created.id).unwrap());
            let prov = read.provenance.unwrap();
            if legacy && via == "operator" {
                // Without the creation record or a peer=mac_app audit basis,
                // an old operator row keeps neutral legacy wording.
                assert_eq!(prov.creator_kind, WorkProvenanceCreatorKind::LegacyUnknown);
                continue;
            }
            assert_eq!(prov.creator_kind, kind);
            assert_ne!(prov.availability, WorkProvenanceAvailability::Unavailable);
            assert!(prov.summary.starts_with(summary), "{}", prov.summary);
            assert!(
                prov.sources
                    .iter()
                    .any(|s| matches!(s, WorkProvenanceSource::WorkItem { id, .. } if id == &origin.id))
            );
            assert!(prov.sources.iter().any(|s| matches!(s, WorkProvenanceSource::PullRequest { url, .. } if url.as_deref() == Some("https://github.com/acme/widget/pull/42"))));
        }
    }
}

#[test]
fn legacy_cli_worker_basis_is_classified_as_worker_and_ambiguous_basis_never_claims_human() {
    let (_dir, db) = open_db();
    let product = create_test_product_named(&db, "Legacy worker basis");

    let cases = [
        (
            "Legacy worker peer",
            Some("rpc:create_chore peer=worker:exec_worker_42 pid=4242 session=s1 request=r1"),
        ),
        (
            "Legacy progression peer",
            Some("rpc:create_chore peer=progression:exec_prog_99 pid=4242 session=s2 request=r2"),
        ),
        (
            "Legacy ambiguous unknown pid",
            Some("rpc:create_chore peer=socket_client pid=unknown session=s3 request=r3"),
        ),
        ("Legacy ambiguous no peer token", None),
        (
            "Legacy non-worker socket client",
            Some("rpc:create_chore peer=socket_client pid=4242 session=s4 request=r4"),
        ),
    ];

    let mut ids = Vec::new();
    for (name, basis) in cases {
        let chore = db
            .create_chore_with_creation_provenance(
                CreateChoreInput::builder()
                    .product_id(&product.id)
                    .name(name)
                    .created_via(CREATED_VIA_CLI)
                    .build(),
                LAST_STATUS_ACTOR_HUMAN,
                basis,
                None,
                crate::insert_helpers::RowTrigger::fixture(),
            )
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "DELETE FROM work_item_creation_provenance WHERE work_item_id = ?1",
                [&chore.id],
            )
            .unwrap();
        ids.push(chore.id);
    }

    // 1. peer=worker:<run_id> -> Worker (Recovered), keeping execution_id.
    let worker_prov = task_from_item(db.get_work_item(&ids[0]).unwrap()).provenance.unwrap();
    assert_eq!(worker_prov.creator_kind, WorkProvenanceCreatorKind::Worker);
    assert_eq!(worker_prov.availability, WorkProvenanceAvailability::Recovered);
    assert_eq!(worker_prov.creator_actor.as_deref(), Some("worker"));
    assert!(worker_prov.sources.iter().any(|s| matches!(
        s,
        WorkProvenanceSource::WorkerExecution { execution_id, work_item_id: None }
        if execution_id == "exec_worker_42"
    )));

    // 2. peer=progression:<run_id> -> Worker (Recovered), keeping execution_id.
    let prog_prov = task_from_item(db.get_work_item(&ids[1]).unwrap()).provenance.unwrap();
    assert_eq!(prog_prov.creator_kind, WorkProvenanceCreatorKind::Worker);
    assert_eq!(prog_prov.availability, WorkProvenanceAvailability::Recovered);
    assert_eq!(prog_prov.creator_actor.as_deref(), Some("worker"));
    assert!(prog_prov.sources.iter().any(|s| matches!(
        s,
        WorkProvenanceSource::WorkerExecution { execution_id, work_item_id: None }
        if execution_id == "exec_prog_99"
    )));

    // 3 & 4. Basis that cannot rule out a worker must NOT claim HumanCli.
    for id in [&ids[2], &ids[3]] {
        let prov = task_from_item(db.get_work_item(id).unwrap()).provenance.unwrap();
        assert_eq!(prov.creator_kind, WorkProvenanceCreatorKind::LegacyUnknown);
        assert_eq!(prov.availability, WorkProvenanceAvailability::Unavailable);
    }

    // 5. peer=socket_client with a pid but no positive human evidence must NOT claim HumanCli.
    let socket_prov = task_from_item(db.get_work_item(&ids[4]).unwrap()).provenance.unwrap();
    assert_eq!(socket_prov.creator_kind, WorkProvenanceCreatorKind::LegacyUnknown);
    assert_eq!(socket_prov.availability, WorkProvenanceAvailability::Unavailable);
    assert!(!socket_prov.summary.to_lowercase().contains("you"));
}

#[test]
fn incremental_board_refresh_retains_provenance_and_only_recomputes_invalidated_cards() {
    use crate::board_caches::BoardCaches;
    use crate::board_projection::Refresh;
    use boss_metrics::population_timing::PopulationTrace;

    let (_dir, db) = open_db();
    let product = create_test_product_named(&db, "Incremental provenance");
    let stable = db
        .create_chore_with_attribution(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("Unchanged card")
                .created_via(CREATED_VIA_CLI)
                .build(),
            WriteAttribution {
                actor: LAST_STATUS_ACTOR_HUMAN,
                provenance: None,
            },
        )
        .unwrap();
    let updated = db
        .create_chore_with_attribution(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("Updated card")
                .created_via(CREATED_VIA_CLI)
                .build(),
            WriteAttribution {
                actor: LAST_STATUS_ACTOR_HUMAN,
                provenance: None,
            },
        )
        .unwrap();

    let mut retained = None;
    let caches = BoardCaches::default();
    let (initial_tree, initial_refresh) = db
        .refresh_board_projection(
            &product.id,
            &mut retained,
            &mut PopulationTrace::disabled(),
            &caches,
            100,
        )
        .unwrap();
    assert!(matches!(initial_refresh, Refresh::Snapshot(_)));
    assert!(retained.is_some(), "projection retained");
    assert_eq!(find_tree_task(&initial_tree, &stable.id).provenance, stable.provenance);

    // Mutate only `updated`'s creation provenance; the board_changes trigger
    // should invalidate only `updated` and keep `stable` untouched.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_item_creation_provenance SET reason = 'updated reason' WHERE work_item_id = ?1",
            [&updated.id],
        )
        .unwrap();
    let (inc_tree, inc_refresh) = db
        .refresh_board_projection(
            &product.id,
            &mut retained,
            &mut PopulationTrace::disabled(),
            &caches,
            101,
        )
        .unwrap();
    assert_eq!(inc_refresh, Refresh::Incremental(1));
    assert_eq!(
        find_tree_task(&inc_tree, &updated.id)
            .provenance
            .as_ref()
            .and_then(|p| p.reason.as_deref()),
        Some("updated reason")
    );
    assert_eq!(find_tree_task(&inc_tree, &stable.id).provenance, stable.provenance);
}

#[test]
fn incremental_provenance_tracks_non_parent_sources_and_gatekeeper_events() {
    use crate::board_caches::BoardCaches;
    use crate::board_projection::Refresh;
    use boss_metrics::population_timing::PopulationTrace;
    let (_dir, db) = open_db();
    let product = create_test_product_named(&db, "Source invalidation");
    let origin = db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("Origin")
                .build(),
        )
        .unwrap();
    let (event, _) = setup_gatekeeper_event(&db, &product.id, &origin);
    let mut dependents = Vec::new();
    for context in [
        CreationProvenance::builder()
            .source_kind("file_limit_split")
            .source_work_item_id(&origin.id)
            .build(),
        CreationProvenance::builder()
            .source_kind("boss_bug")
            .gatekeeper_event_id(&event)
            .build(),
    ] {
        let task = db
            .create_chore_with_creation_provenance(
                CreateChoreInput::builder()
                    .product_id(&product.id)
                    .name(format!("Dependent {}", context.source_kind.as_deref().unwrap()))
                    .created_via(if context.gatekeeper_event_id.is_some() {
                        boss_protocol::CREATED_VIA_BG_COORDINATOR_BOSS_BUG
                    } else {
                        CREATED_VIA_ENGINE_AUTO
                    })
                    .build(),
                "bg_coordinator",
                None,
                Some(&context),
                crate::insert_helpers::RowTrigger::fixture(),
            )
            .unwrap();
        assert!(task.parent_task_id.is_none());
        assert!(
            task.provenance
                .as_ref()
                .unwrap()
                .sources
                .iter()
                .any(|source| matches!(source,
                    WorkProvenanceSource::SplitFollowup { origin_work_item_id: Some(id), .. } if id == &origin.id
                ) || matches!(source, WorkProvenanceSource::DigestEvent { event_id, .. } if event_id == &event))
        );
        dependents.push(task.id);
    }
    let mut model = None;
    for sql in [
        "UPDATE tasks SET name = name WHERE id = ?1",
        "UPDATE tasks SET name = 'Renamed origin', pr_url = 'https://github.com/example/repo/pull/8' WHERE id = ?1",
        "UPDATE tasks SET deleted_at = '200' WHERE id = ?1",
        "UPDATE gatekeeper_events SET trigger_kind = 'test_changed', decision_summary = 'New decision', work_item_id = (SELECT work_item_id FROM work_item_creation_provenance WHERE source_kind = 'file_limit_split' LIMIT 1) WHERE id = ?2",
        "DELETE FROM gatekeeper_events WHERE id = ?2",
    ] {
        let conn = db.connect().unwrap();
        // Positional parameters permit each mutation to use only the relevant ID.
        let mut stmt = conn.prepare(sql).unwrap();
        if stmt.parameter_count() > 0 {
            stmt.raw_bind_parameter(1, &origin.id).unwrap();
        }
        if stmt.parameter_count() > 1 {
            stmt.raw_bind_parameter(2, &event).unwrap();
        }
        stmt.raw_execute().unwrap();
        drop(stmt);
        drop(conn);
        let (tree, refresh) = db
            .refresh_board_projection(
                &product.id,
                &mut model,
                &mut PopulationTrace::disabled(),
                &BoardCaches::default(),
                100,
            )
            .unwrap();
        assert!(model.is_some());
        if sql != "UPDATE tasks SET name = name WHERE id = ?1" {
            assert!(
                matches!(refresh, Refresh::Incremental(count) if count > 0),
                "{sql}: {refresh:?}"
            );
        }
        let fresh = db.get_work_tree_at(&product.id, 100).unwrap();
        assert_eq!(
            serde_json::to_value(&tree).unwrap(),
            serde_json::to_value(&fresh).unwrap(),
            "{sql}"
        );
        for id in &dependents {
            assert_eq!(
                find_tree_task(&tree, id).provenance,
                find_tree_task(&fresh, id).provenance,
                "{sql}"
            );
        }
    }
}

#[test]
fn provenance_reason_counts_toward_cold_and_incremental_retention_limits() {
    use crate::board_caches::BoardCaches;
    use crate::board_projection::{Refresh, RefreshLimits};
    use boss_metrics::population_timing::PopulationTrace;
    let (_dir, db) = open_db();
    let product = create_test_product_named(&db, "Provenance size");
    let card = db
        .create_chore_with_attribution(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("Small card")
                .created_via(CREATED_VIA_CLI)
                .build(),
            WriteAttribution {
                actor: LAST_STATUS_ACTOR_HUMAN,
                provenance: None,
            },
        )
        .unwrap();
    let mut model = None;
    db.refresh_board_projection(
        &product.id,
        &mut model,
        &mut PopulationTrace::disabled(),
        &BoardCaches::default(),
        100,
    )
    .unwrap();
    let limit = model.as_ref().unwrap().retained_bytes + 128;
    let reason = "r".repeat(limit);
    assert!(serde_json::to_vec(model.as_ref().unwrap().tree()).unwrap().len() < limit);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_item_creation_provenance SET reason = ?2 WHERE work_item_id = ?1",
            params![card.id, reason],
        )
        .unwrap();
    for expected in [Refresh::Incremental(1), Refresh::Snapshot("cold")] {
        let (tree, refresh) = db
            .refresh_board_projection_limited(
                &product.id,
                &mut model,
                &mut PopulationTrace::disabled(),
                &BoardCaches::default(),
                100,
                RefreshLimits {
                    done_sections: None,
                    max_retained_bytes: limit,
                },
            )
            .unwrap();
        assert_eq!(refresh, expected);
        assert!(model.is_none());
        assert_eq!(
            find_tree_task(&tree, &card.id)
                .provenance
                .as_ref()
                .unwrap()
                .reason
                .as_deref(),
            Some(reason.as_str())
        );
        assert_eq!(
            serde_json::to_value(&tree).unwrap(),
            serde_json::to_value(db.get_work_tree_at(&product.id, 100).unwrap()).unwrap()
        );
    }
}

#[test]
fn the_same_command_is_worded_from_who_ran_it_including_unidentified_and_old_items() {
    let (_dir, db) = open_db();
    let product = create_test_product_named(&db, "Command provenance");

    let coordinator = db
        .create_chore_with_creation_provenance(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("Coordinator command")
                .created_via(CREATED_VIA_CLI)
                .build(),
            LAST_STATUS_ACTOR_BOSS,
            Some("rpc:create_chore peer=socket_client pid=1234 session=s1 request=r1"),
            Some(
                &CreationProvenance::builder()
                    .source_kind("coordinator_rpc")
                    .coordinator_session_id("sess_1")
                    .coordinator_generation_id("gen_1")
                    .coordinator_transport("chat")
                    .build(),
            ),
            crate::insert_helpers::RowTrigger::fixture(),
        )
        .unwrap();
    let coordinator_prov = coordinator.provenance.as_deref().unwrap();
    assert_eq!(
        coordinator_prov.creator_kind,
        WorkProvenanceCreatorKind::CoordinatorChat
    );
    assert_eq!(coordinator_prov.summary, "Coordinator created a task");
    assert!(coordinator_prov.sources.iter().any(|source| matches!(
        source,
        WorkProvenanceSource::CoordinatorChat {
            session_id: Some(session),
            generation_id: Some(generation),
            transport: Some(transport),
            ..
        } if session == "sess_1" && generation == "gen_1" && transport == "chat"
    )));

    let person_ctx = CreationProvenance::builder().source_kind("human_rpc").build();
    let person = db
        .create_chore_with_creation_provenance(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("Person command")
                .created_via(CREATED_VIA_CLI)
                .build(),
            LAST_STATUS_ACTOR_HUMAN,
            Some("rpc:create_chore peer=socket_client pid=1234 session=s2 request=r2 human_evidence=tty"),
            Some(&person_ctx),
            crate::insert_helpers::RowTrigger::fixture(),
        )
        .unwrap();
    let person_prov = person.provenance.as_deref().unwrap();
    assert_eq!(person_prov.creator_kind, WorkProvenanceCreatorKind::HumanCli);
    assert_eq!(person_prov.summary, "You created a task from the command line");

    let agent_source = db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("Agent source")
                .build(),
        )
        .unwrap();
    let agent = db
        .create_chore_with_creation_provenance(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("Agent command")
                .created_via(CREATED_VIA_CLI)
                .build(),
            LAST_STATUS_ACTOR_HUMAN,
            Some("rpc:create_chore peer=worker:exec_1 pid=2345 session=s3 request=r3"),
            Some(
                &CreationProvenance::builder()
                    .creator_actor("worker")
                    .source_kind("worker")
                    .source_execution_id("exec_1")
                    .source_work_item_id(&agent_source.id)
                    .build(),
            ),
            crate::insert_helpers::RowTrigger::fixture(),
        )
        .unwrap();
    let agent_prov = agent.provenance.as_deref().unwrap();
    assert_eq!(agent_prov.creator_kind, WorkProvenanceCreatorKind::Worker);
    assert!(agent_prov.summary.starts_with("Agent on T"), "{}", agent_prov.summary);
    assert!(
        agent_prov.summary.ends_with(" created a task"),
        "{}",
        agent_prov.summary
    );

    let unidentified = db
        .create_chore_with_creation_provenance(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("Unidentified command")
                .created_via(CREATED_VIA_CLI)
                .build(),
            LAST_STATUS_ACTOR_HUMAN,
            Some("rpc:create_chore peer=socket_client pid=unknown session=s4 request=r4"),
            Some(
                &CreationProvenance::builder()
                    .creator_actor(LAST_STATUS_ACTOR_HUMAN)
                    .source_kind("unidentified_rpc")
                    .build(),
            ),
            crate::insert_helpers::RowTrigger::fixture(),
        )
        .unwrap();
    let unidentified_prov = unidentified.provenance.as_deref().unwrap();
    assert_eq!(unidentified_prov.creator_kind, WorkProvenanceCreatorKind::LegacyUnknown);
    assert_eq!(unidentified_prov.summary, "Created from the command line");
    assert!(!unidentified_prov.summary.to_lowercase().contains("you"));

    // Legacy items with only `created_via` (no creation record or audit row)
    // keep their legacy wording and never say "You".
    db.set_work_item_provenance_enabled(false).unwrap();
    let mut legacy_items = Vec::new();
    for (name, via, expected) in [
        ("Old CLI", CREATED_VIA_CLI, "Work item created from the command line"),
        (
            "Old app",
            boss_protocol::CREATED_VIA_MAC_APP,
            "Work item created in the Boss app",
        ),
        (
            "Old engine auto",
            boss_protocol::CREATED_VIA_ENGINE_AUTO,
            "Work item created automatically",
        ),
        (
            "Old unknown",
            boss_protocol::CREATED_VIA_UNKNOWN,
            "Origin unavailable (legacy item)",
        ),
    ] {
        let item = db
            .create_chore_with_creation_provenance(
                CreateChoreInput::builder()
                    .product_id(&product.id)
                    .name(name)
                    .created_via(via)
                    .build(),
                LAST_STATUS_ACTOR_HUMAN,
                None,
                None,
                crate::insert_helpers::RowTrigger::fixture(),
            )
            .unwrap();
        db.connect()
            .unwrap()
            .execute("DELETE FROM task_status_audit WHERE work_item_id = ?1", [&item.id])
            .unwrap();
        legacy_items.push((item.id, expected));
    }
    db.set_work_item_provenance_enabled(true).unwrap();
    for (id, expected) in legacy_items {
        let read = task_from_item(db.get_work_item(&id).unwrap());
        let prov = read.provenance.as_deref().unwrap();
        assert_eq!(prov.creator_kind, WorkProvenanceCreatorKind::LegacyUnknown, "{id}");
        assert_eq!(prov.summary, expected, "{id}");
        assert!(!prov.summary.to_lowercase().contains("you"), "{id}: {}", prov.summary);
    }
}
