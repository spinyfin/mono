//! In-memory inputs for the live-worker board snapshot.
//!
//! Retains execution identities, owners, held AI-review revisions and experiment
//! attribution. Table writes bump dependent epochs before commit; refreshes
//! retain their starting epoch so concurrent writes force another refresh.
//! SQLite's data version invalidates all inputs after an independent connection
//! commits. Caches are bounded by the current snapshot's workers.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use boss_protocol::{ExecutionExperiments, ExecutionKind, LiveWorkerState};
use boss_work_db::WorkDb;

/// Tables whose writes can change a snapshot input. Registered with the
/// connection observer so unrelated high-frequency writes (runs, metrics,
/// telemetry) skip epoch invalidation.
macro_rules! input_dependencies {
    ($($table:literal => [$($input:ident),+]),+ $(,)?) => {
        const OBSERVED_TABLES: &[&str] = &[$($table),+];
        impl Epochs {
            fn observe_table_write(&self, table: &str) {
                match table {
                    $($table => { $(self.$input.fetch_add(1, Ordering::AcqRel);)+ }),+
                    _ => {}
                }
            }
        }
    };
}

#[derive(Debug, Default)]
struct Epochs {
    execution_identity: AtomicU64,
    owner: AtomicU64,
    ai_review: AtomicU64,
    experiments: AtomicU64,
}

input_dependencies! {
    "work_executions" => [execution_identity, owner, ai_review, experiments],
    "tasks" => [owner, ai_review, experiments],
    "work_comments" => [owner],
    "projects" => [owner],
    "pr_review_guide_source_comparisons" => [owner, experiments],
    "pr_review_guide_source_series" => [owner, experiments],
    "pr_review_batches" => [ai_review],
    "pr_review_batch_members" => [ai_review],
    "pr_review_verdicts" => [ai_review],
    "metadata" => [ai_review],
    "worker_launch_evidence" => [experiments],
    "pr_family_outcomes" => [experiments],
}

impl Epochs {
    fn invalidate_all(&self) {
        for table in OBSERVED_TABLES {
            self.observe_table_write(table);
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

#[derive(Default, bon::Builder)]
#[builder(on(String, into))]
struct ProjectionState {
    data_version: Option<i64>,
    experiment_ids: BTreeSet<String>,
    enrol_kiro: Option<bool>,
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
}

impl LiveWorkerBoardProjection {
    /// Attach to the engine's shared write connection. Failure is fatal to
    /// snapshot correctness: without the observer the projection could serve
    /// stale inputs, so startup must not continue.
    pub(super) fn attach(&self, db: &WorkDb) -> anyhow::Result<()> {
        let epochs = Arc::clone(&self.epochs);
        let observer: Arc<boss_work_db::db_diagnostics::DataChangeObserver> =
            Arc::new(move |table| epochs.observe_table_write(table));
        boss_work_db::db_diagnostics::observe_tables(OBSERVED_TABLES);
        db.set_data_change_observer(observer)?;
        Ok(())
    }

    /// Build one snapshot's inputs, reading the database only for inputs
    /// whose epoch moved since the previous snapshot.
    pub(super) fn inputs_for(
        &self,
        db: &WorkDb,
        states: &[LiveWorkerState],
        enrol_kiro: bool,
    ) -> LiveWorkerBoardInputs {
        // Serialize freshness checks so an older concurrent check cannot mark
        // inputs read before an independent commit as fresh.
        {
            let mut state = self.state.lock().expect("live-worker board projection poisoned");
            match db.read_data_version() {
                Ok(version) => {
                    if state.data_version != Some(version) {
                        self.epochs.invalidate_all();
                        state.data_version = Some(version);
                    }
                }
                Err(err) => {
                    self.epochs.invalidate_all();
                    tracing::warn!(?err, "could not check live-worker board freshness");
                }
            }
        }
        let mut identity_ids = HashSet::new();
        let mut experiment_ids = BTreeSet::new();
        for state in states {
            experiment_ids.insert(state.execution_id.as_deref().unwrap_or(&state.run_id).to_owned());
            if !state.activity.is_terminal() && (state.work_item_id.is_none() || state.kind.is_none()) {
                // The live registry uses the run id as the execution id for adopted slots.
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
            owner_ids.insert(item_id.to_owned());
        }
        let owners = self.owners(db, &owner_ids);
        let ai_review_revisions = self.ai_review_revisions(db);
        let experiments = self.experiments(db, &experiment_ids, enrol_kiro);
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
            let execution = match db.find_execution(id) {
                Ok(execution) => execution,
                Err(err) => {
                    tracing::warn!(?err, "could not read live execution identity");
                    result.insert(id.clone(), None);
                    continue;
                }
            };
            let identity = execution.map(|execution| ExecutionIdentity {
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
            let owner = match db.try_owning_work_item_id(id) {
                Ok(owner) => owner,
                Err(err) => {
                    tracing::warn!(?err, "could not resolve live worker owner");
                    result.insert(id.clone(), id.clone());
                    continue;
                }
            };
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
                // Failures are not cached; the next snapshot retries.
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

    fn experiments(
        &self,
        db: &WorkDb,
        ids: &BTreeSet<String>,
        enrol_kiro: bool,
    ) -> Option<Arc<BTreeMap<String, ExecutionExperiments>>> {
        let epoch = {
            let mut state = self.state.lock().expect("live-worker board projection poisoned");
            if state.experiment_ids != *ids || state.enrol_kiro != Some(enrol_kiro) {
                state.experiment_ids = ids.clone();
                state.enrol_kiro = Some(enrol_kiro);
                self.epochs.experiments.fetch_add(1, Ordering::AcqRel);
            }
            self.epochs.experiments()
        };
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
            // Every family value depends on the complete requested population,
            // including when a concurrent snapshot pruned only part of the cache.
            let id_refs: Vec<&str> = ids.iter().map(String::as_str).collect();
            let fresh =
                match db.execution_experiments(&id_refs, &super::executions::experiment_applicable_drivers, enrol_kiro)
                {
                    Ok(fresh) => fresh,
                    Err(err) => {
                        tracing::warn!(?err, "could not read recorded worker experiments");
                        return None;
                    }
                };
            let mut state = self.state.lock().expect("live-worker board projection poisoned");
            for id in ids {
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

#[cfg(test)]
#[path = "live_worker_board_projection_tests.rs"]
mod tests;
