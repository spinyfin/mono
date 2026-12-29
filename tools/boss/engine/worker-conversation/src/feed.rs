//! One reading of a run's journal: the reducer, what has changed since the
//! last push, and the pages cut from it.

use std::collections::{BTreeSet, VecDeque};
use std::io;

use boss_agent_host::journal::scan_jsonl;
use boss_bedrock_throttle::ThrottleEvent;
use boss_engine_coordinator_chat::{ConversationReducer, CredentialRedactor, WireRecord};
use boss_engine_live_status_redact::redact_credentials;
use boss_protocol::{
    CoordinatorChatAgentStatus, CoordinatorChatInProgressMessage, CoordinatorChatItem, CoordinatorChatItemKind,
    CoordinatorChatPermissionResolution, CoordinatorChatToolStatus, WorkerConversationView,
};

use crate::rate_limit::RateLimits;
use crate::tail::{Chunk, LineTail};
use crate::translate::{Step, Translator};
use crate::{Limits, RunInfo, sanitize};

const SKIPPED: &str = "A record too large to show was left out of this conversation";
/// Bytes of one message or thought the reducer keeps. At four bytes a
/// character this is past what [`sanitize`] sends, so a credential cut here is
/// cut again before it leaves.
const MESSAGE_BYTES: usize = 4 * sanitize::PROMPT_CHARS;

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

