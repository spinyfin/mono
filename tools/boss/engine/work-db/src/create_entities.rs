use super::*;

/// Insert a project (and, unless `no_design_task`, its auto-minted design
/// seed task) inside a caller-supplied transaction. Factored out of
/// [`WorkDb::create_project`] so idea graduation can create the
/// project in the SAME transaction that flips the source idea to
/// `graduated` — an all-or-nothing commit, mirroring how
/// [`insert_chore_in_tx`] / [`insert_task_in_tx`] let attention-group
/// actioning commit its produced row alongside the group update.
///
/// `design_task_description` seeds the auto-minted design task's
/// `description` column (normally `''`; idea graduation passes the idea's
/// markdown body there instead).
///
/// `actor` / `provenance` stamp the seed design task's flag ledger. Socket
/// creates pass the resolved caller and an `rpc:` basis; engine-internal
/// callers (including schema backfill) pass `'engine'` and `None`.
pub(crate) fn create_project_in_tx(
    conn: &Connection,
    input: CreateProjectInput,
    design_task_description: &str,
    actor: &str,
    provenance: Option<&str>,
    trigger: impl Into<RowTrigger>,
) -> Result<Project> {
    ensure_product_exists(conn, &input.product_id)?;

    let id = next_id("proj");
    let now = now_string();
    let slug = unique_project_slug(conn, &input.product_id, &slugify(&input.name))?;
    let description = input.description.as_deref().unwrap_or("");
    let goal = input.goal.as_deref().unwrap_or("");
    let short_id = allocate_short_id(conn, &input.product_id)?;

    conn.execute(
        "INSERT INTO projects (id, product_id, name, slug, description, goal, status, priority, created_at, updated_at, short_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'planned', 'medium', ?7, ?7, ?8)",
        params![id, input.product_id, input.name, slug, description, goal, now, short_id],
    )?;

    crate::creation_triggers::record_in_tx(conn, &id, trigger.into().recorded(), &now)?;

    // Auto-create the project's design task unless the caller opted out
    // with `no_design_task`. For design-shaped projects the task sorts
    // first (ordinal = 0) so the dispatcher picks it up before the
    // project's own tasks (ordinal ≥ 1). Non-design-shaped projects
    // (postmortems, checklists, etc.) pass `no_design_task = true` and
    // land here with zero tasks.
    if !input.no_design_task {
        insert_design_task_for_project_in_tx(conn, &id, &input, design_task_description, actor, provenance)?;
    }

    query_project(conn, &id)?.with_context(|| format!("missing project after insert: {id}"))
}

#[work_db_boundary::instrument]
impl WorkDb {
    pub fn open(path: PathBuf) -> Result<Self> {
        if path == Path::new(":memory:") {
            return Self::open_in_memory();
        }

        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create work db directory {}", parent.display()))?;
        }

