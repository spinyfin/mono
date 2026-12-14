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
use crate::schema_init::table_exists;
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

fn setup_gatekeeper_event(db: &WorkDb, product_id: &str, handled: &boss_protocol::Task) -> (String, GatekeeperBinding) {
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

    // 1. User CLI chore.
    let cli_chore = db
        .create_chore_with_creation_provenance(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("User CLI chore")
                .created_via(CREATED_VIA_CLI)
                .build(),
            LAST_STATUS_ACTOR_HUMAN,
            Some("rpc:create_chore"),
            None,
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
        .create_chore_as_actor(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("Mac app chore")
                .created_via(CREATED_VIA_MAC_APP)
                .build(),
            LAST_STATUS_ACTOR_HUMAN,
        )
        .unwrap();
    assert_eq!(
        app_chore.provenance.as_ref().unwrap().creator_kind,
        WorkProvenanceCreatorKind::HumanApp
    );

    let bossctl_chore = db
        .create_chore_as_actor(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("Bossctl chore")
                .created_via(CREATED_VIA_BOSSCTL)
                .build(),
            LAST_STATUS_ACTOR_HUMAN,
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
    assert_eq!(prov.creator_actor, None);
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

    let followup = db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("Address post-merge findings")
                .kind_override(boss_protocol::TaskKind::Followup)
                .created_via(format!("{CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX}{proposal_id}"))
                .maybe_origin_task_short_id(root.short_id)
                .origin_pr_number(4200)
                .build(),
        )
        .unwrap();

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
    let auto_id = next_id("auto");
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "INSERT INTO automations (id, product_id, name, trigger_kind, trigger_config, standing_instruction, created_at, updated_at)
             VALUES (?1, ?2, 'Nightly lint', 'cron', '{}', 'check', ?3, ?3)",
            params![auto_id, product.id, now_string()],
        )
        .unwrap();
    }
    let auto_chore = db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("Fix lint")
                .created_via(CREATED_VIA_ENGINE_AUTO)
                .build(),
        )
        .unwrap();
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET source_automation_id = ?2 WHERE id = ?1",
            params![auto_chore.id, auto_id],
        )
        .unwrap();
    }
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
fn kill_switch_disables_recording_and_projection_and_migration_upgrades_cleanly() {
    let (_dir, db) = open_db();
    let product = create_test_product_named(&db, "KillSwitch");

    // 1. Verify schema upgrade from pre-migration state.
    {
        let conn = db.connect().unwrap();
        conn.execute_batch(
            "DROP TRIGGER IF EXISTS board_changes_work_item_creation_provenance_INSERT;
             DROP TRIGGER IF EXISTS board_changes_work_item_creation_provenance_UPDATE;
             DROP TRIGGER IF EXISTS board_changes_work_item_creation_provenance_DELETE;
             DROP TABLE IF EXISTS work_item_creation_provenance;",
        )
        .unwrap();
        assert!(!table_exists(&conn, "work_item_creation_provenance").unwrap());
        crate::work_provenance::migrate(&conn).unwrap();
        assert!(table_exists(&conn, "work_item_creation_provenance").unwrap());
        let trigger_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'trigger' AND name LIKE 'board_changes_work_item_creation_provenance_%'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(trigger_count, 3);
    }

    // 2. Kill switch OFF: omits provenance and skips side-table writes.
    db.set_work_item_provenance_enabled(false).unwrap();
    assert!(!db.work_item_provenance_enabled().unwrap());
    let off_chore = db
        .create_chore_as_actor(
            CreateChoreInput::builder()
                .product_id(&product.id)
                .name("Created while flag off")
                .created_via(CREATED_VIA_CLI)
                .build(),
            LAST_STATUS_ACTOR_HUMAN,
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
            .create_chore_as_actor(
                CreateChoreInput::builder()
                    .product_id(&product.id)
                    .name(format!("Item {i}"))
                    .created_via(CREATED_VIA_CLI)
                    .build(),
                LAST_STATUS_ACTOR_HUMAN,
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
