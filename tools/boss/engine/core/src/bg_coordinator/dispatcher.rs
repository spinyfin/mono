use std::sync::{Arc, Mutex};

use anyhow::Result;
use boss_engine_coordinator_chat::{IntentRecordKind, read_intent_file_if_exists};
use boss_engine_design_docs::DesignDocsService;
use boss_engine_storage_values::HandoffState;
use boss_protocol::{GatekeeperDisposition, GatekeeperEvent, GatekeeperEventState};
use boss_work_db::gatekeeper_guard::GatekeeperBinding;

pub use super::prompt::{prompt_event_id, prompt_withdrawal_event_id};
use super::{
    BgCoordinatorObserver,
    lifecycle::Session,
    prompt::{
        BgStartBriefInputs, WITHDRAWAL_HEADER, compose_bg_start_brief, compose_handoff_delta, compose_turn_prompt,
        handoff_write_marker,
    },
};
use crate::work::{GatekeeperSessionEndOutcome, WorkDb};

pub(crate) const POST_RESOLUTION_GRACE_SECS: i64 = 15;

/// Originating-PR fields attached as deferred-scope evidence. `state`,
/// `mergedAt`, and `closed` tell the coordinator whether the origin merged.
pub(crate) const DEFERRED_SCOPE_ORIGIN_PR_FIELDS: &str =
    "url,title,body,headRefOid,additions,deletions,changedFiles,files,state,mergedAt,closed";

pub fn compose_prompt(db: &WorkDb, event: &GatekeeperEvent) -> Result<String> {
    compose_turn_prompt(db, event, None, None)
}

#[derive(Default, bon::Builder)]
#[builder(on(String, into))]
struct HandoffSyncState {
    generation_id: Option<String>,
    #[builder(default)]
    start_brief_delivered: bool,
    start_brief_intent_id: Option<u64>,
    last_delivered_handoff_write_id: Option<String>,
    last_delivered_handoff_intent_id: Option<u64>,
    last_delivered_unreadable: Option<String>,
    structured_prev_cursor: Option<boss_engine_storage_values::SharedFactCursor>,
}

struct SyncSnapshot {
    start_brief_delivered: bool,
    start_brief_intent_id: Option<u64>,
    last_delivered_handoff_write_id: Option<String>,
    last_delivered_handoff_intent_id: Option<u64>,
    last_delivered_unreadable: Option<String>,
}

#[derive(bon::Builder)]
pub struct BgCoordinatorDispatcher {
    pub db: Arc<WorkDb>,
    pub observer: Arc<dyn BgCoordinatorObserver>,
    pub generations: std::path::PathBuf,
    pub sweep: Arc<crate::gatekeeper_timeout_sweep::GatekeeperTimeoutSweep>,
    pub design_docs: Arc<DesignDocsService>,
    pub feature_flags: Option<Arc<boss_feature_flags::FeatureFlagsStore>>,
    #[builder(skip)]
    handoff_sync: Mutex<HandoffSyncState>,
}

impl BgCoordinatorDispatcher {
    fn structured_handoff_enabled(&self) -> bool {
        self.feature_flags
            .as_ref()
            .is_some_and(|flags| flags.is_enabled(boss_feature_flags::COORDINATOR_STRUCTURED_HANDOFF_FLAG))
    }

    fn reset_structured_cursor_to_empty(&self) {
        if let Err(error) = self
            .db
            .seed_coordinator_fact_cursor(boss_work_db::BG_COORDINATOR_CONSUMER_ID, "", 0, "", 0)
        {
            tracing::warn!(
                ?error,
                "failed to reset withdrawn background coordinator structured handoff cursor"
            );
        }
    }
    /// Most recent `coordinator.handoff` `write_id` delivered to the active
    /// background coordinator generation (either in its session-start brief or
    /// as a mid-session delta).
    pub fn last_delivered_handoff_write_id(&self) -> Option<String> {
        self.handoff_sync
            .lock()
            .expect("background handoff sync mutex poisoned")
            .last_delivered_handoff_write_id
            .clone()
    }

