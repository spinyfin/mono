//! The same resolve → content RPC sequence sent by a design card click.
use super::*;
use async_trait::async_trait;
use boss_engine_design_docs::{DesignDocsService, GitHubTreeSource};
use boss_github::trees::{BlobFetch, RepoTree, TreeApiError, TreeApiErrorKind};
use boss_protocol::{CreateProductInput, CreateProjectInput, DesignDocContent, ProjectDesignDocState};
use boss_rpc_handler_context::test_support::{RecordingSink, make_session_sink};
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};

const REPO: &str = "https://github.com/spinyfin/mono";
const PR: &str = "https://github.com/spinyfin/mono/pull/5366";
const DOC: &str = "tools/boss/docs/designs/engine-as-a-service-networked-engine-api-with-a-remote-coordinator-chat.md";
const REVIEWED: &str = "0720827462db0bccbcd08e85eda443fce60f5921";
const REVISED: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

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
            "HEAD" => "# Merged design on the default branch".into(),
            _ => {
                return Err(TreeApiError {
                    kind: TreeApiErrorKind::NotFound,
                    message: "absent at main".into(),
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
        let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("state.db")).unwrap());
        let product = db
            .create_product(
                CreateProductInput::builder()
                    .name("Design reader")
                    .repo_remote_url(REPO)
                    .build(),
            )
            .unwrap();
        let project = db
            .create_project(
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
            "UPDATE projects SET design_doc_path = ?2, design_doc_branch = 'main' WHERE id = ?1",
            (&project.id, DOC),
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

    async fn resolve(&self) -> boss_protocol::ResolvedDesignDoc {
        handle_resolve_project_design_doc(
            self.context(),
            FrontendRequest::ResolveProjectDesignDoc {
                project_id: self.project.clone(),
            },
        )
        .await;
        match self.sink.next().await.unwrap().payload {
            FrontendEvent::ProjectDesignDocResolved { output } => match output.state {
                ProjectDesignDocState::Resolved {
                    resolved,
                    workspace_path,
                    raw_content_url,
                    web_url,
                } => {
                    assert!(workspace_path.is_none());
                    assert!(raw_content_url.unwrap().contains(&resolved.branch));
                    assert!(web_url.contains(&resolved.branch));
                    resolved
                }
                state => panic!("unexpected {state:?}"),
            },
            event => panic!("unexpected {event:?}"),
        }
    }

    async fn click(&self) -> DesignDocContent {
        let resolved = self.resolve().await;
        design_docs::handle_get_product_design_doc(
            self.context(),
            FrontendRequest::GetProductDesignDoc {
                repo_remote_url: resolved.repo_remote_url,
                path: resolved.path,
                git_ref: resolved.branch,
            },
        )
        .await;
        match self.sink.next().await.unwrap().payload {
            FrontendEvent::ProductDesignDocContent { content, .. } => content,
            event => panic!("unexpected {event:?}"),
        }
    }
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
    assert_eq!(
        f.resolve().await.branch,
        REVIEWED,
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
    assert_eq!(f.resolve().await.branch, "main");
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
    assert_eq!(f.resolve().await.branch, "main");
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
    handle_resolve_project_design_doc(
        f.context(),
        FrontendRequest::ResolveProjectDesignDoc {
            project_id: f.project.clone(),
        },
    )
    .await;
    assert!(
        matches!(f.sink.next().await.unwrap().payload, FrontendEvent::WorkError { message } if message.contains("no reviewed GitHub revision"))
    );
    assert!(f.source.calls.lock().unwrap().is_empty());
}
