//! The same resolve → content RPC sequence sent by a design card click.
use super::*;
use async_trait::async_trait;
use boss_engine_design_docs::{DesignDocsService, GitHubTreeSource};
use boss_github::trees::{BlobFetch, RepoTree, TreeApiError, TreeApiErrorKind};
use boss_protocol::{
    CommentAnchor, CreateCommentInput, CreateProductInput, CreateProjectInput, DesignDocContent, ProjectDesignDocState,
    TaskKind,
};
use boss_rpc_handler_context::test_support::{RecordingSink, make_session_sink};
use boss_work_db_fixtures::WorkDbFixtures;
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};

const REPO: &str = "https://github.com/spinyfin/mono";
const PR: &str = "https://github.com/spinyfin/mono/pull/5366";
const DOC: &str = "tools/boss/docs/designs/engine-as-a-service-networked-engine-api-with-a-remote-coordinator-chat.md";
const REVIEWED: &str = "0720827462db0bccbcd08e85eda443fce60f5921";
const REVISED: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const PR_BRANCH: &str = "design-pr-5366";
const WORKSPACE: &str = "/tmp/design-ws";

type BlobRequest = (String, String, String, String);

#[derive(Default)]
struct Source {
    calls: Mutex<Vec<BlobRequest>>,
    error: Mutex<Option<TreeApiErrorKind>>,
}

#[async_trait]
impl GitHubTreeSource for Source {
    async fn default_branch(&self, _: &str, _: &str) -> Result<String, TreeApiError> {
        panic!("no listing needed")
    }
    async fn head_sha(&self, _: &str, _: &str, _: &str) -> Result<String, TreeApiError> {
        panic!("no listing needed")
    }
    async fn markdown_tree(&self, _: &str, _: &str, _: &str) -> Result<RepoTree, TreeApiError> {
        panic!("no listing needed")
    }
    async fn fetch_blob(
        &self,
        owner: &str,
        repo: &str,
        path: &str,
        git_ref: &str,
        _: Option<&str>,
    ) -> Result<BlobFetch, TreeApiError> {
        self.calls
            .lock()
            .unwrap()
            .push((owner.into(), repo.into(), path.into(), git_ref.into()));
        if let Some(kind) = *self.error.lock().unwrap() {
            return Err(TreeApiError {
                kind,
                message: "fixture GitHub failure".into(),
            });
        }
        let text = match git_ref {
            REVIEWED => format!("# Reviewed design\n{}", "Full design paragraph.\n".repeat(8000)),
            REVISED => "# Revised design".into(),
            PR_BRANCH => "# Post-approval design on the PR branch".into(),
            "HEAD" => "# Merged design on the default branch".into(),
            _ => {
                return Err(TreeApiError {
                    kind: TreeApiErrorKind::NotFound,
                    message: "absent at that ref".into(),
                });
            }
        };
        Ok(BlobFetch::Content {
            text,
            etag: None,
            rate_limit_remaining: None,
        })
    }
}

struct Services {
    docs: Arc<DesignDocsService>,
    registry: Arc<design_docs::RevalidationRegistry>,
    enabled: AtomicBool,
}