    fn intent_withdrawn_before_dispatch(&self, generation_id: &str, intent_id: u64) -> Result<bool> {
        let generation =
            boss_engine_coordinator_chat::GenerationStore::new(self.generations.clone()).open(generation_id)?;
        let mut withdrawn = false;
        for record in read_intent_file_if_exists(&generation.intent_path())? {
            match record.kind {
                IntentRecordKind::Sent { intent_id: id, .. } if id == intent_id => {
                    withdrawn = false;
                }
                IntentRecordKind::Withdrawn { intent_id: id, .. } if id == intent_id => {
                    withdrawn = true;
                }
                _ => {}
            }
        }
        Ok(withdrawn)
    }

    fn sync_state_for(&self, session: &Session) -> Result<SyncSnapshot> {
        let needs_init = {
            let state = self
                .handoff_sync
                .lock()
                .expect("background handoff sync mutex poisoned");
            state.generation_id.as_deref() != Some(session.record.generation_id.as_str())
        };
        if needs_init {
            let persisted = self
                .db
                .bg_coordinator_record()?
                .filter(|record| record.generation_id == session.record.generation_id);
            // Recover delivery only from the start-brief flag for *this* brief.
            // A queued intent from before this brief existed is not evidence
            // that guidance or the notes credential were already delivered.
            let mut start_brief_delivered = persisted.as_ref().is_some_and(|record| record.start_brief_delivered)
                || session.record.start_brief_delivered;
            let mut start_brief_intent_id = persisted
                .as_ref()
                .and_then(|record| record.start_brief_intent_id)
                .or(session.record.start_brief_intent_id);
            let mut last_write_id = persisted
                .as_ref()
                .and_then(|record| record.last_delivered_handoff_write_id.clone())
                .or_else(|| session.record.last_delivered_handoff_write_id.clone());
            let mut last_handoff_intent_id = persisted
                .and_then(|record| record.last_delivered_handoff_intent_id)
                .or(session.record.last_delivered_handoff_intent_id);
            let mut needs_persist = false;
            // If the turn carrying the start brief was withdrawn before dispatch
            // (for example `WithdrawReason::StaleOnRestart` on catch-up or a
            // pre-dispatch cancel), the adopted generation never received the
            // handoff, guidance, or notes credential — reset so the next turn
            // delivers the full start brief. Likewise, if a later delta-only
            // handoff turn was withdrawn before dispatch, clear the write marker
            // so the next turn re-delivers the delta.
            if start_brief_delivered
                && let Some(intent_id) = start_brief_intent_id
                && self.intent_withdrawn_before_dispatch(&session.record.generation_id, intent_id)?
            {
                start_brief_delivered = false;
                start_brief_intent_id = None;
                last_write_id = None;
                last_handoff_intent_id = None;
                needs_persist = true;
                if self.structured_handoff_enabled() {
                    self.reset_structured_cursor_to_empty();
                }
            } else if let Some(intent_id) = last_handoff_intent_id
                && self.intent_withdrawn_before_dispatch(&session.record.generation_id, intent_id)?
            {
                last_write_id = None;
                last_handoff_intent_id = None;
                needs_persist = true;
                if self.structured_handoff_enabled() {
                    self.reset_structured_cursor_to_empty();
                }
            }
            if needs_persist
                && let Err(error) = self.db.record_bg_coordinator_handoff_sync(
                    &session.record.generation_id,
                    start_brief_delivered,
                    start_brief_intent_id,
                    last_write_id.as_deref(),
                    last_handoff_intent_id,
                )
            {
                tracing::warn!(
                    ?error,
                    generation_id = %session.record.generation_id,
                    "failed to reset withdrawn background coordinator handoff sync marker"
                );
            }
            let mut state = self
                .handoff_sync
                .lock()
                .expect("background handoff sync mutex poisoned");
            state.generation_id = Some(session.record.generation_id.clone());
            state.start_brief_delivered = start_brief_delivered;
            state.start_brief_intent_id = start_brief_intent_id;
            state.last_delivered_handoff_write_id = last_write_id;
            state.last_delivered_handoff_intent_id = last_handoff_intent_id;
            state.last_delivered_unreadable = None;
            state.structured_prev_cursor = None;
        }
        let state = self
            .handoff_sync
            .lock()
            .expect("background handoff sync mutex poisoned");
        Ok(SyncSnapshot {
            start_brief_delivered: state.start_brief_delivered,
            start_brief_intent_id: state.start_brief_intent_id,
            last_delivered_handoff_write_id: state.last_delivered_handoff_write_id.clone(),
            last_delivered_handoff_intent_id: state.last_delivered_handoff_intent_id,
            last_delivered_unreadable: state.last_delivered_unreadable.clone(),
        })
    }

