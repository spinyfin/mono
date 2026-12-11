//! In-memory inputs for the live-worker board snapshot.
//!
//! Building `live_worker_board_snapshot` used to re-read four things from the
//! database on every push: execution identity for adopted slots, owning-work-
//! item resolution for comparison/comment bindings, the held revisions under
//! AI review, and experiment attribution for every live worker. Profiling
//! showed those reads dominated snapshot cost even though the underlying rows
//! are unchanged between hooks.
//!
//! The projection keeps each input in memory and invalidates it from the
//! engine's own row-write observer: a write to a table an input depends on
//! bumps that input's epoch, and the next snapshot rebuilds exactly the
//! invalidated input. There is no TTL and no polling; an unchanged input is
//! never re-read. This mirrors the work-tree caches' epoch discipline, except
//! the epoch is bumped by the writer instead of read back from SQLite, so a
//! steady-state snapshot performs no database statements at all.
//!
//! Correctness notes:
//! - The observer runs on the writing thread before commit. A rolled-back
//!   write still bumps, which only costs a recompute.
//! - A refresh records the epoch it started from. A write that lands while
//!   the read is in flight therefore leaves a stale epoch in the cache and
//!   forces the next snapshot to retry; it can never publish stale data as
//!   fresh.
//! - Caches are pruned to the ids the current snapshot actually needs, so
//!   the projection stays bounded by live workers.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use boss_protocol::{ExecutionExperiments, ExecutionKind, LiveWorkerState};
use boss_work_db::WorkDb;

/// Tables whose writes can change a snapshot input. Registered with the
/// connection observer so unrelated high-frequency writes (runs, metrics,
/// telemetry) skip the observer registry entirely.
const OBSERVED_TABLES: &[&str] = &[
    "work_executions",
    "tasks",
    "work_comments",
    "projects",
    "pr_review_guide_source_comparisons",
    "pr_review_guide_source_series",
    "pr_review_batches",
    "pr_review_batch_members",
    "pr_review_verdicts",
    "metadata",
    "worker_launch_evidence",
    "pr_family_outcomes",
];

/// One epoch per snapshot input. The table-to-input mapping lives here so a
/// new writer of an input is covered automatically by the same-connection
/// observer rather than by remembering a new call site.
#[derive(Debug, Default)]
struct Epochs {
    execution_identity: AtomicU64,
    owner: AtomicU64,
    ai_review: AtomicU64,
    experiments: AtomicU64,
}

impl Epochs {
    fn observe_table_write(&self, table: &str) {
        let bump = |epoch: &AtomicU64| {
            epoch.fetch_add(1, Ordering::AcqRel);
        };
        match table {
            // Execution rows feed identity, AI-review liveness, and the
            // experiment family read (launch state, arms, ownership).
            "work_executions" => {
                bump(&self.execution_identity);
                bump(&self.owner);
                bump(&self.ai_review);
                bump(&self.experiments);
            }
            // Task rows feed owner resolution, the revision chain walk for
            // both AI review and experiment families, and PR eligibility.
            "tasks" => {
                bump(&self.owner);
                bump(&self.ai_review);
                bump(&self.experiments);
            }
            // Answer-agent bindings resolve to the comment's work item.
            "work_comments" => bump(&self.owner),
            // Comment/doc-owner resolution can walk project doc pointers.
            "projects" => bump(&self.owner),
            // Review-guide bindings resolve through the comparison's series
            // root, which is also an experiment family root.
            "pr_review_guide_source_comparisons" | "pr_review_guide_source_series" => {
                bump(&self.owner);
                bump(&self.experiments);
            }
            // Held-review stages and readmission are derived from batches,
            // their members, verdicts, and the review-skip policy flag.
            "pr_review_batches" | "pr_review_batch_members" | "pr_review_verdicts" | "metadata" => {
                bump(&self.ai_review);
            }
            // Launch evidence and family outcomes are the remaining
            // experiment inputs.
            "worker_launch_evidence" | "pr_family_outcomes" => bump(&self.experiments),
            _ => {}
        }
    }

    fn execution_identity(&self) -> u64 {
        self.execution_identity.load(Ordering::Acquire)
    }

    fn owner(&self) -> u64 {
        self.owner.load(Ordering::Acquire)
    }

    fn ai_review(&self) -> u64 {
        self.ai_review.load(Ordering::Acquire)
    }

    fn experiments(&self) -> u64 {
        self.experiments.load(Ordering::Acquire)
    }
}

#[derive(Clone)]
struct Versioned<T> {
    epoch: u64,
    value: T,
}

