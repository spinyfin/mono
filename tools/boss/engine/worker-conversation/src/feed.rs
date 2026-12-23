//! One reading of a run's journal: the reducer, what has changed since the
//! last push, and the pages cut from it.

use std::collections::BTreeSet;
use std::io;

use boss_agent_host::journal::scan_jsonl;
use boss_bedrock_throttle::ThrottleEvent;
use boss_engine_coordinator_chat::{ConversationReducer, CredentialRedactor, WireRecord};
use boss_protocol::{
    CoordinatorChatAgentStatus, CoordinatorChatInProgressMessage, CoordinatorChatItem, CoordinatorChatItemKind,
    CoordinatorChatPermissionResolution, CoordinatorChatToolStatus, WorkerConversationView,
};

use crate::rate_limit::RateLimits;
use crate::tail::{Chunk, LineTail};
use crate::translate::{Step, Translator};
use crate::{Limits, RunInfo, sanitize};

const SIDECAR: &str = "throttle-events.jsonl";

pub(crate) struct Feed {
    info: RunInfo,
    window: Window,
    tails: Tails,
    fold: Fold,
    outbox: Outbox,
}

/// Which part of the history this reading holds.
struct Window {
    limits: Limits,
    /// Set when this reading serves one page of older history.
    before_seq: Option<u64>,
    dropped_older: bool,
}

/// The run's journal and its rate-limit sidecar.
struct Tails {
    journal: LineTail,
    sidecar: LineTail,
}

/// Everything derived from the lines read so far.
struct Fold {
    reducer: ConversationReducer,
    translator: Translator,
    rate_limits: RateLimits,
    last_record_ts_ms: u64,
}

/// What a follower has not been told yet.
#[derive(Default)]
struct Outbox {
    loaded: bool,
    /// Items changed since the last [`Feed::updates`].
    changed: BTreeSet<String>,
    reset: bool,
    pushed: Option<WorkerConversationView>,
}

impl Feed {
    pub(crate) fn new(info: RunInfo, limits: Limits, before_seq: Option<u64>) -> Self {
        Self {
            tails: Tails {
                journal: LineTail::new(info.journal.clone()),
                sidecar: LineTail::new(info.journal.with_file_name(SIDECAR)),
            },
            fold: Fold {
                reducer: reducer(&info),
                translator: Translator::default(),
                rate_limits: RateLimits::default(),
                last_record_ts_ms: 0,
            },
            window: Window {
                limits,
                before_seq,
                dropped_older: false,
            },
            outbox: Outbox::default(),
            info,
        }
    }

    pub(crate) fn set_info(&mut self, info: RunInfo) {
        self.info = info;
    }

    /// Whether items older than the ones held have been let go.
    pub(crate) fn dropped_older(&self) -> bool {
        self.window.dropped_older
    }

    /// Applies everything written since the last call.
    pub(crate) fn refresh(&mut self) -> io::Result<()> {
        // The sidecar first, so its events can be placed among the records.
        loop {
            match self.tails.sidecar.read()? {
                Chunk::Idle => break,
                Chunk::Replaced => self.fold.rate_limits = RateLimits::default(),
                Chunk::Lines(bytes) => {
                    for line in String::from_utf8_lossy(&bytes).lines() {
                        if let Some(event) = ThrottleEvent::parse(line) {
                            self.outbox.changed.extend(self.fold.rate_limits.observe(&event));
                        }
                    }
                }
            }
        }
        loop {
            match self.tails.journal.read()? {
                Chunk::Idle => break,
                Chunk::Replaced => {
                    // A new agent host, numbering from 1 again.
                    self.fold.reducer = reducer(&self.info);
                    self.fold.translator = Translator::default();
                    self.window.dropped_older = false;
                    self.outbox.changed.clear();
                    self.outbox.reset = true;
                }
                Chunk::Lines(bytes) => {
                    for record in scan_jsonl::<WireRecord>(bytes.as_slice(), "worker journal")?.records {
                        self.apply(record);
                    }
                    self.trim();
                }
            }
        }
        // History is read through a page, not pushed.
        if !std::mem::replace(&mut self.outbox.loaded, true) {
            self.outbox.changed.clear();
        }
        Ok(())
    }

    fn apply(&mut self, record: WireRecord) {
        let previous_seq = self.fold.reducer.state().last_seq;
        self.fold.rate_limits.anchor(record.ts_ms, previous_seq);
        self.fold.last_record_ts_ms = record.ts_ms;
        for step in self.fold.translator.translate(record) {
            match step {
                Step::Intent(intent) => {
                    self.fold.reducer.apply_intent_record(&intent);
                }
                Step::Wire(record) => {
                    let delta = self.fold.reducer.apply_record(&record);
                    self.outbox.changed.extend(delta.upserted_item_ids);
                }
            }
        }
    }