    fn intent_for(&self, session: &Session, event_id: &str) -> Result<Option<u64>> {
        let generation = boss_engine_coordinator_chat::GenerationStore::new(self.generations.clone())
            .open(&session.record.generation_id)?;
        Ok(read_intent_file_if_exists(&generation.intent_path())?
            .into_iter()
            .find_map(|record| match record.kind {
                IntentRecordKind::Queued {
                    intent_id, ref text, ..
                } if prompt_event_id(text) == Some(event_id) => Some(intent_id),
                _ => None,
            }))
    }

    /// One active event at a time. Durable acceptance in the intent log closes
    /// the crash gap between the DB claim and queueing the turn.
    pub async fn drain(&self, session: &Session) -> Result<bool> {
        self.drain_inner(session, true).await
    }

    /// Reconcile any existing `Evaluating` events (and cancel orphaned turns),
    /// without claiming new `Queued` events. Used when a live session's config
    /// no longer matches desired settings so the supervisor can retire it at
    /// the idle boundary before handing queued work to the replacement.
    pub(super) async fn drain_reconcile_only(&self, session: &Session) -> Result<bool> {
        self.drain_inner(session, false).await
    }

    async fn drain_inner(&self, session: &Session, claim_queued: bool) -> Result<bool> {
        let events = self.db.active_bg_coordinator_events()?;
        let idle = session.service.is_idle().await?;
        if let Some(cancel_escalation) = self.notify_withdrawal(session, idle).await? {
            return Ok(cancel_escalation);
        }
        for event in events
            .iter()
            .filter(|event| event.state == GatekeeperEventState::Evaluating)
        {
            if !self.sweep.is_feature_enabled_for_event(event) {
                self.observer.bind(None);
                self.promote(&event.id).await?;
                continue;
            }
            if event.coordinator_spawn_token.as_deref() != Some(&session.record.spawn_token) {
                self.observer.bind(None);
                self.requeue_after_session_end(&event.id, "background coordinator session ended")
                    .await?;
                continue;
            }
            if event.trigger_kind == boss_protocol::GatekeeperTriggerKind::FleetEpisode
                && self.sweep.fleet_evaluation_overdue(event)
            {
                self.db
                    .finish_unresolved_fleet_review(&event.id, "Fleet review timed out without a decision")?;
                return self.cancel(session, &event.id).await;
            }
            if !idle {
                return Ok(false);
            }
            if self.intent_for(session, &event.id)?.is_some() {
                // The adapter finished without a terminal resolution. Never
                // replay the completed mutation turn just to obtain an answer.
                self.observer.bind(None);
                if boss_work_db::fleet_episodes::is_fleet_event(&event.id) {
                    self.db
                        .finish_unresolved_fleet_review(&event.id, "Reviewer finished without a recorded decision")?;
                    continue;
                }
                tracing::warn!(
                    event_id = %event.id,
                    reason = "adapter finished without a terminal resolution",
                    "promoted gatekeeper event to fail-open passthrough"
                );
                self.promote(&event.id).await?;
                continue;
            }
            self.deliver(session, event).await?;
            return Ok(false);
        }
        if !idle {
            // A resolution or human edit can remove an event while its ACP
            // turn is still running, including during an engine restart.
            // Revoke authority immediately, then allow a short grace window
            // after normal resolution so trailing turn output can finish
            // without triggering cancellation or a strike.
            self.observer.bind(None);
            let generation = boss_engine_coordinator_chat::GenerationStore::new(self.generations.clone())
                .open(&session.record.generation_id)?;
            for record in read_intent_file_if_exists(&generation.intent_path())?.into_iter().rev() {
                if let IntentRecordKind::Queued { intent_id, text, .. } = record.kind {
                    if prompt_withdrawal_event_id(&text).is_some() {
                        continue;
                    }
                    let Some(event_id) = prompt_event_id(&text) else {
                        return Ok(false);
                    };
                    if self.within_post_resolution_grace(event_id)? {
                        return Ok(false);
                    }
                    return self.cancel_intent(session, intent_id).await;
                }
            }
            return Ok(false);
        }
        self.observer.bind(None);
        // Reload after possible session-end requeues so the replacement
        // generation can claim the event in this drain.
        let events = self.db.active_bg_coordinator_events()?;
        for event in events
            .iter()
            .filter(|event| claim_queued && event.state == GatekeeperEventState::Queued)
        {
            if !self.sweep.is_feature_enabled_for_event(event) {
                self.promote(&event.id).await?;
                continue;
            }
            if let Some(claimed) = self
                .db
                .mark_gatekeeper_event_evaluating(&event.id, Some(&session.record.spawn_token))?
            {
                self.deliver(session, &claimed).await?;
                break;
            }
        }
        Ok(false)
    }