/// The two fields `classify_doing_sections` needs when an adopted slot has no
/// registry binding. The full execution row is deliberately not retained.
#[derive(Clone, Debug)]
pub(super) struct ExecutionIdentity {
    pub(super) work_item_id: String,
    pub(super) kind: ExecutionKind,
}

#[derive(Default)]
struct ProjectionState {
    ai_review: Option<Versioned<Arc<Vec<String>>>>,
    experiments: HashMap<String, Versioned<ExecutionExperiments>>,
    execution_identities: HashMap<String, Versioned<Option<ExecutionIdentity>>>,
    owners: HashMap<String, Versioned<String>>,
}

/// The inputs one snapshot classifies from. `experiments` is separate because
/// it is applied to the worker states rather than to Doing membership.
pub(super) struct LiveWorkerBoardInputs {
    pub(super) doing: DoingSectionInputs,
    pub(super) experiments: Option<Arc<BTreeMap<String, ExecutionExperiments>>>,
}

pub(super) struct DoingSectionInputs {
    pub(super) execution_identities: HashMap<String, Option<ExecutionIdentity>>,
    pub(super) owners: HashMap<String, String>,
    pub(super) ai_review_revisions: Arc<Vec<String>>,
}

/// Engine-owned projection of the database inputs a live-worker board
/// snapshot needs. Clones share the cache and the write observer.
#[derive(Clone, Default)]
pub(super) struct LiveWorkerBoardProjection {
    epochs: Arc<Epochs>,
    state: Arc<Mutex<ProjectionState>>,
    // The observer registry holds only a weak reference, so the projection
    // keeps the callback (and therefore its epochs) alive.
    observer: Arc<Mutex<Option<Arc<boss_work_db::db_diagnostics::DataChangeObserver>>>>,
}

impl LiveWorkerBoardProjection {
    /// Attach to the engine's shared write connection. Failure is fatal to
    /// snapshot correctness: without the observer the projection could serve
    /// stale inputs, so startup must not continue.
    pub(super) fn attach(&self, db: &WorkDb) -> anyhow::Result<()> {
        let epochs = Arc::clone(&self.epochs);
        let observer: Arc<boss_work_db::db_diagnostics::DataChangeObserver> =
            Arc::new(move |table| epochs.observe_table_write(table));
        *self.observer.lock().expect("live-worker board observer poisoned") = Some(Arc::clone(&observer));
        boss_work_db::db_diagnostics::observe_tables(OBSERVED_TABLES);
        db.set_data_change_observer(observer)?;
        Ok(())
    }

    /// Build one snapshot's inputs, reading the database only for inputs
    /// whose epoch moved since the previous snapshot.
    pub(super) fn inputs_for(&self, db: &WorkDb, states: &[LiveWorkerState]) -> LiveWorkerBoardInputs {
        let mut identity_ids = HashSet::new();
        let mut experiment_ids = BTreeSet::new();
        for state in states {
            experiment_ids.insert(state.execution_id.as_deref().unwrap_or(&state.run_id).to_owned());
            if !state.activity.is_terminal() && (state.work_item_id.is_none() || state.kind.is_none()) {
                // Match the classifier's historical fallback key: run_id is
                // the execution id in the live registry today.
                identity_ids.insert(state.run_id.clone());
            }
        }
        let execution_identities = self.execution_identities(db, &identity_ids);
        let mut owner_ids = HashSet::new();
        for state in states.iter().filter(|state| !state.activity.is_terminal()) {
            let execution = execution_identities
                .get(&state.run_id)
                .and_then(|identity| identity.as_ref());
            let Some(item_id) = state
                .work_item_id
                .as_deref()
                .or_else(|| execution.map(|identity| identity.work_item_id.as_str()))
            else {
                continue;
            };
            // Task/project/product ids are their own owner. Every other
            // shape (comments, review-guide comparisons, future resolvable
            // ids) goes through the same durable resolver as before.
            if !(item_id.starts_with("task_") || item_id.starts_with("proj_") || item_id.starts_with("prod_")) {
                owner_ids.insert(item_id.to_owned());
            }
        }
        let owners = self.owners(db, &owner_ids);
        let ai_review_revisions = self.ai_review_revisions(db);
        let experiments = self.experiments(db, &experiment_ids);
        LiveWorkerBoardInputs {
            doing: DoingSectionInputs {
                execution_identities,
                owners,
                ai_review_revisions,
            },
            experiments,
        }
    }

