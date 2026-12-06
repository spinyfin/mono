use std::sync::{Arc, Mutex};

use anyhow::Result;
use boss_engine_coordinator_chat::{IntentRecordKind, read_intent_file_if_exists};
use boss_engine_design_docs::DesignDocsService;
use boss_engine_storage_values::HandoffState;
use boss_protocol::{GatekeeperDisposition, GatekeeperEvent, GatekeeperEventState};
use boss_work_db::gatekeeper_guard::GatekeeperBinding;

pub use super::prompt::prompt_event_id;
use super::{
    BgCoordinatorObserver,
    lifecycle::Session,
    prompt::{
        BgStartBriefInputs, compose_bg_start_brief, compose_handoff_delta, compose_turn_prompt, handoff_write_marker,
    },
};
use crate::work::WorkDb;

pub(crate) const POST_RESOLUTION_GRACE_SECS: i64 = 15;

pub fn compose_prompt(db: &WorkDb, event: &GatekeeperEvent) -> Result<String> {
    compose_turn_prompt(db, event, None, None)
}

#[derive(Default)]
struct HandoffSyncState {
    generation_id: Option<String>,
    start_brief_delivered: bool,
    last_delivered_handoff_write_id: Option<String>,
    last_delivered_unreadable: Option<String>,
}

#[derive(bon::Builder)]
pub struct BgCoordinatorDispatcher {
    pub db: Arc<WorkDb>,
    pub observer: Arc<dyn BgCoordinatorObserver>,
    pub generations: std::path::PathBuf,
    pub sweep: Arc<crate::gatekeeper_timeout_sweep::GatekeeperTimeoutSweep>,
    pub design_docs: Option<Arc<DesignDocsService>>,
    #[builder(skip)]
    handoff_sync: Mutex<HandoffSyncState>,
}

impl BgCoordinatorDispatcher {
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

    fn has_prior_intent(&self, session: &Session) -> Result<bool> {
        let generation = boss_engine_coordinator_chat::GenerationStore::new(self.generations.clone())
            .open(&session.record.generation_id)?;
        Ok(read_intent_file_if_exists(&generation.intent_path())?
            .into_iter()
            .any(|record| matches!(record.kind, IntentRecordKind::Queued { .. })))
    }