    async fn notify_withdrawal(&self, session: &Session, idle: bool) -> Result<Option<bool>> {
        let generation = boss_engine_coordinator_chat::GenerationStore::new(self.generations.clone())
            .open(&session.record.generation_id)?;
        let records = read_intent_file_if_exists(&generation.intent_path())?;
        let latest = records.iter().rev().find_map(|record| match &record.kind {
            IntentRecordKind::Queued { intent_id, text, .. } => Some((*intent_id, text.as_str())),
            _ => None,
        });
        if let Some((intent_id, text)) = latest {
            if let Some(event_id) = prompt_withdrawal_event_id(text) {
                if self.intent_withdrawn_before_dispatch(&session.record.generation_id, intent_id)? {
                    return self.emit_withdrawal_notice(session, event_id, idle, None).await;
                }
                return Ok(None);
            }
            let Some(event_id) = prompt_event_id(text) else {
                return Ok(None);
            };
            return self
                .emit_withdrawal_notice(session, event_id, idle, Some(intent_id))
                .await;
        }
        Ok(None)
    }

    async fn emit_withdrawal_notice(
        &self,
        session: &Session,
        event_id: &str,
        idle: bool,
        cancel_intent_id: Option<u64>,
    ) -> Result<Option<bool>> {
        let Some(event) = self.db.get_gatekeeper_event(event_id)? else {
            return Ok(None);
        };
        if event.disposition != Some(GatekeeperDisposition::QuestionWithdrawn) {
            return Ok(None);
        }
        self.observer.bind(None);
        let cancel_escalation = if let Some(intent_id) = cancel_intent_id.filter(|_| !idle) {
            self.cancel_intent(session, intent_id).await?
        } else {
            false
        };
        // Line 1 is a durable withdrawal identity so a restart's stale-prompt
        // filter keeps the notice (it is not an evaluating turn). Queue
        // acceptance is not by itself delivery across restarts; a notice
        // withdrawn before dispatch is replayed by the latest-intent branch in
        // `notify_withdrawal`.
        session
            .service
            .queue_engine_prompt(format!(
                "{WITHDRAWAL_HEADER}{event_id}\nGatekeeper event {event_id} is terminal: {}. Stop resolving this event; no further action is required.",
                event
                    .decision_summary
                    .as_deref()
                    .unwrap_or("question withdrawn: unknown reason"),
            ))
            .await?;
        Ok(Some(cancel_escalation))
    }