        Self::open_and_migrate(path)
    }

    /// Startup proper: open the writer connection, then bring the schema up
    /// to date. [`Self::open`] is this for every database file in a
    /// production build.
    pub(crate) fn open_and_migrate(path: PathBuf) -> Result<Self> {
        // Timed in two halves so "opening the connection" (file open, WAL
        // recovery, PRAGMAs) is separable from "bringing the schema up to
        // date" (`init`) in the startup ledger — the two have different
        // fixes when slow.
        let started = std::time::Instant::now();
        tracing::info!(path = %path.display(), "work db: opening");
        let db = Self::open_writer(path)?;
        let connect_elapsed = started.elapsed();
        let init_started = std::time::Instant::now();
        db.init()?;
        tracing::info!(
            path = %db.path.display(),
            connect_ms = connect_elapsed.as_millis() as u64,
            init_ms = init_started.elapsed().as_millis() as u64,
            total_ms = started.elapsed().as_millis() as u64,
            "work db: open complete",
        );
        Ok(db)
    }

    /// The writer handle startup uses, with no schema work done through it.
    pub(crate) fn open_writer(path: PathBuf) -> Result<Self> {
        let conn = Self::open_raw_connection(&path, None)?;
        Ok(Self {
            ingress_writer: Default::default(),
            pr_state_checker: Arc::new(GhPrStateChecker),
            review_pool_size: boss_engine_storage_values::pool_policy::DEFAULT_REVIEW_POOL_SIZE,
            design_plan_completion_gate: true,
            path,
            memory: None,
            conn: Arc::new(Mutex::new(conn)),
            boothby_action: Arc::default(),
            engine_rebase_holds: Arc::default(),
            event_bus: Arc::new(EventBus::new()),
            dispatch_events: super::default_dispatch_events(),
            persona_metrics: personas::new_metrics_registry(),
            engine_build_identity: None,
            token_generator: super::default_token_generator(),
            usage_generation: Default::default(),
        })
    }

    /// Create a per-call named shared-cache in-memory database. Each call
    /// gets a unique name so parallel tests never share state. The one
    /// connection opened here (held in `WorkDb::conn`) keeps the shared-cache
    /// database alive until the `WorkDb` (and every clone of it) is dropped.
    pub fn open_in_memory() -> Result<Self> {
        let db = Self::empty_in_memory()?;
        db.init()?;
        Ok(db)
    }

    /// Keep connection setup identical for cold startup and copied test schemas.
    pub(crate) fn empty_in_memory() -> Result<Self> {
        let id = NEXT_MEM_DB_ID.fetch_add(1, Ordering::Relaxed);
        let uri = format!("file:boss_mem_{id}?mode=memory&cache=shared");
        let anchor = InMemoryAnchor { uri };
        let conn = Self::open_raw_connection(&PathBuf::from(":memory:"), Some(&anchor))?;
        Ok(Self {
            ingress_writer: Default::default(),
            pr_state_checker: Arc::new(GhPrStateChecker),
            review_pool_size: boss_engine_storage_values::pool_policy::DEFAULT_REVIEW_POOL_SIZE,
            design_plan_completion_gate: true,
            path: PathBuf::from(":memory:"),
            memory: Some(anchor),
            conn: Arc::new(Mutex::new(conn)),
            boothby_action: Arc::default(),
            engine_rebase_holds: Arc::default(),
            event_bus: Arc::new(EventBus::new()),
            dispatch_events: super::default_dispatch_events(),
            persona_metrics: personas::new_metrics_registry(),
            engine_build_identity: None,
            token_generator: super::default_token_generator(),
            usage_generation: Default::default(),
        })
    }

    /// Use the same lifecycle oracle for explicit dispatch and review admission.
    pub fn with_pr_state_checker(mut self, checker: Arc<dyn PrStateChecker>) -> Self {
        self.pr_state_checker = checker;
        self
    }

    /// Admit recovered and explicitly restored reviews against the configured
    /// review pool size instead of the compile-time default.
    pub fn with_review_pool_size(mut self, review_pool_size: usize) -> Self {
        self.review_pool_size = review_pool_size;
        self
    }

    /// Replace this handle's event bus with `bus`, so every clone shares
    /// the same instance a subscriber elsewhere (e.g. `ServerState`)
    /// attaches to. Chainable — call right after [`Self::open`] /
    /// [`Self::open_in_memory`].
    pub fn with_event_bus(mut self, bus: Arc<EventBus>) -> Self {
        self.event_bus = bus;
        self
    }

    /// Replace this handle's dispatch-event sink with `sink`. Chainable after
    /// [`Self::open`]. Decision-terminal provenance is written here after
    /// commit; the default is a no-op.
    pub fn with_dispatch_events(mut self, sink: Arc<dyn boss_dispatch_events::DispatchEventSink>) -> Self {
        self.dispatch_events = sink;
        self
    }

    /// Replace the token generator used for coordinator handoff write ids and
    /// tmux spawn authorizations. Chainable after [`Self::open`].
    pub fn with_token_generator(mut self, generator: Arc<dyn Fn() -> String + Send + Sync>) -> Self {
        self.token_generator = generator;
        self
    }

    /// The event bus this `WorkDb` publishes state-transition events onto.
    pub fn event_bus(&self) -> &Arc<EventBus> {
        &self.event_bus
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn is_in_memory(&self) -> bool {
        self.memory.is_some()
    }

    /// Find the id of the first product whose `repo_remote_url` matches the
    /// given canonical URL. Returns `None` when no product matches.
    /// Used by the Phase-4 magic-wand PR-backed dispatch to resolve the
    /// product for the spawned chore.
    pub fn find_product_id_by_repo_remote_url(&self, url: &str) -> Result<Option<String>> {
        let conn = self.connect()?;
        find_product_by_repo_remote_url(&conn, url)
    }

    pub fn list_products(&self) -> Result<Vec<Product>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT id, name, slug, description, repo_remote_url, status, created_at, updated_at, default_model, dispatch_preamble, external_tracker_kind, external_tracker_config, design_repo, docs_repo, worker_branch_prefix, editorial_rules, default_driver, merge_mechanism, design_guidance, last_status_actor, status_basis
             FROM products
             ORDER BY name COLLATE NOCASE ASC",
        )?;
        let rows = stmt.query_map([], map_product)?;
        collect_rows(rows)
    }

    pub fn create_product(&self, input: CreateProductInput) -> Result<Product> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;

        let id = next_id("prod");
        let now = now_string();
        let slug = unique_product_slug(&tx, &slugify(&input.name))?;
        let description = input.description.unwrap_or_default();
        let repo_remote_url = canonicalize_repo_remote_url(input.repo_remote_url);
        let design_repo = canonicalize_repo_remote_url(input.design_repo);
        let docs_repo = canonicalize_repo_remote_url(input.docs_repo);
        let worker_branch_prefix = canonicalize_worker_branch_prefix(input.worker_branch_prefix);
        // Reject an invalid merge_mechanism at the single write path rather
        // than letting it persist silently and only explode later at every
        // MergeMechanism::parse call site.
        boss_engine_storage_values::merge_mechanism::MergeMechanism::parse(input.merge_mechanism.as_deref())?;

        tx.execute(
            "INSERT INTO products (id, name, slug, description, repo_remote_url, status, created_at, updated_at, default_model, design_repo, docs_repo, worker_branch_prefix, merge_mechanism)
             VALUES (?1, ?2, ?3, ?4, ?5, 'active', ?6, ?6, NULL, ?7, ?8, ?9, ?10)",
            params![
                id,
                input.name,
                slug,
                description,
                repo_remote_url,
                now,
                design_repo,
                docs_repo,
                worker_branch_prefix,
                input.merge_mechanism
            ],
        )?;

        let product = query_product(&tx, &id)?.with_context(|| format!("missing product after insert: {id}"))?;
        tx.commit()?;
        Ok(product)
    }

    pub fn list_projects(&self, product_id: &str, dep_filter: Option<&DependencyFilter>) -> Result<Vec<Project>> {
        let conn = self.connect()?;
        ensure_product_exists(&conn, product_id)?;

        let mut stmt = conn.prepare(
            "SELECT id, product_id, name, slug, description, goal, status, priority, created_at, updated_at, last_status_actor,
                    design_doc_repo_remote_url, design_doc_branch, design_doc_path, short_id, status_basis, parked_at, parked_by, parked_reason, parked_via
             FROM projects
             WHERE product_id = ?1
             ORDER BY created_at ASC, name COLLATE NOCASE ASC",
        )?;
        let rows = stmt.query_map([product_id], map_project)?;
        let mut projects: Vec<Project> = collect_rows(rows)?;
        if let Some(filter) = dep_filter {
            apply_dep_filter(
                &conn,
                filter,
                |project: &Project| project.id.as_str(),
                |project: &Project| project.status.as_str(),
                &mut projects,
            )?;
        }
        Ok(projects)
    }

    /// Test-fixture create, which records no trigger. Production code names one
    /// through [`Self::create_project_as_actor_with_provenance`].
    #[cfg(any(test, feature = "test-support"))]
    pub fn create_project(&self, input: CreateProjectInput) -> Result<Project> {
        self.create_project_as_actor_with_provenance(
            input,
            boss_protocol::LAST_STATUS_ACTOR_ENGINE,
            None,
            RowTrigger::fixture(),
        )
    }

    /// Create a project with the resolved caller, so a `--no-autostart` seed
    /// design task records who staged it. `trigger` is what caused the project.
    pub fn create_project_as_actor_with_provenance(
        &self,
        input: CreateProjectInput,
        actor: &str,
        provenance: Option<&str>,
        trigger: impl Into<RowTrigger>,
    ) -> Result<Project> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let project = create_project_in_tx(&tx, input, "", actor, provenance, trigger)?;
        tx.commit()?;
        Ok(project)
    }

    /// Test-fixture create as the `'engine'` actor, which records no trigger.
    /// Production code uses [`Self::create_task_for_trigger`].
    #[cfg(any(test, feature = "test-support"))]
    pub fn create_task(&self, input: CreateTaskInput) -> Result<Task> {
        self.create_task_as_actor(input, boss_protocol::LAST_STATUS_ACTOR_ENGINE)
    }

    /// Like [`Self::create_task`] with the resolved caller tier; only
    /// `'human'` may create the row at `critical`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn create_task_as_actor(&self, input: CreateTaskInput, actor: &str) -> Result<Task> {
        self.create_task_with_creation_provenance(input, actor, None, None, RowTrigger::fixture())
    }

    /// Engine-internal create (sweeps, follow-up minting): resolves to the
    /// `'engine'` actor, so a `critical` priority is refused — see
    /// [`super::critical_priority`].
    pub fn create_task_for_trigger(&self, input: CreateTaskInput, trigger: impl Into<RowTrigger>) -> Result<Task> {
        self.create_task_with_creation_provenance(input, boss_protocol::LAST_STATUS_ACTOR_ENGINE, None, None, trigger)
    }

    /// Create a task with the caller tier, socket identity and structured
    /// creation-time provenance (for example coordinator session context).
    pub fn create_task_with_creation_provenance(
        &self,
        input: CreateTaskInput,
        actor: &str,
        provenance: Option<&str>,
        creation_provenance: Option<&crate::work_provenance::CreationProvenance>,
        trigger: impl Into<RowTrigger>,
    ) -> Result<Task> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let task =
            insert_task_in_tx_with_creation_provenance(&tx, input, actor, provenance, creation_provenance, trigger)?;
        tx.commit()?;
        Ok(task)
    }

    /// Test-fixture create, which records no trigger — see [`Self::create_task`].
    #[cfg(any(test, feature = "test-support"))]
    pub fn create_chore(&self, input: CreateChoreInput) -> Result<Task> {
        self.create_chore_as_actor(input, boss_protocol::LAST_STATUS_ACTOR_ENGINE)
    }

    /// Resolve or create a flag cleanup atomically, regardless of its chosen
    /// permanent value or subsequent title edits. The source marker survives
    /// restarts and serializes concurrent confirmations from different clients.
    pub fn flag_cleanup_task(
        &self,
        product_id: &str,
        flag: &str,
        input: Option<CreateChoreInput>,
    ) -> Result<Option<Task>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let source = format!("{}{flag}", boss_protocol::CREATED_VIA_FLAG_CLEANUP_PREFIX);
        let existing: Option<String> = tx
            .query_row(
                "SELECT id FROM tasks WHERE product_id = ?1 AND created_via = ?2
             AND status NOT IN ('done', 'archived') AND deleted_at IS NULL
             ORDER BY created_at, id LIMIT 1",
                params![product_id, source],
                |row| row.get(0),
            )
            .optional()?;
        let task = if let Some(id) = existing {
            query_task(&tx, &id)?
        } else if let Some(mut input) = input {
            anyhow::ensure!(input.product_id == product_id, "cleanup product mismatch");
            input.created_via = Some(source);
            Some(insert_chore_in_tx_as_actor(
                &tx,
                input,
                boss_protocol::LAST_STATUS_ACTOR_HUMAN,
                boss_protocol::CreationTrigger::FlagCleanup { flag: flag.to_owned() },
            )?)
        } else {
            None
        };
        tx.commit()?;
        Ok(task)
    }

    /// Like [`Self::create_chore`] with the resolved caller tier; only
    /// `'human'` may create the row at `critical`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn create_chore_as_actor(&self, input: CreateChoreInput, actor: &str) -> Result<Task> {
        self.create_chore_with_creation_provenance(input, actor, None, None, RowTrigger::fixture())
    }

    /// Create a chore with the caller tier, socket identity and structured
    /// creation-time provenance (for example coordinator session context).
    pub fn create_chore_with_creation_provenance(
        &self,
        input: CreateChoreInput,
        actor: &str,
        provenance: Option<&str>,
        creation_provenance: Option<&crate::work_provenance::CreationProvenance>,
        trigger: impl Into<RowTrigger>,
    ) -> Result<Task> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let chore =
            insert_chore_in_tx_with_creation_provenance(&tx, input, actor, provenance, creation_provenance, trigger)?;
        tx.commit()?;
        Ok(chore)
    }

    /// Create an investigation with the caller tier, socket identity and
    /// structured creation-time provenance (for example coordinator session
    /// context).
    pub fn create_investigation_with_creation_provenance(
        &self,
        input: boss_protocol::CreateInvestigationInput,
        actor: &str,
        provenance: Option<&str>,
        creation_provenance: Option<&crate::work_provenance::CreationProvenance>,
        trigger: impl Into<RowTrigger>,
    ) -> Result<Task> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let task = insert_investigation_in_tx_with_creation_provenance(
            &tx,
            input,
            actor,
            provenance,
            creation_provenance,
            trigger,
        )?;
        tx.commit()?;
        Ok(task)
    }

    /// Create a `kind = 'revision'` task bound to an existing parent task.
    /// Runs the create-time gate (`assert_parent_revisable`) to confirm the
    /// chain root's PR is open and unmerged before inserting.
    ///
    /// `pr_checker` supplies the live PR state for chains where the cached
    /// DB state alone cannot distinguish open from closed-unmerged. Pass
    /// `&GhPrStateChecker` in production; pass `&FakePrStateChecker` in tests.
    ///
    /// This form is a test fixture that records no trigger; production code uses
    /// [`Self::create_revision_for_trigger`].
    #[cfg(any(test, feature = "test-support"))]
    pub fn create_revision(&self, input: CreateRevisionInput, pr_checker: &dyn PrStateChecker) -> Result<Task> {
        self.create_revision_as_actor(input, pr_checker, boss_protocol::LAST_STATUS_ACTOR_ENGINE)
    }

    /// Create a revision for an engine flow that names what caused it, as the
    /// `'engine'` actor.
    pub fn create_revision_for_trigger(
        &self,
        input: CreateRevisionInput,
        pr_checker: &dyn PrStateChecker,
        trigger: impl Into<RowTrigger>,
    ) -> Result<Task> {
        self.create_revision_with_creation_provenance(
            input,
            pr_checker,
            boss_protocol::LAST_STATUS_ACTOR_ENGINE,
            None,
            None,
            trigger,
        )
    }

    /// Like [`Self::create_revision`] with the resolved caller tier recorded in the
    /// ledger insert row instead of `engine`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn create_revision_as_actor(
        &self,
        input: CreateRevisionInput,
        pr_checker: &dyn PrStateChecker,
        actor: &str,
    ) -> Result<Task> {
        self.create_revision_with_creation_provenance(input, pr_checker, actor, None, None, RowTrigger::fixture())
    }

    /// Create a revision with the caller tier, socket identity and structured
    /// creation-time provenance (for example coordinator session context).
    pub fn create_revision_with_creation_provenance(
        &self,
        input: CreateRevisionInput,
        pr_checker: &dyn PrStateChecker,
        actor: &str,
        provenance: Option<&str>,
        creation_provenance: Option<&crate::work_provenance::CreationProvenance>,
        trigger: impl Into<RowTrigger>,
    ) -> Result<Task> {
        let options = crate::revision_helpers::RevisionInsertOptions {
            actor,
            provenance,
            creation_provenance,
            hold_merge_intent_for_review_fix: false,
            post_cap_release_max_cycles: None,
            trigger: trigger.into(),
        };
        self.create_revision_inner(input, pr_checker, options)
    }

    /// Create an automatic pre-merge PR review-finding revision, optionally
    /// holding an active human merge request (`hold_merge_intent = true`) for
    /// post-fix significance review when the kill-switch flag is enabled.
    pub fn create_review_finding_revision(
        &self,
        input: CreateRevisionInput,
        pr_checker: &dyn PrStateChecker,
        hold_merge_intent: bool,
    ) -> Result<Task> {
        self.create_review_finding_revision_with_max_cycles(input, pr_checker, hold_merge_intent, None)
    }

    /// Also release an exhausted post-cap hold in the revision insert transaction.
    pub(crate) fn create_review_finding_revision_with_max_cycles(
        &self,
        input: CreateRevisionInput,
        pr_checker: &dyn PrStateChecker,
        hold_merge_intent: bool,
        post_cap_release_max_cycles: Option<usize>,
    ) -> Result<Task> {
        let trigger = {
            let conn = self.connect()?;
            let root = crate::chain_helpers::chain_root(&conn, &input.parent_task_id)?;
            let created_via = input.created_via.as_deref().unwrap_or_default();
            crate::review_findings_followup::review_findings_trigger(&conn, created_via, &root)?
        };
        let options = crate::revision_helpers::RevisionInsertOptions {
            actor: boss_protocol::LAST_STATUS_ACTOR_ENGINE,
            provenance: None,
            creation_provenance: None,
            hold_merge_intent_for_review_fix: hold_merge_intent,
            post_cap_release_max_cycles,
            trigger: trigger.into(),
        };
        self.create_revision_inner(input, pr_checker, options)
    }

    fn create_revision_inner(
        &self,
        input: CreateRevisionInput,
        pr_checker: &dyn PrStateChecker,
        options: crate::revision_helpers::RevisionInsertOptions<'_>,
    ) -> Result<Task> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut pending = PendingEvents::new();
        let task = crate::revision_helpers::assert_parent_revisable_and_insert_inner(
            &mut pending,
            &tx,
            input,
            pr_checker,
            options,
        )?;
        commit_and_publish(tx, pending, self.event_bus())?;
        // Best-effort: the revision exists whether or not this is logged.
        if let Err(err) = crate::merge_intent::trace_kept_through_fix_revision(&conn, &task) {
            tracing::warn!(revision_task_id = %task.id, ?err, "merge intent: could not trace a kept request");
        }
        Ok(task)
    }

    /// Create a chore and immediately bind it to an upstream tracker reference
    /// in a single SQLite transaction.
    ///
    /// The external-tracker importer must use this method instead of a
    /// separate `create_chore` + `set_external_ref` pair. The two-step
    /// approach leaves a window where an engine crash produces a chore with
    /// `external_ref_canonical_id = NULL`; on the next reconcile tick the
    /// orphaned chore is invisible to `find_by_external_ref`, the reconciler
    /// re-imports the upstream item as a duplicate, and the original chore
    /// never participates in reverse-close or forward-transition flows.
    ///
    /// Also bumps `external_ref_synced_at` within the same transaction so the
    /// row is fully ready for the reconciler immediately after commit.
    ///
    /// `upstream_title` and `upstream_body` are the raw upstream issue title
    /// and body (not the formatted description). SHA-256 checksums of both the
    /// upstream content and the initial boss name/description are stored as
    /// the Behavior 8 drift-detection baseline.
    pub fn import_chore_with_external_ref(
        &self,
        input: CreateChoreInput,
        kind: &str,
        canonical_id: &str,
        raw: &serde_json::Value,
        upstream_title: &str,
        upstream_body: &str,
    ) -> Result<Task> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let trigger = boss_protocol::CreationTrigger::ExternalTrackerImport {
            tracker_kind: kind.to_owned(),
            canonical_id: canonical_id.to_owned(),
            url: raw
                .get("url")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
                .or_else(|| {
                    let url = crate::mappers::derive_external_ref_web_url(kind, canonical_id);
                    (!url.is_empty()).then_some(url)
                }),
        };
        let chore = insert_chore_in_tx(&tx, input, trigger)?;
        let upstream_checksum = content_checksum(upstream_title, upstream_body);
        let boss_checksum = content_checksum(&chore.name, &chore.description);
        let raw_json = serde_json::to_string(raw)
            .with_context(|| format!("failed to serialise external_ref raw for {}", chore.id))?;
        let now = now_string();
        tx.execute(
            "UPDATE tasks
             SET external_ref_kind                  = ?2,
                 external_ref_canonical_id          = ?3,
                 external_ref_raw                   = ?4,
                 external_ref_synced_at             = ?5,
                 external_ref_unbound_at            = NULL,
                 external_ref_upstream_checksum     = ?6,
                 external_ref_boss_checksum         = ?7,
                 updated_at                         = ?5
             WHERE id = ?1 AND deleted_at IS NULL",
            params![
                chore.id,
                kind,
                canonical_id,
                raw_json,
                now,
                upstream_checksum,
                boss_checksum
            ],
        )?;
        let mut chore = query_task(&tx, &chore.id)?.context("missing imported chore")?;
        crate::work_provenance::attach_single(&tx, &mut chore, "import_chore_with_external_ref");
        tx.commit()?;
        Ok(chore)
    }

    /// Insert N tasks atomically. The whole batch is wrapped in a
    /// single sqlite transaction; any per-item validation failure
    /// rolls back the entire batch (no partial state). Errors are
    /// annotated with the offending item index so the CLI can map
    /// them back to the input file.
    ///
    /// Batch creates are the planner / import path and carry no caller
    /// tier, so an item at priority `critical` is refused (with the
    /// `'engine'` tier named); a human raises such a row afterwards.
    #[cfg(any(test, feature = "test-support"))]
    pub fn create_many_tasks(&self, input: CreateManyTasksInput) -> Result<Vec<Task>> {
        self.create_many_tasks_with_creation_provenance(
            input,
            boss_protocol::LAST_STATUS_ACTOR_ENGINE,
            None,
            None,
            RowTrigger::fixture(),
        )
    }

    /// Batch task creation carrying the resolved RPC actor and structured
    /// creation-time provenance.
    pub fn create_many_tasks_with_creation_provenance(
        &self,
        input: CreateManyTasksInput,
        actor: &str,
        provenance: Option<&str>,
        creation_provenance: Option<&crate::work_provenance::CreationProvenance>,
        trigger: impl Into<RowTrigger>,
    ) -> Result<Vec<Task>> {
        let trigger: RowTrigger = trigger.into();
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut created = Vec::with_capacity(input.items.len());
        for (index, item) in input.items.into_iter().enumerate() {
            let task = insert_task_in_tx_with_creation_provenance(
                &tx,
                item,
                actor,
                provenance,
                creation_provenance,
                trigger.clone(),
            )
            .with_context(|| format!("item {index}"))?;
            created.push(task);
        }
        tx.commit()?;
        Ok(created)
    }

    /// Insert N chores atomically. See [`Self::create_many_tasks`] for
    /// atomicity contract.
    #[cfg(any(test, feature = "test-support"))]
    pub fn create_many_chores(&self, input: CreateManyChoresInput) -> Result<Vec<Task>> {
        self.create_many_chores_with_creation_provenance(
            input,
            boss_protocol::LAST_STATUS_ACTOR_ENGINE,
            None,
            None,
            RowTrigger::fixture(),
        )
    }

    /// Batch chore creation carrying the resolved RPC actor and structured
    /// creation-time provenance.
    pub fn create_many_chores_with_creation_provenance(
        &self,
        input: CreateManyChoresInput,
        actor: &str,
        provenance: Option<&str>,
        creation_provenance: Option<&crate::work_provenance::CreationProvenance>,
        trigger: impl Into<RowTrigger>,
    ) -> Result<Vec<Task>> {
        let trigger: RowTrigger = trigger.into();
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut created = Vec::with_capacity(input.items.len());
        for (index, item) in input.items.into_iter().enumerate() {
            let chore = insert_chore_in_tx_with_creation_provenance(
                &tx,
                item,
                actor,
                provenance,
                creation_provenance,
                trigger.clone(),
            )
            .with_context(|| format!("item {index}"))?;
            created.push(chore);
        }
        tx.commit()?;
        Ok(created)
    }

    pub fn create_execution(&self, input: CreateExecutionInput) -> Result<WorkExecution> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let execution = insert_execution(&tx, input)?;
        tx.commit()?;
        Ok(execution)
    }
}

