//! Detached utility-model pass over owner turns that deterministic attribution
//! left unthreaded: attach a conversational continuation to an open thread,
//! promote earlier one-shot turns into a new `followup` thread, and polish a
//! generic subagent seed title once.
//!
//! Thin wiring only. Prompts and reply validation live in
//! `boss_engine_coordinator_thread_classifier`, storage in `boss_work_db`. This
//! module picks the turns, resolves the model call, applies a validated decision
//! and pushes the change to the app. Every step degrades to "leave the chat
//! as it is": no credential, a failed call, or a low-confidence answer never
//! creates or changes a thread.
use super::*;
use boss_coordinator_thread_reconciler::{Changes, combine_duplicate_threads};
use boss_engine_coordinator_chat::{AttributionSnapshot, ImportedHistoryTurn, TurnKind};
use boss_engine_coordinator_thread_classifier::{
    self as classifier, FollowupDecision, FollowupInput, ThreadCandidate, TurnExcerpt,
};
use boss_engine_utility_model::{UtilityAttribution, UtilityTask};
use boss_protocol::{
    CoordinatorThreadCreationTrigger, CoordinatorThreadLink, CoordinatorThreadLinkKind, CoordinatorThreadStatus,
    CoordinatorThreadSummary,
};
use boss_work_db::CoordinatorTurnExcerpt;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex as TitleMutex};

const HOUR_MS: i64 = 60 * 60 * 1000;
/// How far back an unthreaded turn can still be promoted by a follow-up.
const PRIOR_TURN_WINDOW_MS: i64 = 72 * HOUR_MS;
/// How far back a sustained pre-project/cross-project effort can draw turns.
const ONGOING_PRIOR_TURN_WINDOW_MS: i64 = 30 * 24 * HOUR_MS;
const MAX_ONGOING_TURNS: u32 = 24;
/// How long after its last activity a resolved or expired thread can still be
/// continued. Manually closed threads are never offered.
const RECENT_THREAD_WINDOW_MS: i64 = 24 * HOUR_MS;
/// Only turns that ended this recently are classified. A restart replays the
/// live generation's turns, and this keeps that replay from spending a model
/// call on every old unthreaded turn.
const FRESH_TURN_WINDOW_MS: i64 = 10 * 60 * 1000;
const MAX_THREADS: u32 = 12;
const MAX_PRIOR_TURNS: u32 = 8;
/// Bound on model calls started by one reconciliation pass.
const MAX_TURNS_PER_PASS: usize = 3;
/// Bound on work items linked to one promoted thread.
const MAX_LINKED_WORK_ITEMS: usize = 20;
const TAG_SOURCE: &str = "utility_followup";
/// Decisions are applied one at a time: each reads which turns are still
/// unthreaded, and two overlapping ones must not both promote the same turn.
static APPLYING: TitleMutex<()> = TitleMutex::new(());

pub(super) fn enabled(state: &ServerState) -> bool {
    coordinator_threads::enabled(state)
        && state
            .feature_flags
            .is_enabled(boss_feature_flags::COORDINATOR_PERSISTENT_HISTORY_FLAG)
        && state
            .feature_flags
            .is_enabled(boss_feature_flags::COORDINATOR_THREAD_FOLLOWUP_CLASSIFIER_FLAG)
}

/// One finished owner turn that no thread claimed, or only the thread its own
/// agent or work item opened.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub(super) struct PendingTurn {
    pub(super) turn_uid: String,
    pub(super) product_id: String,
    /// `coordinator_history_turns.product_source` of the turn.
    pub(super) product_source: String,
    pub(super) owner: String,
    pub(super) reply: String,
    pub(super) started_at_ms: i64,
}

/// What one reconciliation pass hands to the detached task.
#[derive(Debug, Default)]
pub(super) struct Work {
    pub(super) turns: Vec<PendingTurn>,
    /// Subagent threads that still carry a generic seed title.
    pub(super) titles: Vec<String>,
    titles_memory: Option<Arc<TitleMutex<TitleMemory>>>,
}

impl Work {
    pub(super) fn is_empty(&self) -> bool {
        self.turns.is_empty() && self.titles.is_empty()
    }