#[async_trait]
impl WorkItemResolver for Services {
    async fn resolve_work_item_id(&self, id: &str) -> anyhow::Result<String> {
        Ok(id.into())
    }
    async fn resolve_work_item_id_including_deleted(&self, id: &str) -> anyhow::Result<String> {
        Ok(id.into())
    }
}
#[async_trait]
impl WorkPublisher for Services {
    fn current_work_revision(&self) -> u64 {
        0
    }
    async fn publish_work_invalidation(&self, _: WorkInvalidation) -> u64 {
        panic!("reading must not mutate")
    }
    fn resolve_status_actor(&self, _: Option<i32>) -> &'static str {
        "human"
    }
    async fn resolve_write_basis(self: Arc<Self>, _: Option<i32>, _: &str, _: &str, _: &str) -> String {
        panic!("reading must not mutate")
    }
}
impl CatalogServices for Services {
    fn design_doc_review_revision_enabled(&self) -> bool {
        self.enabled.load(Ordering::SeqCst)
    }
    fn design_docs(&self) -> &Arc<DesignDocsService> {
        &self.docs
    }
    fn design_doc_revalidation(&self) -> &Arc<design_docs::RevalidationRegistry> {
        &self.registry
    }
    fn release_execution(&self, _: String, _: Vec<String>) {
        panic!("reading must not mutate")
    }
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct Fixture {
    _dir: tempfile::TempDir,
    db: Arc<boss_work_db::WorkDb>,
    source: Arc<Source>,
    services: Arc<Services>,
    sink: Arc<RecordingSink>,
    project: String,
    design: String,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::TempDir::new().unwrap();
        let db = Arc::new(boss_work_db_test_support::open_with_cached_schema(dir.path().join("state.db")).unwrap());
        let product = db
            .create_product(
                CreateProductInput::builder()
                    .name("Design reader")
                    .repo_remote_url(REPO)
                    .build(),
            )
            .unwrap();
        let project = db
            .fixture_project(
                CreateProjectInput::builder()
                    .product_id(&product.id)
                    .name("Networked engine")
                    .build(),
            )
            .unwrap();
        let design = db
            .list_tasks(&product.id, Some(&project.id), None, false)
            .unwrap()
            .into_iter()
            .find(|t| t.kind == boss_protocol::TaskKind::Design)
            .unwrap();
        let execution = db
            .create_execution(
                boss_work_db::CreateExecutionInput::builder()
                    .work_item_id(&design.id)
                    .kind(boss_protocol::ExecutionKind::ProjectDesign)
                    .status(boss_protocol::ExecutionStatus::Running)
                    .build(),
            )
            .unwrap();
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE projects SET design_doc_path = ?2, design_doc_branch = 'main', design_doc_repo_remote_url = ?3 WHERE id = ?1",
            (&project.id, DOC, REPO),
        )
        .unwrap();
        conn.execute("UPDATE tasks SET status = 'blocked', blocked_reason = 'awaiting_operator_answer', pr_url = ?2, pr_head_sha = ?3 WHERE id = ?1", (&design.id, PR, REVIEWED)).unwrap();
        conn.execute("INSERT INTO project_plan_proposals(design_task_id, proposal_id, submitted_execution_id, pr_url, pr_head_sha, plan_json, created_at, updated_at, review_status, review_round) VALUES (?1, 'fixture-proposal', ?2, ?3, ?4, '{\"entries\":[]}', 'now', 'now', 'escalated', 3)", (&design.id, &execution.id, PR, REVIEWED)).unwrap();
        drop(conn);
        let source = Arc::new(Source::default());
        let services = Arc::new(Services {
            docs: Arc::new(DesignDocsService::with_source(source.clone())),
            registry: Arc::default(),
            enabled: AtomicBool::new(true),
        });
        Self {
            _dir: dir,
            db,
            source,
            services,
            sink: make_session_sink(),
            project: project.id,
            design: design.id,
        }
    }

    fn context(&self) -> Dispatch {
        Dispatch::builder()
            .services(self.services.clone())
            .work_db(self.db.clone())
            .sink(self.sink.clone())
            .request_id("click")
            .session_id("isolated-reader")
            .build()
    }

    async fn resolve_output(&self) -> boss_protocol::ResolveProjectDesignDocOutput {
        boss_rpc_handler_context::respond(
            self.context(),
            (FrontendRequest::ResolveProjectDesignDoc {
                project_id: self.project.clone(),
            })
            .try_into()
            .unwrap(),
            handle_resolve_project_design_doc,
        )
        .await;
        match self.sink.next().await.unwrap().payload {
            FrontendEvent::ProjectDesignDocResolved { output } => output,
            event => panic!("unexpected {event:?}"),
        }
    }

    async fn resolve(&self) -> boss_protocol::ResolvedDesignDoc {
        match self.resolve_output().await.state {
            ProjectDesignDocState::Resolved {
                resolved,
                workspace_path,
                raw_content_url,
                web_url,
            } => {
                let content_ref = resolved.content_ref().to_owned();
                if resolved.fetch_ref.is_some() {
                    assert!(
                        workspace_path.is_none(),
                        "a pinned review revision must not use a leased workspace"
                    );
                }
                assert!(
                    raw_content_url
                        .as_deref()
                        .is_some_and(|url| url_embeds_ref(url, &content_ref)),
                    "raw URL {raw_content_url:?} must embed {content_ref}"
                );
                assert!(
                    url_embeds_ref(&web_url, &content_ref),
                    "web URL {web_url} must embed {content_ref}"
                );
                resolved
            }
            state => panic!("unexpected {state:?}"),
        }
    }

    async fn click(&self) -> DesignDocContent {
        let resolved = self.resolve().await;
        let git_ref = resolved.content_ref().to_owned();
        design_docs::handle_get_product_design_doc(
            self.context(),
            (FrontendRequest::GetProductDesignDoc {
                repo_remote_url: resolved.repo_remote_url,
                path: resolved.path,
                git_ref,
            })
            .try_into()
            .unwrap(),
        )
        .await;
        match self.sink.next().await.unwrap().payload {
            FrontendEvent::ProductDesignDocContent { content, .. } => content,
            event => panic!("unexpected {event:?}"),
        }
    }

    fn approve_and_point_at_pr_branch(&self) {
        let conn = self.db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'in_review', blocked_reason = NULL WHERE id = ?1",
            [&self.design],
        )
        .unwrap();
        conn.execute(
            "UPDATE project_plan_proposals SET review_status = 'approved' WHERE design_task_id = ?1",
            [&self.design],
        )
        .unwrap();
        conn.execute(
            "UPDATE projects SET design_doc_branch = ?2 WHERE id = ?1",
            (&self.project, PR_BRANCH),
        )
        .unwrap();
    }

    fn lease_workspace(&self) {
        self.db
            .connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET repo_remote_url = ?2, cube_lease_id = 'lease', workspace_path = ?3 WHERE work_item_id = ?1",
                (&self.design, REPO, WORKSPACE),
            )
            .unwrap();
    }

    fn comment_on(&self, resolved: &boss_protocol::ResolvedDesignDoc) -> String {
        format!(
            "pr_doc:{}:{}:{}",
            resolved.repo_remote_url, resolved.branch, resolved.path
        )
    }

    fn seed_revision_comment(&self, artifact_id: &str) {
        let comment = self
            .db
            .create_comment(CreateCommentInput {
                artifact_kind: "pr_doc".to_owned(),
                artifact_id: artifact_id.to_owned(),
                doc_version: "v0".to_owned(),
                anchor: CommentAnchor {
                    exact: "design paragraph".to_owned(),
                    prefix: String::new(),
                    suffix: String::new(),
                },
                body: "please tighten this section".to_owned(),
                author: "user:reviewer@example.com".to_owned(),
                plain_text_projection_version: 1,
            })
            .unwrap();
        self.db.set_comment_intent(&comment.id, "revision", 0.9).unwrap();
    }

    fn assert_revise_owner(&self, resolved: &boss_protocol::ResolvedDesignDoc) {
        let artifact_id = self.comment_on(resolved);
        let owner = self
            .db
            .resolve_doc_owner("pr_doc", &artifact_id)
            .unwrap()
            .expect("resolved artifact must own comments");
        assert_eq!(owner.task_id, self.design);
        assert_eq!(owner.task_kind, TaskKind::Design);
        let banner = self.db.comments_banner_state("pr_doc", &artifact_id).unwrap();
        assert_eq!(banner.doc_kind, Some(TaskKind::Design));
        assert!(banner.revisable);
    }
}