/// Trigger-less creation helpers, kept available to all builds until production callers migrate.
pub trait WorkDbTestCreators {
    fn create_project(&self, input: CreateProjectInput) -> Result<Project>;

    /// [`Self::create_project`] with the resolved caller so a
    /// `--no-autostart` seed design task records who staged it.
    fn create_project_as_actor_with_provenance(
        &self,
        input: CreateProjectInput,
        actor: &str,
        provenance: Option<&str>,
    ) -> Result<Project>;

    /// Engine-internal create (sweeps, automations, follow-up minting):
    /// resolves to the `'engine'` actor, so a `critical` priority is
    /// refused — see [`super::critical_priority`]. RPC handlers that have
    /// resolved the caller tier use [`Self::create_task_as_actor`].
    fn create_task(&self, input: CreateTaskInput) -> Result<Task>;

    /// Like [`Self::create_task`] with the resolved caller tier; only
    /// `'human'` may create the row at `critical`.
    fn create_task_as_actor(&self, input: CreateTaskInput, actor: &str) -> Result<Task>;

    /// [`Self::create_task_as_actor`] with the socket caller identity so a
    /// `--deferred` / `--no-autostart` create records who filed it.
    fn create_task_as_actor_with_provenance(
        &self,
        input: CreateTaskInput,
        actor: &str,
        provenance: Option<&str>,
    ) -> Result<Task>;