/// The run's journal and its optional rate-limit sidecar.
struct Tails {
    journal: LineTail,
    sidecar: Option<LineTail>,
    /// Sidecar events newer than the journal records applied so far.
    pending: VecDeque<ThrottleEvent>,
    /// The sidecar had nothing more this refresh.
    drained: bool,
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
            tails: tails(&info),
            fold: fold(&info, limits),
            window: Window {
                limits,
                before_seq,
                dropped_older: false,
            },
            outbox: Outbox::default(),
            info,
        }
    }

    /// The latest lookup, with every credential seen so far.
    pub(crate) fn info(&self) -> &RunInfo {
        &self.info
    }

    /// Takes a fresh lookup of the run. A credential not seen before may
    /// already be in what was read, so the history is read again, as it is when
    /// the directory the files must stay inside changes. Earlier
    /// credentials stay redacted after a rotation.
    pub(crate) fn set_info(&mut self, mut info: RunInfo) {
        let added = info.secrets.iter().any(|secret| !self.info.secrets.contains(secret));
        let moved = info.root != self.info.root;
        for secret in &self.info.secrets {
            if !info.secrets.contains(secret) {
                info.secrets.push(secret.clone());
            }
        }
        // A request still waiting when the run ends was abandoned.
        if info.live != self.info.live && self.outbox.loaded {
            let waiting = self.fold.rate_limits.waiting_ids(self.fold.last_record_ts_ms);
            self.outbox.changed.extend(waiting);
        }
        self.info = info;
        if added || moved {
            self.restart();
        }
    }

    /// Forgets everything read and tells a follower to do the same. What the
    /// next [`Feed::refresh`] reads is pushed as changed.
    fn restart(&mut self) {
        self.tails = tails(&self.info);
        self.fold = fold(&self.info, self.window.limits);
        self.window.dropped_older = false;
        self.outbox.changed.clear();
        self.outbox.loaded = false;
        self.outbox.reset = true;
    }

    /// Whether items older than the ones held have been let go.
    pub(crate) fn dropped_older(&self) -> bool {
        self.window.dropped_older
    }

    /// Applies everything written since the last call.
    pub(crate) fn refresh(&mut self) -> io::Result<()> {
        // Either file being rewritten means a new reading of both.
        while !self.read_new()? {
            self.restart();
        }
        // History is read through a page, not pushed.
        self.outbox.loaded = true;
        Ok(())
    }

    /// Returns `false` when a file was rewritten under this reading.
    fn read_new(&mut self) -> io::Result<bool> {
        self.tails.drained = false;
        loop {
            match self.tails.journal.read()? {
                Chunk::Idle => break,
                Chunk::Replaced => return Ok(false),
                Chunk::TooLong => self.note_skipped(),
                Chunk::Lines(bytes) => {
                    for record in scan_jsonl::<WireRecord>(bytes.as_slice(), "worker journal")?.records {
                        // Events older than this record are placed before it.
                        if !self.observe_before(Some(record.ts_ms))? {
                            return Ok(false);
                        }
                        self.apply(record);
                    }
                    self.trim();
                }
            }
        }
        self.observe_before(None)
    }

    /// Folds in the sidecar events older than `ts_ms`, or all of them, reading
    /// only as much of the sidecar as that takes. Returns `false` when the
    /// sidecar was rewritten.
    fn observe_before(&mut self, ts_ms: Option<u64>) -> io::Result<bool> {
        let Some(sidecar) = self.tails.sidecar.as_mut() else {
            self.tails.drained = true;
            return Ok(true);
        };
        loop {
            let Some(event) = self.tails.pending.front() else {
                if self.tails.drained {
                    return Ok(true);
                }
                match sidecar.read()? {
                    Chunk::Idle => self.tails.drained = true,
                    Chunk::Replaced => return Ok(false),
                    // A sidecar line is one small event; a huge one is damage.
                    Chunk::TooLong => {}
                    Chunk::Lines(bytes) => self
                        .tails
                        .pending
                        .extend(String::from_utf8_lossy(&bytes).lines().filter_map(ThrottleEvent::parse)),
                }
                continue;
            };
            if ts_ms.is_some_and(|before| u64::try_from(event.ts_ms).unwrap_or(0) >= before) {
                return Ok(true);
            }
            let Some(event) = self.tails.pending.pop_front() else {
                return Ok(true);
            };
            // A page of older history takes no notice that belongs after it.
            let last_seq = self.fold.reducer.state().last_seq;
            let new_calls = self.window.before_seq.is_none_or(|before| last_seq < before);
            let observed = self.fold.rate_limits.observe(&event, new_calls);
            self.window.dropped_older |= observed.evicted;
            if self.outbox.loaded {
                self.outbox.changed.extend(observed.changed);
            }
        }
    }

    /// Says in the conversation that an over-long record was left out of it.
    fn note_skipped(&mut self) {
        let seq = self.fold.reducer.state().last_seq + 1;
        let notice = self.fold.translator.notice(seq, self.fold.last_record_ts_ms, SKIPPED);
        self.apply(notice);
    }

    fn apply(&mut self, record: WireRecord) {
        let previous_seq = self.fold.reducer.state().last_seq;
        self.fold.rate_limits.anchor(record.ts_ms, previous_seq);
        if self.outbox.loaded {
            let lapsed = self.fold.rate_limits.lapsed(self.fold.last_record_ts_ms, record.ts_ms);
            self.outbox.changed.extend(lapsed);
        }
        self.fold.last_record_ts_ms = record.ts_ms;
        for step in self.fold.translator.translate(record) {
            match step {
                Step::Intent(intent) => {
                    self.fold.reducer.apply_intent_record(&intent);
                }
                Step::Wire(record) => {
                    let delta = self.fold.reducer.apply_record(&record);
                    if self.outbox.loaded {
                        self.outbox.changed.extend(delta.upserted_item_ids);
                    }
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
        items.extend(self.rate_limit_items());
        items.sort_by_key(|item| item.seq);
        items.retain(|item| before_seq.is_none_or(|before| item.seq < before));
        let view = WorkerConversationView {
            in_progress: before_seq.is_none().then(|| self.in_progress()).flatten(),
            ..self.status()
        };
        let mut page: Vec<CoordinatorChatItem> = Vec::new();
        let mut bytes = size(serde_json::to_vec(&view));
        let mut has_older = self.window.dropped_older;
        for item in items.into_iter().rev() {
            let full = page.len() >= limit || bytes >= self.window.limits.page_bytes;
            if full && page.last().is_some_and(|last| last.seq != item.seq) {
                has_older = true;
                break;
            }
            let item = sanitize::item(item);
            bytes += size(serde_json::to_vec(&item));
            page.push(item);
        }
        page.reverse();
        WorkerConversationView {
            items: page,
            has_older,
            ..view
        }
    }

    /// What changed since the last call, split to bound each message.
    pub(crate) fn updates(&mut self) -> Vec<WorkerConversationView> {
        let changed = std::mem::take(&mut self.outbox.changed);
        let mut items: Vec<CoordinatorChatItem> = self
            .rate_limit_items()
            // A reset replaces everything the viewer holds.
            .filter(|item| self.outbox.reset || changed.contains(&item.id))
            .collect();
        if self.outbox.reset {
            items.extend_from_slice(self.fold.reducer.items());
        } else {
            items.extend(
                changed
                    .iter()
                    .filter_map(|id| self.fold.reducer.item_by_id(id))
                    .cloned(),
            );
        }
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
        let mut bytes = size(serde_json::to_vec(&now));
        for item in items.into_iter().map(sanitize::item) {
            if bytes >= self.window.limits.page_bytes && views.last().is_some_and(|view| !view.items.is_empty()) {
                views.push(WorkerConversationView {
                    reset: false,
                    ..now.clone()
                });
                bytes = size(serde_json::to_vec(&now));
            }
            bytes += size(serde_json::to_vec(&item));
            if let Some(view) = views.last_mut() {
                view.items.push(item);
            }
        }
        views
    }

    /// A view with everything but its items.
    fn status(&self) -> WorkerConversationView {
        let mut state = self.fold.reducer.state().clone();
        match self.waiting_since() {
            Some(since) => {
                if let Some(retry) = self.fold.rate_limits.waiting(since) {
                    state.api_retry = Some(retry);
                }
            }
            None => state.api_retry = None,
        }
        WorkerConversationView {
            state: sanitize::state(state),
            run_status: Some(self.info.status.clone()),
            ..Default::default()
        }
    }

    /// A retry can only still be waiting in a live run, and only if nothing
    /// has reached the journal since its `429`.
    fn waiting_since(&self) -> Option<u64> {
        self.info.live.then_some(self.fold.last_record_ts_ms)
    }

    fn rate_limit_items(&self) -> impl Iterator<Item = CoordinatorChatItem> + '_ {
        self.fold
            .rate_limits
            .items(self.fold.reducer.state().last_seq, self.waiting_since())
    }

    fn in_progress(&self) -> Option<CoordinatorChatInProgressMessage> {
        self.fold.reducer.in_progress_message().map(|mut message| {
            message.text = sanitize::text(&message.text, sanitize::TEXT_CHARS);
            message
        })
    }
}

fn tails(info: &RunInfo) -> Tails {
    Tails {
        journal: LineTail::new(info.journal.clone(), info.root.clone()),
        sidecar: info
            .throttle_events
            .clone()
            .map(|path| LineTail::new(path, info.root.clone())),
        pending: VecDeque::new(),
        drained: false,
    }
}

fn fold(info: &RunInfo, limits: Limits) -> Fold {
    let redactor = CredentialRedactor::from_secrets(info.secrets.iter().cloned());
    Fold {
        reducer: ConversationReducer::new(redactor)
            .with_message_byte_limit(MESSAGE_BYTES)
            .with_scrubber(redact_credentials),
        translator: Translator::default(),
        // Enough that a call evicted from them is older than any full page.
        rate_limits: RateLimits::keeping(limits.max_page_items + 1),
        last_record_ts_ms: 0,
    }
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

/// Bytes of a value once serialized.
fn size(json: serde_json::Result<Vec<u8>>) -> usize {
    json.map_or(0, |json| json.len())
}