fn url_embeds_ref(url: &str, git_ref: &str) -> bool {
    url.contains(git_ref) || url.contains(&git_ref.replace('/', "%2F"))
}

#[tokio::test]
async fn blocked_card_reads_reviewed_revision_and_switch_off_reproduces_the_404() {
    let f = Fixture::new();
    let before = f.db.project_plan_for_project(&f.project).unwrap();
    f.services.enabled.store(false, Ordering::SeqCst);
    assert!(
        matches!(f.click().await, DesignDocContent::Failed { reason, .. } if reason.contains("not found at that path and ref"))
    );
    f.services.enabled.store(true, Ordering::SeqCst);
    let DesignDocContent::Loaded {
        markdown, stale_reason, ..
    } = f.click().await
    else {
        panic!("reviewed design must load")
    };
    assert!(markdown.starts_with("# Reviewed design"));
    assert!(markdown.len() > 153_432, "the full document must be readable");
    assert!(stale_reason.is_none());
    assert_eq!(
        *f.source.calls.lock().unwrap(),
        vec![
            ("spinyfin".into(), "mono".into(), DOC.into(), "main".into()),
            ("spinyfin".into(), "mono".into(), DOC.into(), REVIEWED.into())
        ]
    );
    assert_eq!(
        f.db.project_plan_for_project(&f.project).unwrap(),
        before,
        "opening cannot approve or change the plan"
    );
    let boss_protocol::WorkItem::Task(task) = f.db.get_work_item(&f.design).unwrap() else {
        panic!()
    };
    assert_eq!(task.status, boss_protocol::TaskStatus::Blocked);
    assert!(
        task.doc_link_state.is_none(),
        "project designs need no per-task pointer"
    );
    assert_eq!(
        f.db.get_project(&f.project).unwrap().design_doc_branch.as_deref(),
        Some("main")
    );
}