    /// [`Self::create_task_as_actor_with_provenance`] with structured
    /// creation-time provenance (for example coordinator session context).
    fn create_task_with_creation_provenance(
        &self,
        input: CreateTaskInput,
        actor: &str,
        provenance: Option<&str>,
        creation_provenance: Option<&crate::work_provenance::CreationProvenance>,
    ) -> Result<Task>;

    /// Engine-internal create — see [`Self::create_task`] for the actor rule.
    fn create_chore(&self, input: CreateChoreInput) -> Result<Task>;

    /// Like [`Self::create_chore`] with the resolved caller tier; only
    /// `'human'` may create the row at `critical`.
    fn create_chore_as_actor(&self, input: CreateChoreInput, actor: &str) -> Result<Task>;

    /// [`Self::create_chore_as_actor`] with the socket caller identity so a
    /// `--deferred` / `--no-autostart` create records who filed it.
    fn create_chore_as_actor_with_provenance(
        &self,
        input: CreateChoreInput,
        actor: &str,
        provenance: Option<&str>,
    ) -> Result<Task>;

    /// [`Self::create_chore_as_actor_with_provenance`] with structured
    /// creation-time provenance (for example coordinator session context).
    fn create_chore_with_creation_provenance(
        &self,
        input: CreateChoreInput,
        actor: &str,
        provenance: Option<&str>,
        creation_provenance: Option<&crate::work_provenance::CreationProvenance>,
    ) -> Result<Task>;