    pub(super) async fn deliver(&self, session: &Session, event: &GatekeeperEvent) -> Result<()> {
        let SyncSnapshot {
            start_brief_delivered,
            start_brief_intent_id,
            last_delivered_handoff_write_id: last_write_id,
            last_delivered_handoff_intent_id: last_handoff_intent_id,
            last_delivered_unreadable: last_unreadable,
        } = self.sync_state_for(session)?;
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let structured_enabled = self.structured_handoff_enabled();
        let mut structured_seed_after_queue: Option<(i64, String, i64)> = None;
        let mut structured_confirm_after_queue: Option<(
            boss_engine_storage_values::SharedFactCursor,
            boss_engine_storage_values::StructuredHandoffDelta,
        )> = None;
        if structured_enabled {
            match self.db.reconcile_v1_handoff_if_needed(now) {
                Ok(boss_work_db::V1ReconcileOutcome::SupersededByV1Write {
                    superseded_count,
                    new_carryover_write_id,
                }) => {
                    crate::audit::record_event(
                        "coordinator_facts_superseded_by_v1_write",
                        &serde_json::json!({
                            "superseded_count": superseded_count,
                            "new_carryover_write_id": new_carryover_write_id,
                            "consumer_id": boss_work_db::BG_COORDINATOR_CONSUMER_ID,
                        }),
                    );
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(
                        ?error,
                        "failed to reconcile v1 coordinator handoff before background turn"
                    );
                }
            }
        }
        let handoff_state = self.db.coordinator_handoff_state();

        let (start_brief, handoff_delta, next_write_id, next_unreadable) = if !start_brief_delivered {
            let (guidance, guidance_error) =
                crate::coordinator_guidance::load_session_start_guidance(&self.design_docs, &self.db, now).await;
            let (existing_notes, existing_notes_error) = match self.db.gatekeeper_notes() {
                Ok(notes) => (Some(notes), None),
                Err(error) => (None, Some(error.to_string())),
            };
            let structured_snapshot = if structured_enabled {
                self.db
                    .structured_handoff_snapshot(boss_work_db::MAIN_COORDINATOR_INSTANCE_ID, now)
                    .ok()
            } else {
                None
            };
            let brief = compose_bg_start_brief(
                BgStartBriefInputs::builder()
                    .state(&handoff_state)
                    .now_epoch_secs(now)
                    .guidance(&guidance)
                    .maybe_guidance_error(guidance_error.as_deref())
                    .notes_credential(&session.record.spawn_token)
                    .maybe_existing_notes(existing_notes.as_deref())
                    .maybe_existing_notes_error(existing_notes_error.as_deref())
                    .maybe_structured_handoff(structured_snapshot.as_ref())
                    .build(),
            );
            if let Some(snapshot) = &structured_snapshot {
                structured_seed_after_queue = Some((snapshot.current_seq, snapshot.active_carryover_write_id(), now));
            }
            let next_write_id = match &handoff_state {
                HandoffState::Present(handoff) => Some(handoff_write_marker(handoff)),
                HandoffState::Missing | HandoffState::Unreadable(_) => None,
            };
            let next_unreadable = match &handoff_state {
                HandoffState::Unreadable(error) => Some(error.clone()),
                HandoffState::Present(_) | HandoffState::Missing => None,
            };
            (Some(brief), None, next_write_id, next_unreadable)
        } else if structured_enabled {
            let existing_cursor = self
                .db
                .coordinator_fact_cursor(boss_work_db::BG_COORDINATOR_CONSUMER_ID, &session.record.generation_id)?;
            let mut delta_text = None;
            let mut next_unreadable = None;
            if let HandoffState::Unreadable(error) = &handoff_state {
                if last_unreadable.as_deref() != Some(error.as_str()) {
                    delta_text = compose_handoff_delta(&handoff_state, now);
                }
                next_unreadable = Some(error.clone());
            }
            match existing_cursor {
                None => {
                    if let Ok(snapshot) = self
                        .db
                        .structured_handoff_snapshot(boss_work_db::MAIN_COORDINATOR_INSTANCE_ID, now)
                    {
                        let carryover = (snapshot.v1_carryover_state
                            == boss_engine_storage_values::V1CarryoverState::Active)
                            .then_some(snapshot.v1_carryover.clone())
                            .flatten()
                            .map(boss_engine_storage_values::CarryoverDelta::Activated);
                        let synth = boss_engine_storage_values::StructuredHandoffDelta {
                            spawn_token: session.record.generation_id.clone(),
                            baseline_seq: 0,
                            new_seq: snapshot.current_seq,
                            baseline_carryover_write_id: String::new(),
                            new_carryover_write_id: snapshot.active_carryover_write_id(),
                            delivered_at: now,
                            changed_facts: snapshot.active_facts.clone(),
                            expired_facts: Vec::new(),
                            carryover,
                        };
                        if !synth.is_empty() {
                            let rendered =
                                crate::coordinator_handoff::compose_structured_handoff_delta(&synth, now, true);
                            delta_text = Some(match delta_text {
                                Some(prev) => format!("{prev}\n{rendered}"),
                                None => rendered,
                            });
                        }
                        structured_seed_after_queue =
                            Some((snapshot.current_seq, snapshot.active_carryover_write_id(), now));
                    }
                }
                Some(prev_cursor) => {
                    if let Some(delta) = self.db.pending_structured_handoff_delta(
                        boss_work_db::BG_COORDINATOR_CONSUMER_ID,
                        &session.record.generation_id,
                        now,
                    )? {
                        let rendered = crate::coordinator_handoff::compose_structured_handoff_delta(&delta, now, true);
                        delta_text = Some(match delta_text {
                            Some(prev) => format!("{prev}\n{rendered}"),
                            None => rendered,
                        });
                        structured_confirm_after_queue = Some((prev_cursor, delta));
                    }
                }
            }
            let next_write_id = match &handoff_state {
                HandoffState::Present(handoff) => Some(handoff_write_marker(handoff)),
                HandoffState::Missing | HandoffState::Unreadable(_) => last_write_id,
            };
            (None, delta_text, next_write_id, next_unreadable)
        } else {
            match &handoff_state {
                HandoffState::Present(handoff) => {
                    let marker = handoff_write_marker(handoff);
                    if last_unreadable.is_some() || last_write_id.as_deref() != Some(marker.as_str()) {
                        (None, compose_handoff_delta(&handoff_state, now), Some(marker), None)
                    } else {
                        (None, None, last_write_id, None)
                    }
                }
                HandoffState::Unreadable(error) => {
                    if last_unreadable.as_deref() != Some(error.as_str()) {
                        (
                            None,
                            compose_handoff_delta(&handoff_state, now),
                            last_write_id,
                            Some(error.clone()),
                        )
                    } else {
                        (None, None, last_write_id, last_unreadable)
                    }
                }
                HandoffState::Missing => (None, None, last_write_id, None),
            }
        };

        let prepared;
        let event = if event.trigger_kind == boss_protocol::GatekeeperTriggerKind::DeferredScope {
            let payload: serde_json::Value = serde_json::from_str(&event.original_payload_json)?;
            let url = payload["origin_pr_url"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("Deferred scope has no originating PR"))?;
            let evidence = match boss_github::pr_files::fetch_pr_view_json(url, DEFERRED_SCOPE_ORIGIN_PR_FIELDS).await {
                Ok(evidence) => evidence,
                Err(error) => {
                    tracing::warn!(event_id = %event.id, %error, "Deferred scope remains held: originating PR evidence unavailable");
                    self.promote(&event.id).await?;
                    return Ok(());
                }
            };
            prepared = self.db.attach_deferred_scope_evidence(
                &GatekeeperBinding {
                    event_id: event.id.clone(),
                    spawn_token: session.record.spawn_token.clone(),
                },
                &evidence,
            )?;
            &prepared
        } else {
            event
        };
        let fresh_fleet_event;
        let event = if boss_work_db::fleet_episodes::is_fleet_event(&event.id) {
            fresh_fleet_event = self.db.get_gatekeeper_event(&event.id)?;
            let Some(current) = fresh_fleet_event.as_ref().filter(|current| {
                current.state == GatekeeperEventState::Evaluating
                    && current.coordinator_spawn_token.as_deref() == Some(&session.record.spawn_token)
                    && self.sweep.is_feature_enabled_for_event(current)
            }) else {
                self.observer.bind(None);
                self.db.suppress_fleet_review(&event.id)?;
                return Ok(());
            };
            current
        } else {
            event
        };
        let prompt = compose_turn_prompt(&self.db, event, start_brief.as_deref(), handoff_delta.as_deref())?;
        self.observer.bind(Some(GatekeeperBinding {
            event_id: event.id.clone(),
            spawn_token: session.record.spawn_token.clone(),
        }));
        let intent_id = session.service.queue_engine_prompt(prompt).await?;
        let mut prev_cursor_to_save = None;
        if let Some((seq, carryover_id, delivered_at)) = structured_seed_after_queue
            && let Err(error) = self.db.seed_coordinator_fact_cursor(
                boss_work_db::BG_COORDINATOR_CONSUMER_ID,
                &session.record.generation_id,
                seq,
                &carryover_id,
                delivered_at,
            )
        {
            tracing::warn!(
                ?error,
                generation_id = %session.record.generation_id,
                "failed to seed background coordinator structured handoff cursor"
            );
        }
        if let Some((prev_cursor, delta)) = structured_confirm_after_queue {
            prev_cursor_to_save = Some(prev_cursor);
            if let Err(error) = self.db.confirm_structured_handoff_delta(
                boss_work_db::BG_COORDINATOR_CONSUMER_ID,
                &session.record.generation_id,
                delta.baseline_seq,
                delta.new_seq,
                &delta.baseline_carryover_write_id,
                &delta.new_carryover_write_id,
                delta.delivered_at,
            ) {
                tracing::warn!(
                    ?error,
                    generation_id = %session.record.generation_id,
                    "failed to advance background coordinator structured handoff cursor"
                );
            }
        }
        let next_brief_intent_id = if start_brief.is_some() {
            Some(intent_id)
        } else {
            start_brief_intent_id
        };
        let next_handoff_intent_id = if handoff_delta.is_some() || (start_brief.is_some() && next_write_id.is_some()) {
            Some(intent_id)
        } else {
            last_handoff_intent_id
        };

        {
            let mut state = self
                .handoff_sync
                .lock()
                .expect("background handoff sync mutex poisoned");
            state.generation_id = Some(session.record.generation_id.clone());
            state.start_brief_delivered = true;
            state.start_brief_intent_id = next_brief_intent_id;
            state.last_delivered_handoff_write_id = next_write_id.clone();
            state.last_delivered_handoff_intent_id = next_handoff_intent_id;
            state.last_delivered_unreadable = next_unreadable;
            if prev_cursor_to_save.is_some() || start_brief.is_some() || handoff_delta.is_some() {
                state.structured_prev_cursor = prev_cursor_to_save;
            }
        }
        if let Err(error) = self.db.record_bg_coordinator_handoff_sync(
            &session.record.generation_id,
            true,
            next_brief_intent_id,
            next_write_id.as_deref(),
            next_handoff_intent_id,
        ) {
            tracing::warn!(
                ?error,
                generation_id = %session.record.generation_id,
                "failed to persist background coordinator handoff sync marker"
            );
        }
        Ok(())
    }