    #[cfg(test)]
    pub(super) fn from_turns(turns: Vec<PendingTurn>) -> Self {
        Self {
            turns,
            ..Self::default()
        }
    }

    #[cfg(test)]
    pub(super) fn from_titles(titles: Vec<String>) -> Self {
        Self {
            titles,
            ..Self::default()
        }
    }

    #[cfg(test)]
    pub(super) fn from_turns_and_titles(turns: Vec<PendingTurn>, titles: Vec<String>) -> Self {
        Self {
            turns,
            titles,
            ..Self::default()
        }
    }

    fn settle_title(&self, id: &str) {
        if let Some(memory) = &self.titles_memory {
            let mut titles = memory.lock().unwrap();
            titles.inflight.remove(id);
            titles.done.insert(id.to_owned());
        }
    }

    fn defer_title(&self, id: &str) {
        if let Some(memory) = &self.titles_memory {
            memory.lock().unwrap().inflight.remove(id);
        }
    }
}

/// One-time seed-title polish: `done` is applied or settled, `inflight` is
/// queued or currently calling the model.
#[derive(Debug, Default)]
struct TitleMemory {
    done: BTreeSet<String>,
    inflight: BTreeSet<String>,
}

/// Remembers what was already sent to the model in this process, so a turn or
/// a title is classified once however many snapshots the archiver sees.
#[derive(Debug, Default)]
pub(super) struct Tracker {
    classified: BTreeSet<String>,
    titles: Arc<TitleMutex<TitleMemory>>,
}

/// Whether a seed-title polish consumed the one-time attempt.
enum TitlePolish {
    /// Applied, already settled, or the model attempt is not worth repeating.
    Consumed,
    /// No credential yet, or the thread has no exchanges to name from.
    Deferred,
}

impl Tracker {
    /// Select the work a just-finished reconciliation pass made available.
    pub(super) fn collect(
        &mut self,
        state: &ServerState,
        attribution: &AttributionSnapshot,
        turns: &[ImportedHistoryTurn],
        upserted: &[CoordinatorThreadSummary],
        now: i64,
    ) -> Work {
        if !coordinator_threads::enabled(state) {
            return Work::default();
        }
        let mut work = Work {
            titles_memory: Some(self.titles.clone()),
            ..Work::default()
        };
        let live_uids: BTreeSet<&str> = turns.iter().map(|turn| turn.turn_uid.as_str()).collect();
        self.classified.retain(|id| live_uids.contains(id.as_str()));
        {
            let mut titles = self.titles.lock().unwrap();
            for thread in upserted {
                // Every newly created thread starts as a `seed` and stays
                // hidden until the detached naming pass settles it as
                // `utility_refined` or `work_item`.
                if thread.title_source == "seed"
                    && !titles.done.contains(&thread.id)
                    && titles.inflight.insert(thread.id.clone())
                {
                    work.titles.push(thread.id.clone());
                }
            }
        }
        if !enabled(state) {
            return work;
        }
        let grouping = coordinator_threads::topic_grouping_enabled(state);
        let per_request = coordinator_threads::filing_resolution_enabled(state);
        // A turn's own new thread is placed again when it may belong to an
        // earlier conversation: a filing's thread may belong to the discussion
        // that led to it.
        let regroup = |thread: &CoordinatorThreadSummary| {
            grouping || (per_request && thread.creation_trigger == CoordinatorThreadCreationTrigger::WorkItem)
        };
        let mut turn_by_item = HashMap::new();
        for turn in turns {
            for item in &turn.items {
                turn_by_item.entry(item.item_id.as_str()).or_insert(turn);
            }
        }
        for span in attribution.turns.iter().rev() {
            if work.turns.len() >= MAX_TURNS_PER_PASS {
                break;
            }
            if span.kind != TurnKind::Operator || !span.completed || span.active_thread_id.is_some() {
                continue;
            }
            let Some(turn) = span
                .item_ids
                .iter()
                .find_map(|id| turn_by_item.get(id.as_str()).copied())
            else {
                continue;
            };
            let ended_at = i64::try_from(turn.ended_at_ms).unwrap_or(i64::MAX);
            if now.saturating_sub(ended_at) > FRESH_TURN_WINDOW_MS {
                // Spans are in time order; older ones cannot be fresh.
                break;
            }
            if turn.owner_excerpt.trim().is_empty() || self.classified.contains(&turn.turn_uid) {
                continue;
            }
            let db = &state.work_db;
            match db.coordinator_turn_threads(&turn.turn_uid) {
                Ok(threads) if threads.is_empty() => {}
                // The turn's own agent or item opened its thread without
                // looking at the conversation, which may have started earlier.
                Ok(threads)
                    if threads.len() == 1 && regroup(&threads[0]) && opened_by(db, &turn.turn_uid, &threads[0]) => {}
                Ok(_) => continue,
                Err(err) => {
                    tracing::warn!(?err, turn = %turn.turn_uid, "could not read thread tags for follow-up classification");
                    continue;
                }
            }
            let Ok(Some((product_id, product_source))) = db.coordinator_turn_product(&turn.turn_uid) else {
                continue;
            };
            self.classified.insert(turn.turn_uid.clone());
            work.turns.push(
                PendingTurn::builder()
                    .turn_uid(&turn.turn_uid)
                    .product_id(product_id)
                    .product_source(product_source)
                    .owner(&turn.owner_excerpt)
                    .reply(&turn.reply_excerpt)
                    .started_at_ms(i64::try_from(turn.started_at_ms).unwrap_or(i64::MAX))
                    .build(),
            );
        }
        work
    }
}

