//! Wires [`boss_engine_worker_conversation`] to the engine: how a run is looked
//! up, who may read it, and where its updates go.
//!
//! Sending to the worker and interrupting it use the existing `ProbeRun` and
//! `InterruptWorkerPane` requests.

use std::sync::Weak;

use boss_engine_driver::PaneConversation;
use boss_engine_worker_conversation::{
    ConversationHub, RunInfo, RunSource, ViewSink, read_launch_credential, unavailable,
};
use boss_feature_flags::WORKER_CONVERSATION_FEED_FLAG;
use boss_protocol::{LiveWorkerState, WorkerConversationView, worker_conversation_topic};

use super::*;

pub(super) type Conversations = ConversationHub<Runs>;

const DISABLED: &str = "the worker conversation view is turned off (worker_conversation_feed)";

pub(super) struct Runs {
    work_db: Arc<WorkDb>,
}

impl RunSource for Runs {
    fn lookup(&self, run_id: &str) -> Result<RunInfo, String> {
        let execution = self
            .work_db
            .get_execution(run_id)
            .map_err(|_| format!("no run {run_id}"))?;
        let driver = boss_engine_completion::driver_transcript::driver_for_spawned_execution(&self.work_db, run_id);
        let conversation = driver.as_ref().and_then(|driver| driver.pane_conversation(run_id));
        match conversation {
            Some(PaneConversation::ConversationFeed {
                journal: Some(journal),
                throttle_events: Some(throttle_events),
                launch_credential,
            }) => Ok(RunInfo::builder()
                .journal(journal)
                .throttle_events(throttle_events)
                .maybe_root(
                    driver
                        .map(|driver| driver.transcript_containment_root(run_id))
                        .transpose()
                        .map_err(|_| "this run's conversation cannot be located".to_owned())?
                        .flatten(),
                )
                .status(execution.status.as_str())
                .live(!execution.status.is_terminal())
                // The one the run started with, and the current one in case
                // the run has seen it since.
                .secrets(
                    launch_credential
                        .and_then(|path| read_launch_credential(&path))
                        .into_iter()
                        .chain(boss_engine_driver::read_bedrock_bearer_token())
                        .collect(),
                )
                .build()),
            Some(PaneConversation::TerminalInterface) => {
                Err("this run's pane shows the agent's own terminal interface".to_owned())
            }
            _ => Err("this run's conversation cannot be located".to_owned()),
        }
    }
}

fn hub(server_state: &ServerState) -> &Arc<Conversations> {
    server_state.pane.conversations.get_or_init(|| {
        let runs = Runs {
            work_db: server_state.work_db.clone(),
        };
        Arc::new(ConversationHub::new(runs, Default::default()))
    })
}

struct Subscribers(Weak<ServerState>);

impl ViewSink for Subscribers {
    async fn watched(&self, run_id: &str) -> bool {
        let Some(server_state) = self.0.upgrade() else {
            return false;
        };
        server_state.feature_flags.is_enabled(WORKER_CONVERSATION_FEED_FLAG)
            && server_state
                .topic_broker
                .has_subscribers(&worker_conversation_topic(run_id))
                .await
    }

    async fn publish(&self, run_id: &str, view: WorkerConversationView) {
        let Some(server_state) = self.0.upgrade() else {
            return;
        };
        let topic = worker_conversation_topic(run_id);
        let event = FrontendEvent::TopicEvent {
            topic: topic.clone(),
            revision: server_state.current_work_revision(),
            origin_session_id: String::new(),
            origin_request_id: None,
            event: TopicEventPayload::WorkerConversation {
                run_id: run_id.to_owned(),
                view: Box::new(view),
            },
        };
        server_state
            .topic_broker
            .publish(&topic, FrontendEventEnvelope::push(event))
            .await;
    }
}

/// Registration records which panes the feed serves; with the feed switched off
/// every pane keeps its terminal.
pub(super) fn apply_feed_switch(server_state: &ServerState, states: &mut [LiveWorkerState]) {
    if !server_state.feature_flags.is_enabled(WORKER_CONVERSATION_FEED_FLAG) {
        for state in states {
            state.conversation_feed = false;
        }
    }
}

/// Starts live updates for a run a session has just subscribed to.
pub(super) fn follow(server_state: &Arc<ServerState>, run_id: &str) {
    if server_state.feature_flags.is_enabled(WORKER_CONVERSATION_FEED_FLAG) {
        hub(server_state).follow(run_id, Subscribers(Arc::downgrade(server_state)));
    }
}

pub(super) async fn handle_worker_conversation(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        sink,
        session_id,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::WorkerConversation {
        run_id,
        before_seq,
        limit,
    } = req
    else {
        unreachable!()
    };
    if !coordinator_chat::is_app_session(&server_state, &session_id).await {
        let message = "only the app session may read a worker conversation".to_owned();
        send_response(&sink, &request_id, FrontendEvent::Error { message });
        return;
    }
    // Reading a long journal must not hold up this connection's other requests.
    tokio::spawn(async move {
        let view = if server_state.feature_flags.is_enabled(WORKER_CONVERSATION_FEED_FLAG) {
            hub(&server_state).page(&run_id, before_seq, limit).await
        } else {
            unavailable(DISABLED)
        };
        send_response(
            &sink,
            &request_id,
            FrontendEvent::WorkerConversation {
                run_id,
                view: Box::new(view),
            },
        );
    });
}