    async fn requeue_after_session_end(&self, event_id: &str, reason: &str) -> Result<()> {
        if boss_work_db::fleet_episodes::is_fleet_event(event_id) {
            return self.db.requeue_fleet_review(event_id);
        }
        match self.db.requeue_evaluating_gatekeeper_event(event_id, reason)? {
            Some(GatekeeperSessionEndOutcome::Passthrough(summary)) => {
                self.sweep.notify_promoted(std::slice::from_ref(summary.as_ref())).await;
            }
            Some(GatekeeperSessionEndOutcome::Requeued { .. }) | None => {}
        }
        Ok(())
    }

    async fn promote(&self, event_id: &str) -> Result<()> {
        if boss_work_db::fleet_episodes::is_fleet_event(event_id) {
            return self.db.suppress_fleet_review(event_id);
        }
        if let Some(summary) = self
            .db
            .promote_gatekeeper_event_passthrough(event_id, GatekeeperDisposition::PassthroughUnavailable)?
        {
            self.sweep.notify_promoted(&[summary]).await;
        }
        Ok(())
    }

    fn within_post_resolution_grace(&self, event_id: &str) -> Result<bool> {
        let Some(event) = self.db.get_gatekeeper_event(event_id)? else {
            return Ok(false);
        };
        if event.state != GatekeeperEventState::Resolved
            || event.disposition == Some(GatekeeperDisposition::SupersededByOperator)
        {
            return Ok(false);
        }
        let Some(resolved_at) = event.resolved_at.as_deref().and_then(|ts| ts.parse::<i64>().ok()) else {
            return Ok(false);
        };
        let elapsed = boss_engine_utils::epoch_time::now_epoch_secs().saturating_sub(resolved_at);
        Ok(elapsed < POST_RESOLUTION_GRACE_SECS)
    }