fn opened_by(db: &WorkDb, turn_uid: &str, thread: &CoordinatorThreadSummary) -> bool {
    db.coordinator_threads_opened_by_turn(turn_uid)
        .inspect_err(|err| tracing::warn!(?err, turn = %turn_uid, "could not read the threads a turn opened"))
        .is_ok_and(|opened| opened.iter().any(|t| t.id == thread.id))
}

pub(super) fn spawn(state: &Arc<ServerState>, work: Work) {
    if work.is_empty() {
        return;
    }
    let state = state.clone();
    boss_task_scope::spawn(async move { run(&state, work).await });
}

/// Run every classification and title polish in `work`, one after another.
pub(super) async fn run(state: &Arc<ServerState>, work: Work) {
    for turn in &work.turns {
        classify_turn(state, turn).await;
    }
    for thread_id in &work.titles {
        match refine_title(state, thread_id).await {
            TitlePolish::Consumed => work.settle_title(thread_id),
            TitlePolish::Deferred => work.defer_title(thread_id),
        }
    }
}

/// The classifier's input plus the engine-known facts it must not be trusted
/// to supply.
#[derive(Debug)]
struct Context {
    input: FollowupInput,
    /// The offered earlier turns as stored, including the root work items each
    /// filed without a thread.
    prior: Vec<CoordinatorTurnExcerpt>,
    /// The offered sustained-effort turns as stored, with session and time.
    ongoing_prior: Vec<CoordinatorTurnExcerpt>,
}

fn excerpt(turn: &CoordinatorTurnExcerpt) -> TurnExcerpt {
    TurnExcerpt {
        turn_uid: turn.turn_uid.clone(),
        owner: turn.owner_excerpt.clone(),
        reply: turn.reply_excerpt.clone(),
    }
}