    fn execution_identities(&self, db: &WorkDb, ids: &HashSet<String>) -> HashMap<String, Option<ExecutionIdentity>> {
        let epoch = self.epochs.execution_identity();
        let mut result = HashMap::new();
        let mut missing = Vec::new();
        {
            let state = self.state.lock().expect("live-worker board projection poisoned");
            for id in ids {
                match state.execution_identities.get(id) {
                    Some(cached) if cached.epoch == epoch => {
                        result.insert(id.clone(), cached.value.clone());
                    }
                    _ => missing.push(id.clone()),
                }
            }
        }
        for id in &missing {
            let identity = db.get_execution(id).ok().map(|execution| ExecutionIdentity {
                work_item_id: execution.work_item_id,
                kind: execution.kind,
            });
            let mut state = self.state.lock().expect("live-worker board projection poisoned");
            if state
                .execution_identities
                .get(id)
                .is_none_or(|cached| cached.epoch <= epoch)
            {
                state.execution_identities.insert(
                    id.clone(),
                    Versioned {
                        epoch,
                        value: identity.clone(),
                    },
                );
            }
            result.insert(id.clone(), identity);
        }
        self.state
            .lock()
            .expect("live-worker board projection poisoned")
            .execution_identities
            .retain(|id, _| ids.contains(id));
        result
    }

    fn owners(&self, db: &WorkDb, ids: &HashSet<String>) -> HashMap<String, String> {
        let epoch = self.epochs.owner();
        let mut result = HashMap::new();
        let mut missing = Vec::new();
        {
            let state = self.state.lock().expect("live-worker board projection poisoned");
            for id in ids {
                match state.owners.get(id) {
                    Some(cached) if cached.epoch == epoch => {
                        result.insert(id.clone(), cached.value.clone());
                    }
                    _ => missing.push(id.clone()),
                }
            }
        }
        for id in &missing {
            let owner = db.owning_work_item_id(id);
            let mut state = self.state.lock().expect("live-worker board projection poisoned");
            if state.owners.get(id).is_none_or(|cached| cached.epoch <= epoch) {
                state.owners.insert(
                    id.clone(),
                    Versioned {
                        epoch,
                        value: owner.clone(),
                    },
                );
            }
            result.insert(id.clone(), owner);
        }
        self.state
            .lock()
            .expect("live-worker board projection poisoned")
            .owners
            .retain(|id, _| ids.contains(id));
        result
    }

    fn ai_review_revisions(&self, db: &WorkDb) -> Arc<Vec<String>> {
        let epoch = self.epochs.ai_review();
        if let Some(cached) = self
            .state
            .lock()
            .expect("live-worker board projection poisoned")
            .ai_review
            .as_ref()
            .filter(|cached| cached.epoch == epoch)
            .map(|cached| Arc::clone(&cached.value))
        {
            return cached;
        }
        let revisions = match db.list_revisions_under_ai_review() {
            Ok(revisions) => Arc::new(revisions),
            Err(err) => {
                // Do not cache failures: the next snapshot retries, matching
                // the old read-through behaviour.
                tracing::warn!(?err, "failed to list revisions under AI review; leaving them Queued");
                return Arc::new(Vec::new());
            }
        };
        let mut state = self.state.lock().expect("live-worker board projection poisoned");
        if state.ai_review.as_ref().is_none_or(|cached| cached.epoch <= epoch) {
            state.ai_review = Some(Versioned {
                epoch,
                value: Arc::clone(&revisions),
            });
        }
        revisions
    }

    fn experiments(&self, db: &WorkDb, ids: &BTreeSet<String>) -> Option<Arc<BTreeMap<String, ExecutionExperiments>>> {
        let epoch = self.epochs.experiments();
        let mut result = BTreeMap::new();
        let mut missing = Vec::new();
        {
            let state = self.state.lock().expect("live-worker board projection poisoned");
            for id in ids {
                match state.experiments.get(id) {
                    Some(cached) if cached.epoch == epoch => {
                        result.insert(id.clone(), cached.value.clone());
                    }
                    _ => missing.push(id.clone()),
                }
            }
        }
        if !missing.is_empty() {
            let id_refs: Vec<&str> = missing.iter().map(String::as_str).collect();
            let fresh = match db.execution_experiments(&id_refs, &super::executions::experiment_applicable_drivers) {
                Ok(fresh) => fresh,
                Err(err) => {
                    tracing::warn!(?err, "could not read recorded worker experiments");
                    return None;
                }
            };
            let mut state = self.state.lock().expect("live-worker board projection poisoned");
            for id in &missing {
                let value = fresh.get(id).cloned().unwrap_or_default();
                if state.experiments.get(id).is_none_or(|cached| cached.epoch <= epoch) {
                    state.experiments.insert(
                        id.clone(),
                        Versioned {
                            epoch,
                            value: value.clone(),
                        },
                    );
                }
                result.insert(id.clone(), value);
            }
        }
        self.state
            .lock()
            .expect("live-worker board projection poisoned")
            .experiments
            .retain(|id, _| ids.contains(id));
        Some(Arc::new(result))
    }
}