#[tokio::test]
async fn new_plan_revision_uses_its_own_body_cache_entry() {
    let f = Fixture::new();
    assert!(matches!(f.click().await, DesignDocContent::Loaded { .. }));
    f.db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_head_sha = ?2 WHERE id = ?1", (&f.design, REVISED))
        .unwrap();
    let resolved = f.resolve().await;
    assert_eq!(resolved.branch, "main");
    assert_eq!(
        resolved.fetch_ref.as_deref(),
        Some(REVIEWED),
        "a push alone must not replace the reviewed plan"
    );
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE project_plan_proposals SET pr_head_sha = ?2 WHERE design_task_id = ?1",
            (&f.design, REVISED),
        )
        .unwrap();
    assert_eq!(f.click().await, DesignDocContent::loaded("# Revised design"));
    assert_eq!(f.source.calls.lock().unwrap().last().unwrap().3, REVISED);
}

#[tokio::test]
async fn confirmed_merge_uses_default_branch_even_if_the_detector_pointer_is_still_old() {
    let f = Fixture::new();
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE projects SET design_doc_branch = 'deleted/pr-branch' WHERE id = ?1",
            [&f.project],
        )
        .unwrap();
    f.db.connect()
        .unwrap()
        .execute(
            "INSERT INTO pr_merge_evidence(root_task_id, canonical_pr_url, observed_at) VALUES (?1, ?2, 'now')",
            (&f.design, PR),
        )
        .unwrap();
    let resolved = f.resolve().await;
    assert_eq!(resolved.branch, "deleted/pr-branch");
    assert_eq!(resolved.fetch_ref.as_deref(), Some("HEAD"));
    assert_eq!(
        f.click().await,
        DesignDocContent::loaded("# Merged design on the default branch")
    );
    assert_eq!(f.source.calls.lock().unwrap().last().unwrap().3, "HEAD");
}

#[tokio::test]
async fn genuine_github_failures_stay_visible_at_the_reviewed_ref() {
    for kind in [TreeApiErrorKind::NotFound, TreeApiErrorKind::Unreachable] {
        let f = Fixture::new();
        *f.source.error.lock().unwrap() = Some(kind);
        assert!(matches!(f.click().await, DesignDocContent::Failed { .. }));
        assert!(f.source.calls.lock().unwrap().iter().all(|call| call.3 == REVIEWED));
    }
}

#[tokio::test]
async fn another_repository_or_rebound_pr_cannot_inherit_the_plan_sha() {
    let f = Fixture::new();
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE projects SET design_doc_repo_remote_url = 'https://github.com/spinyfin/other' WHERE id = ?1",
            [&f.project],
        )
        .unwrap();
    let other = f.resolve().await;
    assert_eq!(other.branch, "main");
    assert!(other.fetch_ref.is_none());
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE projects SET design_doc_repo_remote_url = NULL WHERE id = ?1",
            [&f.project],
        )
        .unwrap();
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = 'https://github.com/spinyfin/mono/pull/7' WHERE id = ?1",
            [&f.design],
        )
        .unwrap();
    let rebound = f.resolve().await;
    assert_eq!(rebound.branch, "main");
    assert!(rebound.fetch_ref.is_none());
}