    fn sync_state_for(&self, session: &Session) -> Result<(bool, Option<String>, Option<String>)> {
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
            let prior_intent = self.has_prior_intent(session).unwrap_or(false);
            let start_brief_delivered = persisted.as_ref().is_some_and(|record| record.start_brief_delivered)
                || session.record.start_brief_delivered
                || prior_intent;
            let last_write_id = persisted
                .and_then(|record| record.last_delivered_handoff_write_id)
                .or_else(|| session.record.last_delivered_handoff_write_id.clone());
            let mut state = self
                .handoff_sync
                .lock()
                .expect("background handoff sync mutex poisoned");
            state.generation_id = Some(session.record.generation_id.clone());
            state.start_brief_delivered = start_brief_delivered;
            state.last_delivered_handoff_write_id = last_write_id;
            state.last_delivered_unreadable = None;
        }
        let state = self
            .handoff_sync
            .lock()
            .expect("background handoff sync mutex poisoned");
        Ok((
            state.start_brief_delivered,
            state.last_delivered_handoff_write_id.clone(),
            state.last_delivered_unreadable.clone(),
        ))
    }

    async fn load_guidance(
        &self,
        now_epoch_secs: i64,
    ) -> (Vec<boss_protocol::CoordinatorGuidanceView>, Option<String>) {
        let products = match crate::coordinator_guidance::guidance_products(&self.db) {
            Ok(products) => products,
            Err(error) => {
                tracing::error!(
                    error = %format!("{error:#}"),
                    "bg_coordinator guidance: could not list products"
                );
                return (Vec::new(), Some(format!("{error:#}")));
            }
        };
        let design_docs = self
            .design_docs
            .clone()
            .unwrap_or_else(|| Arc::new(DesignDocsService::new(self.generations.join("docs-cache"))));
        let guidance = crate::coordinator_guidance::load_product_guidance(
            &design_docs,
            &self.db,
            &products,
            crate::coordinator_guidance::SESSION_START_FETCH_BUDGET,
            now_epoch_secs,
        )
        .await;
        (guidance, None)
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
        let events = self.db.active_bg_coordinator_events()?;
        let idle = session.service.is_idle().await?;
        for event in events
            .iter()
            .filter(|event| event.state == GatekeeperEventState::Evaluating)
        {
            if event.coordinator_spawn_token.as_deref() != Some(&session.record.spawn_token) {
                self.promote(&event.id).await?;
                continue;
            }
            if !idle {
                return Ok(false);
            }
            if self.intent_for(session, &event.id)?.is_some() {
                // The adapter finished without a terminal resolution. Never
                // replay the completed mutation turn just to obtain an answer.
                self.observer.bind(None);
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
                if let IntentRecordKind::Queued { intent_id, text, .. } = record.kind
                    && let Some(event_id) = prompt_event_id(&text)
                {
                    if self.within_post_resolution_grace(event_id)? {
                        return Ok(false);
                    }
                    return Ok(session.service.cancel_engine_prompt(intent_id).await?);
                }
            }
            return Ok(false);
        }
        self.observer.bind(None);
        if let Some(event) = events.iter().find(|event| event.state == GatekeeperEventState::Queued)
            && let Some(claimed) = self
                .db
                .mark_gatekeeper_event_evaluating(&event.id, Some(&session.record.spawn_token))?
        {
            self.deliver(session, &claimed).await?;
        }
        Ok(false)
    }

    async fn deliver(&self, session: &Session, event: &GatekeeperEvent) -> Result<()> {
        let (start_brief_delivered, last_write_id, last_unreadable) = self.sync_state_for(session)?;
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let handoff_state = self.db.coordinator_handoff_state();

        let (start_brief, handoff_delta, next_write_id, next_unreadable) = if !start_brief_delivered {
            let (guidance, guidance_error) = self.load_guidance(now).await;
            let brief = compose_bg_start_brief(
                BgStartBriefInputs::builder()
                    .state(&handoff_state)
                    .now_epoch_secs(now)
                    .guidance(&guidance)
                    .maybe_guidance_error(guidance_error.as_deref())
                    .notes_credential(&session.record.spawn_token)
                    .build(),
            );
            let next_write_id = match &handoff_state {
                HandoffState::Present(handoff) => Some(handoff_write_marker(handoff)),
                HandoffState::Missing | HandoffState::Unreadable(_) => None,
            };
            let next_unreadable = match &handoff_state {
                HandoffState::Unreadable(error) => Some(error.clone()),
                HandoffState::Present(_) | HandoffState::Missing => None,
            };
            (Some(brief), None, next_write_id, next_unreadable)
        } else {
            match &handoff_state {
                HandoffState::Present(handoff) => {
                    let marker = handoff_write_marker(handoff);
                    if last_write_id.as_deref() != Some(marker.as_str()) {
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

        let prompt = compose_turn_prompt(&self.db, event, start_brief.as_deref(), handoff_delta.as_deref())?;
        self.observer.bind(Some(GatekeeperBinding {
            event_id: event.id.clone(),
            spawn_token: session.record.spawn_token.clone(),
        }));
        session.service.queue_engine_prompt(prompt).await?;

        {
            let mut state = self
                .handoff_sync
                .lock()
                .expect("background handoff sync mutex poisoned");
            state.generation_id = Some(session.record.generation_id.clone());
            state.start_brief_delivered = true;
            state.last_delivered_handoff_write_id = next_write_id.clone();
            state.last_delivered_unreadable = next_unreadable;
        }
        if let Err(error) =
            self.db
                .record_bg_coordinator_handoff_sync(&session.record.generation_id, true, next_write_id.as_deref())
        {
            tracing::warn!(
                ?error,
                generation_id = %session.record.generation_id,
                "failed to persist background coordinator handoff sync marker"
            );
        }
        Ok(())
    }

    async fn promote(&self, event_id: &str) -> Result<()> {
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

    pub async fn cancel(&self, session: &Session, event_id: &str) -> Result<bool> {
        self.observer.unbind(event_id);
        match self.intent_for(session, event_id)? {
            Some(id) => Ok(session.service.cancel_engine_prompt(id).await?),
            None => Ok(false),
        }
    }
}