/// `None` when there is nothing the turn could attach to, promote or open. With
/// `per_request`, an unfinished request can open a thread, and resolved threads
/// stay on offer longer because filing resolves them straight away.
fn build_context(db: &WorkDb, turn: &PendingTurn, per_request: bool, ongoing_enabled: bool) -> Result<Option<Context>> {
    let resolved_window = if per_request {
        PRIOR_TURN_WINDOW_MS
    } else {
        RECENT_THREAD_WINDOW_MS
    };
    // Open threads first, so the cap below drops closed ones before them.
    let (mut candidates, closed): (Vec<_>, Vec<_>) = db
        .list_coordinator_threads(Some(&turn.product_id), true, None, MAX_THREADS)?
        .into_iter()
        .partition(|thread| {
            !matches!(
                thread.status,
                CoordinatorThreadStatus::Resolved | CoordinatorThreadStatus::Closed | CoordinatorThreadStatus::Expired
            )
        });
    candidates.extend(closed.into_iter().filter(|thread| {
        matches!(
            thread.status,
            CoordinatorThreadStatus::Resolved | CoordinatorThreadStatus::Expired
        ) && match thread.status {
            // Expiry follows inactivity, so its conversation is already old.
            CoordinatorThreadStatus::Expired => thread.updated_at,
            _ => thread.last_activity_at,
        } >= turn.started_at_ms.saturating_sub(resolved_window)
    }));
    // The turn's own thread is what is being placed, not a place to put it.
    let own = db.coordinator_turn_threads(&turn.turn_uid)?;
    candidates.retain(|thread| !own.iter().any(|t| t.id == thread.id));
    candidates.truncate(MAX_THREADS as usize);
    let mut threads = Vec::new();
    for thread in candidates {
        let last_turn = db
            .coordinator_thread_turn_excerpts(&thread.id, true, 1)?
            .first()
            .map(excerpt);
        threads.push(ThreadCandidate {
            id: thread.id,
            title: thread.title,
            status_line: thread.status_line,
            status: thread.status.as_str().to_owned(),
            last_turn,
        });
    }
    let prior = db.coordinator_unthreaded_turns(
        &turn.product_id,
        &turn.turn_uid,
        turn.started_at_ms - PRIOR_TURN_WINDOW_MS,
        turn.started_at_ms,
        MAX_PRIOR_TURNS,
    )?;
    let ongoing_prior = if ongoing_enabled {
        let mut candidates = db.coordinator_unthreaded_turns(
            &turn.product_id,
            &turn.turn_uid,
            turn.started_at_ms - ONGOING_PRIOR_TURN_WINDOW_MS,
            turn.started_at_ms,
            MAX_ONGOING_TURNS,
        )?;
        // Recent turns are eligible for both actions but rendered only once.
        candidates.retain(|candidate| !prior.iter().any(|recent| recent.turn_uid == candidate.turn_uid));
        candidates.extend(prior.iter().cloned());
        candidates
    } else {
        Vec::new()
    };
    let allow_open_request = per_request && own.is_empty();
    if threads.is_empty() && prior.is_empty() && ongoing_prior.is_empty() && !allow_open_request {
        return Ok(None);
    }
    Ok(Some(Context {
        input: FollowupInput {
            current: TurnExcerpt {
                turn_uid: turn.turn_uid.clone(),
                owner: turn.owner.clone(),
                reply: turn.reply.clone(),
            },
            threads,
            prior_turns: prior.iter().map(excerpt).collect(),
            ongoing_turns: ongoing_prior.iter().map(excerpt).collect(),
            allow_open_request,
        },
        prior,
        ongoing_prior,
    }))
}

async fn classify_turn(state: &Arc<ServerState>, turn: &PendingTurn) {
    let call = match state.utility_model.resolve(UtilityTask::CoordinatorThread) {
        Ok(call) => call,
        Err(err) => {
            tracing::debug!(%err, turn = %turn.turn_uid, "coordinator follow-up classifier: no utility-model credential; leaving turn unthreaded");
            return;
        }
    };
    let db = state.work_db.clone();
    let pending = turn.clone();
    let per_request = coordinator_threads::filing_resolution_enabled(state);
    let ongoing_enabled = super::ongoing_effort_threads::enabled(state);
    let context =
        match tokio::task::spawn_blocking(move || build_context(&db, &pending, per_request, ongoing_enabled)).await {
            Ok(Ok(Some(context))) => context,
            Ok(Ok(None)) => return,
            result => {
                tracing::warn!(?result, turn = %turn.turn_uid, "could not gather follow-up classifier context");
                return;
            }
        };
    let decision = match classifier::classify_followup(&call, &UtilityAttribution::unattributed(), &context.input).await
    {
        Ok(decision) => decision,
        Err(err) => {
            tracing::warn!(%err, turn = %turn.turn_uid, "coordinator follow-up classification failed");
            return;
        }
    };
    if matches!(decision, FollowupDecision::None)
        || !enabled(state)
        || (matches!(decision, FollowupDecision::PromoteOngoingEffort { .. })
            && !super::ongoing_effort_threads::enabled(state))
    {
        return;
    }
    let db = state.work_db.clone();
    let pending = turn.clone();
    let grouping = coordinator_threads::topic_grouping_enabled(state);
    let per_request = coordinator_threads::filing_resolution_enabled(state);
    let switches = Switches { grouping, per_request };
    match tokio::task::spawn_blocking(move || apply(&db, &pending, &context, decision, switches)).await {
        Ok(Ok(changes)) if !changes.threads.is_empty() => coordinator_threads::publish_changes(state, changes).await,
        Ok(Ok(_)) => {}
        result => tracing::warn!(?result, turn = %turn.turn_uid, "could not apply follow-up classification"),
    }
}