#[tokio::test]
async fn missing_review_revision_is_reported_instead_of_fetching_main() {
    let f = Fixture::new();
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE project_plan_proposals SET pr_head_sha = NULL WHERE design_task_id = ?1",
            [&f.design],
        )
        .unwrap();
    boss_rpc_handler_context::respond(
        f.context(),
        (FrontendRequest::ResolveProjectDesignDoc {
            project_id: f.project.clone(),
        })
        .try_into()
        .unwrap(),
        handle_resolve_project_design_doc,
    )
    .await;
    assert!(
        matches!(f.sink.next().await.unwrap().payload, FrontendEvent::WorkError { message } if message.contains("no reviewed GitHub revision"))
    );
    assert!(f.source.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn same_card_follows_approval_later_pr_push_merge_and_revise_ownership() {
    let f = Fixture::new();
    f.lease_workspace();
    let blocked = f.resolve().await;
    assert_eq!(blocked.repo_remote_url, REPO);
    assert_eq!(blocked.path, DOC);
    assert_eq!(blocked.branch, "main");
    assert_eq!(blocked.fetch_ref.as_deref(), Some(REVIEWED));
    f.seed_revision_comment(&f.comment_on(&blocked));
    f.assert_revise_owner(&blocked);
    assert!(
        matches!(f.click().await, DesignDocContent::Loaded { ref markdown, .. } if markdown.starts_with("# Reviewed design"))
    );
    assert_eq!(f.source.calls.lock().unwrap().last().unwrap().3, REVIEWED);

    f.approve_and_point_at_pr_branch();
    let in_review = f.resolve_output().await;
    let ProjectDesignDocState::Resolved {
        resolved,
        workspace_path,
        ..
    } = in_review.state
    else {
        panic!("ordinary Review must stay resolved");
    };
    assert_eq!(resolved.branch, PR_BRANCH);
    assert!(resolved.fetch_ref.is_none(), "approval must unpin the reviewed SHA");
    assert_eq!(workspace_path.as_deref(), Some(WORKSPACE));
    f.seed_revision_comment(&f.comment_on(&resolved));
    f.assert_revise_owner(&resolved);
    assert_eq!(
        f.click().await,
        DesignDocContent::loaded("# Post-approval design on the PR branch")
    );
    assert_eq!(f.source.calls.lock().unwrap().last().unwrap().3, PR_BRANCH);

    f.db.connect()
        .unwrap()
        .execute(
            "INSERT INTO pr_merge_evidence(root_task_id, canonical_pr_url, observed_at) VALUES (?1, ?2, 'now')",
            (&f.design, PR),
        )
        .unwrap();
    let merged = f.resolve().await;
    assert_eq!(merged.branch, PR_BRANCH);
    assert_eq!(merged.fetch_ref.as_deref(), Some("HEAD"));
    assert_eq!(
        f.click().await,
        DesignDocContent::loaded("# Merged design on the default branch")
    );
    assert_eq!(f.source.calls.lock().unwrap().last().unwrap().3, "HEAD");
}

#[tokio::test]
async fn comments_from_the_blocked_window_stay_on_the_stored_branch_key() {
    let f = Fixture::new();
    let blocked = f.resolve().await;
    assert_eq!(blocked.branch, "main");
    let blocked_key = f.comment_on(&blocked);
    f.seed_revision_comment(&blocked_key);
    assert_eq!(f.db.list_comments("pr_doc", &blocked_key, false).unwrap().len(), 1);

    f.approve_and_point_at_pr_branch();
    let in_review = f.resolve().await;
    assert_eq!(in_review.branch, PR_BRANCH);
    assert!(in_review.fetch_ref.is_none());
    let in_review_key = f.comment_on(&in_review);
    assert_ne!(
        blocked_key, in_review_key,
        "moving the stored pointer must change the pr_doc comment artifact"
    );
    assert_eq!(
        f.db.list_comments("pr_doc", &blocked_key, false).unwrap().len(),
        1,
        "comments authored while the pointer named main stay on that key"
    );
    assert!(
        f.db.list_comments("pr_doc", &in_review_key, false).unwrap().is_empty(),
        "the in-review view keys a different artifact and does not inherit blocked-window comments"
    );

    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE projects SET design_doc_branch = 'main' WHERE id = ?1",
            [&f.project],
        )
        .unwrap();
    f.db.connect()
        .unwrap()
        .execute(
            "INSERT INTO pr_merge_evidence(root_task_id, canonical_pr_url, observed_at) VALUES (?1, ?2, 'now')",
            (&f.design, PR),
        )
        .unwrap();
    let merged = f.resolve().await;
    assert_eq!(merged.branch, "main");
    assert_eq!(merged.fetch_ref.as_deref(), Some("HEAD"));
    assert_eq!(f.comment_on(&merged), blocked_key);
    assert_eq!(
        f.db.list_comments("pr_doc", &f.comment_on(&merged), false)
            .unwrap()
            .len(),
        1,
        "after the pointer returns to main the blocked-window comments are visible again"
    );
}