    /// Create a `kind = 'investigation'` task. Parallel to `create_chore`
    /// but uses the `investigation` kind and supports an optional `project_id`.
    /// Engine-internal — see [`Self::create_task`] for the actor rule.
    fn create_investigation(&self, input: boss_protocol::CreateInvestigationInput) -> Result<Task>;

    /// Like [`Self::create_investigation`] with the resolved caller tier;
    /// only `'human'` may create the row at `critical`.
    fn create_investigation_as_actor(
        &self,
        input: boss_protocol::CreateInvestigationInput,
        actor: &str,
    ) -> Result<Task>;

    /// Create a `kind = 'revision'` task bound to an existing parent task.
    /// Runs the create-time gate (`assert_parent_revisable`) to confirm the
    /// chain root's PR is open and unmerged before inserting.
    ///
    /// `pr_checker` supplies the live PR state for chains where the cached
    /// DB state alone cannot distinguish open from closed-unmerged. Pass
    /// `&GhPrStateChecker` in production; pass `&FakePrStateChecker` in tests.
    fn create_revision(&self, input: CreateRevisionInput, pr_checker: &dyn PrStateChecker) -> Result<Task>;

    /// Like [`Self::create_revision`] with the resolved caller tier recorded in the
    /// ledger insert row instead of `engine`.
    fn create_revision_as_actor(
        &self,
        input: CreateRevisionInput,
        pr_checker: &dyn PrStateChecker,
        actor: &str,
    ) -> Result<Task>;