/// The kill switches as they stood when the decision arrived.
#[derive(Debug, Clone, Copy)]
struct Switches {
    grouping: bool,
    per_request: bool,
}

/// Apply a validated decision. Returns the changed threads and the item tags of
/// every turn they gained, for the live push. With `grouping`, membership is
/// read again first: the model call takes long enough for an agent, a work item
/// or another decision to have threaded the same turns meanwhile.
fn apply(
    db: &WorkDb,
    turn: &PendingTurn,
    context: &Context,
    decision: FollowupDecision,
    switches: Switches,
) -> Result<Changes> {
    let Switches { grouping, per_request } = switches;
    let _applying = APPLYING.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let now = coordinator_threads::now_ms();
    // What this turn filed belongs to whatever conversation the turn joins.
    let mut filed = Vec::new();
    if grouping || per_request {
        filed = db.coordinator_turn_latent_work(&turn.turn_uid)?;
        filed.truncate(MAX_LINKED_WORK_ITEMS);
    }
    let mut saved = Vec::new();
    let mut tagged_turns = vec![turn.turn_uid.clone()];
    match decision {
        FollowupDecision::None => {}
        FollowupDecision::OpenRequest { title, status_line } => {
            // Anything that threaded the turn meanwhile already covers it.
            if db.coordinator_turn_threads(&turn.turn_uid)?.is_empty() {
                let seed = new_thread(turn, "thr_request", title, status_line, turn.started_at_ms, now);
                saved.push(save_tagged(db, seed, &tagged_turns, false, TAG_SOURCE, now)?);
            }
        }
        FollowupDecision::AttachExisting { thread_ids } => {
            for id in thread_ids {
                let Some(mut seed) = db.get_coordinator_thread(&id)? else {
                    continue;
                };
                if seed.status == CoordinatorThreadStatus::Closed {
                    continue;
                }
                // Only this turn's filings are new links; reactivation applies
                // the reply rule.
                seed.links = work_item_links(&filed);
                seed.last_activity_at = seed.last_activity_at.max(turn.started_at_ms);
                seed.updated_at = now;
                saved.push(save_tagged(db, seed, &tagged_turns, true, TAG_SOURCE, now)?);
            }
        }
        FollowupDecision::PromotePriorTurns {
            prior_turn_uids,
            title,
            status_line,
        } => {
            let chosen: Vec<&CoordinatorTurnExcerpt> = prior_turn_uids
                .iter()
                .filter_map(|uid| context.prior.iter().find(|t| &t.turn_uid == uid))
                .collect();
            if grouping {
                let mut threads = BTreeMap::new();
                let mut unthreaded = Vec::new();
                for prior in &chosen {
                    let holders = db.coordinator_turn_threads(&prior.turn_uid)?;
                    if holders.is_empty() {
                        unthreaded.push(prior.turn_uid.clone());
                    }
                    threads.extend(holders.into_iter().map(|thread| (thread.id.clone(), thread)));
                }
                if threads.len() > 1 {
                    tracing::debug!(turn = %turn.turn_uid, "prior turns joined different threads meanwhile; leaving the turn as it is");
                    return Ok(Changes::default());
                }
                if let Some((_, mut seed)) = threads.pop_first() {
                    tagged_turns.extend(unthreaded);
                    seed.links = work_item_links(&filed);
                    seed.last_activity_at = seed.last_activity_at.max(turn.started_at_ms);
                    seed.updated_at = now;
                    saved.push(save_tagged(db, seed, &tagged_turns, true, TAG_SOURCE, now)?);
                    return finish(db, turn, saved, &tagged_turns, switches, now);
                }
            }
            let earliest = chosen.iter().map(|t| t.started_at).min().unwrap_or(turn.started_at_ms);
            let mut latent: Vec<String> = Vec::new();
            for id in chosen.iter().flat_map(|t| &t.latent_work_item_ids).chain(&filed) {
                if !latent.contains(id) && latent.len() < MAX_LINKED_WORK_ITEMS {
                    latent.push(id.clone());
                }
            }
            let mut seed = new_thread(turn, "thr_followup", title, status_line, earliest, now);
            tagged_turns.extend(prior_turn_uids.iter().cloned());
            seed.links = work_item_links(&latent);
            let thread = save_tagged(db, seed, &tagged_turns, false, TAG_SOURCE, now)?;
            // Opened to discuss earlier filings, so those do not resolve it.
            if per_request && filed.is_empty() {
                db.acknowledge_coordinator_thread_filings(&thread.id)?;
            }
            saved.push(thread);
        }
        FollowupDecision::PromoteOngoingEffort {
            prior_turn_uids,
            title,
            status_line,
        } => {
            let mut chosen: Vec<&CoordinatorTurnExcerpt> = prior_turn_uids
                .iter()
                .filter_map(|uid| context.ongoing_prior.iter().find(|t| &t.turn_uid == uid))
                .collect();
            chosen.dedup_by(|a, b| a.turn_uid == b.turn_uid);
            let current = db.coordinator_turn_excerpt(&turn.turn_uid)?;
            let Some(current) = current else {
                return Ok(Changes::default());
            };
            if chosen.len() < 2 || turn.owner.trim().is_empty() {
                return Ok(Changes::default());
            }
            let mut sessions: BTreeSet<&str> = chosen.iter().map(|t| t.session_id.as_str()).collect();
            sessions.insert(current.session_id.as_str());
            let earliest = chosen
                .iter()
                .map(|t| t.started_at)
                .chain([current.started_at])
                .min()
                .unwrap_or(turn.started_at_ms);
            let latest = chosen
                .iter()
                .map(|t| t.started_at)
                .chain([current.started_at])
                .max()
                .unwrap_or(turn.started_at_ms);
            if latest.saturating_sub(earliest) < 30 * 60 * 1000 && sessions.len() < 2 {
                tracing::debug!(turn = %turn.turn_uid, "ongoing-effort promotion lacks span");
                return Ok(Changes::default());
            }
            let mut latent: Vec<String> = Vec::new();
            for id in chosen.iter().flat_map(|t| &t.latent_work_item_ids).chain(&filed) {
                if !latent.contains(id) && latent.len() < MAX_LINKED_WORK_ITEMS {
                    latent.push(id.clone());
                }
            }
            let mut all_turns: Vec<String> = chosen.iter().map(|t| t.turn_uid.clone()).collect();
            all_turns.push(turn.turn_uid.clone());
            for uid in &all_turns {
                if !db.coordinator_turn_threads(uid)?.is_empty() {
                    return Ok(Changes::default());
                }
            }
            let mut seed = new_thread(turn, "thr_ongoing", title, status_line, earliest, now);
            seed.creation_trigger = CoordinatorThreadCreationTrigger::OngoingEffort;
            let project_ids = db.coordinator_turn_project_references(&all_turns)?;
            for project_id in &project_ids {
                if db.coordinator_project_effort_promotion_suppressed(project_id)? {
                    return Ok(Changes::default());
                }
            }
            let mut links = work_item_links(&latent);
            links.extend(project_ids.iter().map(|id| CoordinatorThreadLink {
                target_kind: CoordinatorThreadLinkKind::Project,
                target_id: id.clone(),
                product_id: None,
            }));
            seed.primary_project_id = (project_ids.len() == 1).then(|| project_ids[0].clone());
            seed.links = links;
            let mut thread = save_tagged(
                db,
                seed,
                std::slice::from_ref(&turn.turn_uid),
                false,
                "utility_ongoing_effort",
                now,
            )?;
            if thread.creation_trigger != CoordinatorThreadCreationTrigger::OngoingEffort {
                thread.creation_trigger = CoordinatorThreadCreationTrigger::OngoingEffort;
                thread.updated_at = now;
                thread = db.save_coordinator_thread(&thread)?;
            }
            tagged_turns.extend(db.backfill_coordinator_thread_effort(&thread.id, &prior_turn_uids, now)?);
            saved.push(thread);
        }
    }
    finish(db, turn, saved, &tagged_turns, switches, now)
}