#[tokio::test]
async fn done_without_merge_evidence_uses_default_branch_head() {
    let f = Fixture::new();
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'done', blocked_reason = NULL WHERE id = ?1",
            [&f.design],
        )
        .unwrap();
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE project_plan_proposals SET review_status = 'approved' WHERE design_task_id = ?1",
            [&f.design],
        )
        .unwrap();
    let resolved = f.resolve().await;
    assert_eq!(resolved.branch, "main");
    assert_eq!(resolved.fetch_ref.as_deref(), Some("HEAD"));
    assert_eq!(
        f.click().await,
        DesignDocContent::loaded("# Merged design on the default branch")
    );
}

#[tokio::test]
async fn missing_sha_after_approval_falls_back_to_the_stored_pointer() {
    let f = Fixture::new();
    f.approve_and_point_at_pr_branch();
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE project_plan_proposals SET pr_head_sha = NULL WHERE design_task_id = ?1",
            [&f.design],
        )
        .unwrap();
    let resolved = f.resolve().await;
    assert_eq!(resolved.branch, PR_BRANCH);
    assert!(resolved.fetch_ref.is_none());
    assert_eq!(
        f.click().await,
        DesignDocContent::loaded("# Post-approval design on the PR branch")
    );
}

#[tokio::test]
async fn planless_ordinary_design_uses_the_stored_pointer() {
    let f = Fixture::new();
    f.approve_and_point_at_pr_branch();
    f.lease_workspace();
    f.db.connect()
        .unwrap()
        .execute(
            "DELETE FROM project_plan_proposals WHERE design_task_id = ?1",
            [&f.design],
        )
        .unwrap();
    let output = f.resolve_output().await;
    let ProjectDesignDocState::Resolved {
        resolved,
        workspace_path,
        ..
    } = output.state
    else {
        panic!("plan-less ordinary design must stay resolved");
    };
    assert_eq!(resolved.branch, PR_BRANCH);
    assert!(resolved.fetch_ref.is_none());
    assert_eq!(workspace_path.as_deref(), Some(WORKSPACE));
    f.seed_revision_comment(&f.comment_on(&resolved));
    f.assert_revise_owner(&resolved);
    assert_eq!(
        f.click().await,
        DesignDocContent::loaded("# Post-approval design on the PR branch")
    );
}

#[tokio::test]
async fn ordinary_github_path_keeps_workspace_path_for_cli() {
    let f = Fixture::new();
    f.approve_and_point_at_pr_branch();
    f.lease_workspace();
    let output = f.resolve_output().await;
    match output.state {
        ProjectDesignDocState::Resolved {
            workspace_path,
            resolved,
            ..
        } => {
            assert!(resolved.fetch_ref.is_none());
            assert_eq!(workspace_path.as_deref(), Some(WORKSPACE));
        }
        state => panic!("unexpected {state:?}"),
    }
    f.services.enabled.store(false, Ordering::SeqCst);
    let without_flag = f.resolve_output().await;
    match without_flag.state {
        ProjectDesignDocState::Resolved { workspace_path, .. } => {
            assert_eq!(workspace_path.as_deref(), Some(WORKSPACE));
        }
        state => panic!("unexpected {state:?}"),
    }
}