    /// Bounds memory: finished items go, oldest first.
    fn trim(&mut self) {
        if let Some(before) = self.window.before_seq {
            self.fold
                .reducer
                .retain_items(|item| item.seq < before || unfinished(item));
        }
        let mut excess = self
            .fold
            .reducer
            .items()
            .len()
            .saturating_sub(self.window.limits.window_items);
        if excess > 0 {
            let dropped = self.fold.reducer.retain_items(|item| {
                let drop = excess > 0 && !unfinished(item);
                excess -= usize::from(drop);
                !drop
            });
            self.window.dropped_older |= dropped > 0;
        }
    }

    /// Whether the run has written anything.
    pub(crate) fn is_empty(&self) -> bool {
        self.fold.reducer.state().last_seq == 0
    }

    /// The newest `limit` items older than `before_seq`, in `seq` order. Items
    /// sharing a `seq` stay on one page, so paging by `seq` skips nothing.
    pub(crate) fn page(&self, before_seq: Option<u64>, limit: usize) -> WorkerConversationView {
        let mut items: Vec<CoordinatorChatItem> = self.fold.reducer.items().to_vec();
        items.extend(self.fold.rate_limits.items(self.fold.reducer.state().last_seq));
        items.sort_by_key(|item| item.seq);
        items.retain(|item| before_seq.is_none_or(|before| item.seq < before));
        let mut page: Vec<CoordinatorChatItem> = Vec::new();
        let mut bytes = 0;
        let mut has_older = self.window.dropped_older;
        for item in items.into_iter().rev() {
            let full = page.len() >= limit || bytes >= self.window.limits.page_bytes;
            if full && page.last().is_some_and(|last| last.seq != item.seq) {
                has_older = true;
                break;
            }
            let item = sanitize::item(item);
            bytes += size(&item);
            page.push(item);
        }
        page.reverse();
        WorkerConversationView {
            items: page,
            has_older,
            in_progress: before_seq.is_none().then(|| self.in_progress()).flatten(),
            ..self.status()
        }
    }

    /// What changed since the last call, split to bound each message.
    pub(crate) fn updates(&mut self) -> Vec<WorkerConversationView> {
        let changed = std::mem::take(&mut self.outbox.changed);
        let mut items: Vec<CoordinatorChatItem> = self
            .fold
            .rate_limits
            .items(self.fold.reducer.state().last_seq)
            .filter(|item| changed.contains(&item.id))
            .collect();
        items.extend(
            changed
                .iter()
                .filter_map(|id| self.fold.reducer.item_by_id(id))
                .cloned(),
        );
        items.sort_by_key(|item| item.seq);
        let now = WorkerConversationView {
            in_progress: self.in_progress(),
            reset: self.outbox.reset,
            ..self.status()
        };
        if items.is_empty() && self.outbox.pushed.as_ref() == Some(&now) {
            return Vec::new();
        }
        self.outbox.reset = false;
        self.outbox.pushed = Some(WorkerConversationView {
            reset: false,
            ..now.clone()
        });
        let mut views = vec![now.clone()];
        let mut bytes = 0;
        for item in items.into_iter().map(sanitize::item) {
            if bytes >= self.window.limits.page_bytes {
                views.push(WorkerConversationView {
                    reset: false,
                    ..now.clone()
                });
                bytes = 0;
            }
            bytes += size(&item);
            if let Some(view) = views.last_mut() {
                view.items.push(item);
            }
        }
        views
    }

    /// A view with everything but its items.
    fn status(&self) -> WorkerConversationView {
        let mut state = self.fold.reducer.state().clone();
        if self.info.live {
            if let Some(retry) = self.fold.rate_limits.waiting(self.fold.last_record_ts_ms) {
                state.api_retry = Some(retry);
            }
        } else {
            state.api_retry = None;
        }
        WorkerConversationView {
            state,
            run_status: Some(self.info.status.clone()),
            ..Default::default()
        }
    }

    fn in_progress(&self) -> Option<CoordinatorChatInProgressMessage> {
        self.fold.reducer.in_progress_message().map(|mut message| {
            message.text = sanitize::text(&message.text, sanitize::TEXT_CHARS);
            message
        })
    }
}

fn reducer(info: &RunInfo) -> ConversationReducer {
    ConversationReducer::new(CredentialRedactor::from_secrets(info.secrets.iter().cloned()))
}

/// Items a later record still updates.
fn unfinished(item: &CoordinatorChatItem) -> bool {
    match &item.kind {
        CoordinatorChatItemKind::ToolCall(tool) => matches!(
            tool.status,
            CoordinatorChatToolStatus::Pending | CoordinatorChatToolStatus::InProgress
        ),
        CoordinatorChatItemKind::Agent(agent) => agent.status == CoordinatorChatAgentStatus::Running,
        CoordinatorChatItemKind::PermissionRequest(permission) => {
            permission.resolution == CoordinatorChatPermissionResolution::Pending
        }
        _ => false,
    }
}

fn size(item: &CoordinatorChatItem) -> usize {
    serde_json::to_vec(item).map_or(0, |bytes| bytes.len())
}