/// A thread the classifier opens on the newest turn's topic.
fn new_thread(
    turn: &PendingTurn,
    kind: &str,
    title: String,
    status_line: String,
    created_at: i64,
    now: i64,
) -> CoordinatorThreadSummary {
    let source = if turn.product_source == "selected_product" {
        "ambient_selection"
    } else {
        &turn.product_source
    };
    CoordinatorThreadSummary::builder()
        .id(format!("{kind}_{}", turn.turn_uid))
        .primary_product_id(&turn.product_id)
        .product_source(source)
        .title(title)
        .title_source("utility_refined")
        .status_line(status_line)
        .creation_trigger(CoordinatorThreadCreationTrigger::Followup)
        .created_at(created_at)
        .updated_at(now)
        .last_activity_at(turn.started_at_ms)
        .build()
}

fn work_item_links(ids: &[String]) -> Vec<CoordinatorThreadLink> {
    ids.iter()
        .map(|id| CoordinatorThreadLink {
            target_kind: CoordinatorThreadLinkKind::WorkItem,
            target_id: id.clone(),
            product_id: None,
        })
        .collect()
}

/// Tag `turns` on the thread and add its links. A filed chore may have been
/// deleted since; the thread is still worth having without it.
fn save_tagged(
    db: &WorkDb,
    mut seed: CoordinatorThreadSummary,
    turns: &[String],
    reactivate: bool,
    tag_source: &str,
    now: i64,
) -> Result<CoordinatorThreadSummary> {
    let linked = !seed.links.is_empty();
    let thread = db
        .reconcile_coordinator_thread(&seed, turns, tag_source, reactivate)
        .or_else(|err| {
            if !linked {
                return Err(err);
            }
            tracing::warn!(
                ?err,
                "linking a follow-up thread to its work items failed; saving it without them"
            );
            seed.links
                .retain(|link| link.target_kind != CoordinatorThreadLinkKind::WorkItem);
            db.reconcile_coordinator_thread(&seed, turns, tag_source, reactivate)
        })?;
    if linked && !thread.links.is_empty() {
        db.refresh_coordinator_thread_status_line(&thread.id, now)?;
    }
    Ok(db.get_coordinator_thread(&thread.id)?.unwrap_or(thread))
}