    async fn cancel_intent(&self, session: &Session, intent_id: u64) -> Result<bool> {
        let cancelled = session.service.cancel_engine_prompt(intent_id).await?;
        if self.intent_withdrawn_before_dispatch(&session.record.generation_id, intent_id)? {
            // Hydrate in-memory state if this dispatcher has not yet delivered
            // on this generation (e.g. an adopted session whose queued intent
            // is cancelled before the first local `deliver()` call).
            let _ = self.sync_state_for(session)?;
            let (persist_update, cursor_rollback) = {
                let mut state = self
                    .handoff_sync
                    .lock()
                    .expect("background handoff sync mutex poisoned");
                if state.generation_id.as_deref() == Some(session.record.generation_id.as_str()) {
                    if state.start_brief_intent_id == Some(intent_id) {
                        state.start_brief_delivered = false;
                        state.start_brief_intent_id = None;
                        state.last_delivered_handoff_write_id = None;
                        state.last_delivered_handoff_intent_id = None;
                        state.last_delivered_unreadable = None;
                        state.structured_prev_cursor = None;
                        (Some((false, None, None, None)), Some(None))
                    } else if state.last_delivered_handoff_intent_id == Some(intent_id) {
                        let prev = state.structured_prev_cursor.take();
                        state.last_delivered_handoff_write_id = None;
                        state.last_delivered_handoff_intent_id = None;
                        state.last_delivered_unreadable = None;
                        (
                            Some((state.start_brief_delivered, state.start_brief_intent_id, None, None)),
                            Some(prev),
                        )
                    } else {
                        (None, None)
                    }
                } else {
                    (None, None)
                }
            };
            if let Some(rollback) = cursor_rollback
                && self.structured_handoff_enabled()
            {
                match rollback {
                    Some(prev) => {
                        let _ = self.db.seed_coordinator_fact_cursor(
                            &prev.consumer_id,
                            &prev.spawn_token,
                            prev.last_seen_seq,
                            &prev.last_seen_carryover_write_id,
                            prev.last_delivered_at,
                        );
                    }
                    None => self.reset_structured_cursor_to_empty(),
                }
            }
            if let Some((brief_delivered, brief_intent_id, write_id, handoff_intent_id)) = persist_update
                && let Err(error) = self.db.record_bg_coordinator_handoff_sync(
                    &session.record.generation_id,
                    brief_delivered,
                    brief_intent_id,
                    write_id,
                    handoff_intent_id,
                )
            {
                tracing::warn!(
                    ?error,
                    generation_id = %session.record.generation_id,
                    intent_id,
                    "failed to reset cancelled background coordinator handoff sync marker"
                );
            }
        }
        Ok(cancelled)
    }

    pub async fn cancel(&self, session: &Session, event_id: &str) -> Result<bool> {
        self.observer.unbind(event_id);
        match self.intent_for(session, event_id)? {
            Some(id) => self.cancel_intent(session, id).await,
            None => Ok(false),
        }
    }
}