    /// [`Self::create_revision_as_actor`] with the socket caller identity so a
    /// `--no-autostart` revision records who filed it.
    fn create_revision_as_actor_with_provenance(
        &self,
        input: CreateRevisionInput,
        pr_checker: &dyn PrStateChecker,
        actor: &str,
        provenance: Option<&str>,
    ) -> Result<Task>;

    /// [`Self::create_revision_as_actor_with_provenance`] with structured
    /// creation-time provenance (for example coordinator session context).
    fn create_revision_with_creation_provenance(
        &self,
        input: CreateRevisionInput,
        pr_checker: &dyn PrStateChecker,
        actor: &str,
        provenance: Option<&str>,
        creation_provenance: Option<&crate::work_provenance::CreationProvenance>,
    ) -> Result<Task>;
}

#[work_db_boundary::instrument]
impl WorkDbTestCreators for WorkDb {
    fn create_project(&self, input: CreateProjectInput) -> Result<Project> {
        self.create_project_as_actor_with_provenance(input, boss_protocol::LAST_STATUS_ACTOR_ENGINE, None)
    }

    /// [`Self::create_project`] with the resolved caller so a
    /// `--no-autostart` seed design task records who staged it.
    fn create_project_as_actor_with_provenance(
        &self,
        input: CreateProjectInput,
        actor: &str,
        provenance: Option<&str>,
    ) -> Result<Project> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let project = create_project_in_tx(&tx, input, "", actor, provenance, None)?;
        tx.commit()?;
        Ok(project)
    }

    /// Engine-internal create (sweeps, automations, follow-up minting):
    /// resolves to the `'engine'` actor, so a `critical` priority is
    /// refused — see [`super::critical_priority`]. RPC handlers that have
    /// resolved the caller tier use [`Self::create_task_as_actor`].
    fn create_task(&self, input: CreateTaskInput) -> Result<Task> {
        self.create_task_as_actor(input, boss_protocol::LAST_STATUS_ACTOR_ENGINE)
    }

    /// Like [`Self::create_task`] with the resolved caller tier; only
    /// `'human'` may create the row at `critical`.
    fn create_task_as_actor(&self, input: CreateTaskInput, actor: &str) -> Result<Task> {
        self.create_task_as_actor_with_provenance(input, actor, None)
    }

    /// [`Self::create_task_as_actor`] with the socket caller identity so a
    /// `--deferred` / `--no-autostart` create records who filed it.
    fn create_task_as_actor_with_provenance(
        &self,
        input: CreateTaskInput,
        actor: &str,
        provenance: Option<&str>,
    ) -> Result<Task> {
        self.create_task_with_creation_provenance(input, actor, provenance, None)
    }

    /// [`Self::create_task_as_actor_with_provenance`] with structured
    /// creation-time provenance (for example coordinator session context).
    fn create_task_with_creation_provenance(
        &self,
        input: CreateTaskInput,
        actor: &str,
        provenance: Option<&str>,
        creation_provenance: Option<&crate::work_provenance::CreationProvenance>,
    ) -> Result<Task> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let task = insert_task_in_tx_with_creation_provenance(&tx, input, actor, provenance, creation_provenance)?;
        tx.commit()?;
        Ok(task)
    }

    /// Engine-internal create — see [`Self::create_task`] for the actor rule.
    fn create_chore(&self, input: CreateChoreInput) -> Result<Task> {
        self.create_chore_as_actor(input, boss_protocol::LAST_STATUS_ACTOR_ENGINE)
    }

    /// Like [`Self::create_chore`] with the resolved caller tier; only
    /// `'human'` may create the row at `critical`.
    fn create_chore_as_actor(&self, input: CreateChoreInput, actor: &str) -> Result<Task> {
        self.create_chore_as_actor_with_provenance(input, actor, None)
    }

    /// [`Self::create_chore_as_actor`] with the socket caller identity so a
    /// `--deferred` / `--no-autostart` create records who filed it.
    fn create_chore_as_actor_with_provenance(
        &self,
        input: CreateChoreInput,
        actor: &str,
        provenance: Option<&str>,
    ) -> Result<Task> {
        self.create_chore_with_creation_provenance(input, actor, provenance, None)
    }

    /// [`Self::create_chore_as_actor_with_provenance`] with structured
    /// creation-time provenance (for example coordinator session context).
    fn create_chore_with_creation_provenance(
        &self,
        input: CreateChoreInput,
        actor: &str,
        provenance: Option<&str>,
        creation_provenance: Option<&crate::work_provenance::CreationProvenance>,
    ) -> Result<Task> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let chore = insert_chore_in_tx_with_creation_provenance(&tx, input, actor, provenance, creation_provenance)?;
        tx.commit()?;
        Ok(chore)
    }

    /// Create a `kind = 'investigation'` task. Parallel to `create_chore`
    /// but uses the `investigation` kind and supports an optional `project_id`.
    /// Engine-internal — see [`Self::create_task`] for the actor rule.
    fn create_investigation(&self, input: boss_protocol::CreateInvestigationInput) -> Result<Task> {
        self.create_investigation_as_actor(input, boss_protocol::LAST_STATUS_ACTOR_ENGINE)
    }

    /// Like [`Self::create_investigation`] with the resolved caller tier;
    /// only `'human'` may create the row at `critical`.
    fn create_investigation_as_actor(
        &self,
        input: boss_protocol::CreateInvestigationInput,
        actor: &str,
    ) -> Result<Task> {
        self.create_investigation_with_creation_provenance(input, actor, None, None, RowTrigger::fixture())
    }

    /// Create a `kind = 'revision'` task bound to an existing parent task.
    /// Runs the create-time gate (`assert_parent_revisable`) to confirm the
    /// chain root's PR is open and unmerged before inserting.
    ///
    /// `pr_checker` supplies the live PR state for chains where the cached
    /// DB state alone cannot distinguish open from closed-unmerged. Pass
    /// `&GhPrStateChecker` in production; pass `&FakePrStateChecker` in tests.
    fn create_revision(&self, input: CreateRevisionInput, pr_checker: &dyn PrStateChecker) -> Result<Task> {
        self.create_revision_as_actor(input, pr_checker, boss_protocol::LAST_STATUS_ACTOR_ENGINE)
    }

    /// Like [`Self::create_revision`] with the resolved caller tier recorded in the
    /// ledger insert row instead of `engine`.
    fn create_revision_as_actor(
        &self,
        input: CreateRevisionInput,
        pr_checker: &dyn PrStateChecker,
        actor: &str,
    ) -> Result<Task> {
        self.create_revision_as_actor_with_provenance(input, pr_checker, actor, None)
    }

    /// [`Self::create_revision_as_actor`] with the socket caller identity so a
    /// `--no-autostart` revision records who filed it.
    fn create_revision_as_actor_with_provenance(
        &self,
        input: CreateRevisionInput,
        pr_checker: &dyn PrStateChecker,
        actor: &str,
        provenance: Option<&str>,
    ) -> Result<Task> {
        self.create_revision_inner(input, pr_checker, actor, provenance, None, false, None)
    }

    /// [`Self::create_revision_as_actor_with_provenance`] with structured
    /// creation-time provenance (for example coordinator session context).
    fn create_revision_with_creation_provenance(
        &self,
        input: CreateRevisionInput,
        pr_checker: &dyn PrStateChecker,
        actor: &str,
        provenance: Option<&str>,
        creation_provenance: Option<&crate::work_provenance::CreationProvenance>,
    ) -> Result<Task> {
        self.create_revision_inner(input, pr_checker, actor, provenance, creation_provenance, false, None)
    }
}