/// Combine what the decision showed to be one topic and collect the live push.
/// With `per_request`, the thread the turn's own filing opened joins the
/// conversation the decision found, which then resolves like any filed request.
fn finish(
    db: &WorkDb,
    turn: &PendingTurn,
    saved: Vec<CoordinatorThreadSummary>,
    tagged_turns: &[String],
    switches: Switches,
    now: i64,
) -> Result<Changes> {
    let mut threads: BTreeMap<String, CoordinatorThreadSummary> =
        saved.into_iter().map(|thread| (thread.id.clone(), thread)).collect();
    let mut item_ids: BTreeSet<String> = db.coordinator_turn_item_ids(tagged_turns)?.into_iter().collect();
    let mut removed = Vec::new();
    if switches.per_request
        && let Some(survivor) = threads.keys().next().cloned()
    {
        for own in db.coordinator_threads_opened_by_turn(&turn.turn_uid)? {
            if own.creation_trigger != CoordinatorThreadCreationTrigger::WorkItem || threads.contains_key(&own.id) {
                continue;
            }
            if let Some(merge) = db.merge_coordinator_threads(&survivor, &own.id, now)? {
                threads.insert(merge.thread.id.clone(), merge.thread);
                item_ids.extend(merge.item_uids);
                removed.push(merge.retired_id);
            }
        }
    }
    if switches.grouping && !threads.is_empty() {
        let combined = combine_duplicate_threads(db, now)?;
        threads.extend(combined.threads.into_iter().map(|thread| (thread.id.clone(), thread)));
        threads.retain(|id, _| !combined.removed.contains(id));
        item_ids.extend(combined.item_uids);
        removed.extend(combined.removed);
    }
    if switches.per_request && !threads.is_empty() {
        let tracked: Vec<String> = threads
            .values()
            .filter(|thread| thread.creation_trigger != CoordinatorThreadCreationTrigger::OngoingEffort)
            .map(|thread| thread.id.clone())
            .collect();
        if !tracked.is_empty() {
            db.track_coordinator_threads(&tracked)?;
        }
        let settled = db.settle_coordinator_threads(now)?;
        threads.extend(settled.into_iter().map(|thread| (thread.id.clone(), thread)));
        threads.retain(|id, _| !removed.contains(id));
    }
    Ok(Changes {
        threads: threads.into_values().collect(),
        tags: db.coordinator_chat_item_thread_tags(&item_ids.into_iter().collect::<Vec<_>>())?,
        removed,
    })
}

async fn seed_title_inputs(state: &ServerState, thread_id: &str) -> Option<(String, Vec<TurnExcerpt>)> {
    let db = state.work_db.clone();
    let id = thread_id.to_owned();
    match tokio::task::spawn_blocking(move || -> Result<Option<(String, Vec<TurnExcerpt>)>> {
        let Some(thread) = db.get_coordinator_thread(&id)? else {
            return Ok(None);
        };
        if thread.title_source != "seed" {
            return Ok(None);
        }
        let excerpts = db
            .coordinator_thread_turn_excerpts(&id, false, 2)?
            .iter()
            .map(excerpt)
            .collect();
        Ok(Some((thread.title, excerpts)))
    })
    .await
    {
        Ok(Ok(value)) => value,
        Ok(Err(err)) => {
            tracing::warn!(?err, thread = %thread_id, "could not read seed thread title");
            None
        }
        Err(err) => {
            tracing::warn!(?err, thread = %thread_id, "seed thread title read task failed");
            None
        }
    }
}

async fn store_seed_title(
    state: &ServerState,
    thread_id: &str,
    title: String,
    source: &str,
) -> Result<Option<CoordinatorThreadSummary>> {
    let db = state.work_db.clone();
    let id = thread_id.to_owned();
    let source = source.to_owned();
    match tokio::task::spawn_blocking(move || {
        db.settle_coordinator_thread_seed_title(&id, &title, &source, coordinator_threads::now_ms())
    })
    .await
    {
        Ok(result) => result,
        Err(err) => Err(anyhow::Error::new(err)),
    }
}

/// Settle a `seed` title once off the publish/archival path and publish the
/// freshly stored row so clients never see a placeholder name first. Without a
/// credential, with the classifier flag off, or on a failed model call, the
/// fallback title is settled as `work_item` so the thread does not stay hidden.
async fn refine_title(state: &Arc<ServerState>, thread_id: &str) -> TitlePolish {
    let Some((current, excerpts)) = seed_title_inputs(state, thread_id).await else {
        return TitlePolish::Consumed;
    };
    if excerpts.is_empty() {
        return TitlePolish::Deferred;
    }
    let mut named = None;
    if enabled(state) {
        match state.utility_model.resolve(UtilityTask::CoordinatorThread) {
            Ok(call) => {
                match classifier::refine_title(&call, &UtilityAttribution::unattributed(), &current, &excerpts).await {
                    Ok(title) => named = Some(title),
                    Err(err) => {
                        tracing::warn!(%err, thread = %thread_id, "coordinator title polish failed; using fallback")
                    }
                }
            }
            Err(err) => {
                tracing::debug!(%err, thread = %thread_id, "coordinator title polish: no utility-model credential; using fallback")
            }
        }
    }
    let (title, source) = match named {
        Some(title) if !title.trim().is_empty() => (title, "utility_refined"),
        _ => (current, "work_item"),
    };
    match store_seed_title(state, thread_id, title, source).await {
        Ok(Some(thread)) => {
            coordinator_threads::publish(state, vec![thread], Vec::new()).await;
            TitlePolish::Consumed
        }
        Ok(None) => TitlePolish::Consumed,
        Err(err) => {
            tracing::warn!(?err, thread = %thread_id, "could not store settled thread title");
            TitlePolish::Deferred
        }
    }
}
