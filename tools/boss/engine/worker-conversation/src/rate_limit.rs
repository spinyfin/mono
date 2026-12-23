//! Bedrock `429` retries, which happen below ACP and so are not in the journal.
//! The runtime plugin records them in a sidecar beside it.

use boss_bedrock_throttle::ThrottleEvent;
use boss_protocol::{
    CoordinatorChatApiRetry, CoordinatorChatItem, CoordinatorChatItemKind, CoordinatorChatNoticeItem,
    CoordinatorChatNoticeKind,
};

/// Retries the Bedrock plugin makes before giving up.
const MAX_RETRIES: u64 = 6;
const RATE_LIMITED: &str = "Rate limited by Bedrock (HTTP 429)";

/// One request that was throttled at least once.
struct Call {
    id: String,
    first_ts_ms: u64,
    /// The journal record the notice follows.
    anchor_seq: Option<u64>,
    attempts: u64,
    latest: Response,
}

/// The newest response to a throttled request.
#[derive(Default)]
struct Response {
    ts_ms: u64,
    backoff_ms: u64,
    recovered: bool,
}

pub(crate) struct RateLimits {
    calls: Vec<Call>,
    /// Throttled requests kept, newest first to stay.
    keep: usize,
}

/// What one sidecar event did.
#[derive(Default)]
pub(crate) struct Observed {
    /// The id of the notice that changed.
    pub(crate) changed: Option<String>,
    /// An older notice was let go.
    pub(crate) evicted: bool,
}

impl RateLimits {
    pub(crate) fn keeping(keep: usize) -> Self {
        Self {
            calls: Vec::new(),
            keep,
        }
    }

    /// `new_calls` is `false` when a request first throttled now would belong
    /// after the history being read.
    pub(crate) fn observe(&mut self, event: &ThrottleEvent, new_calls: bool) -> Observed {
        let ts_ms = u64::try_from(event.ts_ms).unwrap_or(0);
        let throttled = event.status == 429;
        let mut evicted = false;
        let open = self
            .calls
            .iter()
            .rposition(|call| call.id == event.call_id && !call.latest.recovered);
        let index = match open {
            Some(index) => index,
            None if throttled && new_calls => {
                if self.calls.len() >= self.keep {
                    self.calls.remove(0);
                    evicted = true;
                }
                self.calls.push(Call {
                    id: event.call_id.clone(),
                    first_ts_ms: ts_ms,
                    anchor_seq: None,
                    attempts: 0,
                    latest: Response::default(),
                });
                self.calls.len() - 1
            }
            None => return Observed::default(),
        };
        let call = &mut self.calls[index];
        call.attempts += u64::from(throttled);
        call.latest = Response {
            ts_ms,
            backoff_ms: event.backoff_ms,
            recovered: !throttled,
        };
        Observed {
            changed: Some(notice_id(&call.id)),
            evicted,
        }
    }

    /// Called before the journal record at `ts_ms` is applied, with the
    /// sequence number of the record before it.
    pub(crate) fn anchor(&mut self, ts_ms: u64, previous_seq: u64) {
        for call in &mut self.calls {
            if call.anchor_seq.is_none() && call.first_ts_ms < ts_ms {
                call.anchor_seq = Some(previous_seq);
            }
        }
    }

    /// The newest backoff still being waited out, when nothing has reached the
    /// journal since. Each request waits on its own.
    pub(crate) fn waiting(&self, last_record_ts_ms: u64) -> Option<CoordinatorChatApiRetry> {
        let outstanding = self.calls.iter().filter(|call| {
            !call.latest.recovered && call.latest.backoff_ms > 0 && call.latest.ts_ms >= last_record_ts_ms
        });
        outstanding
            .max_by_key(|call| call.latest.ts_ms)
            .map(|call| CoordinatorChatApiRetry {
                attempt: call.attempts,
                max_retries: MAX_RETRIES,
                retry_delay_ms: call.latest.backoff_ms,
                message: RATE_LIMITED.to_owned(),
            })
    }

    /// Notices, placed after the last record when not yet anchored.
    pub(crate) fn items(&self, last_seq: u64) -> impl Iterator<Item = CoordinatorChatItem> + '_ {
        self.calls.iter().map(move |call| {
            let attempts = call.attempts;
            let outcome = if call.latest.recovered {
                format!("succeeded after {attempts} rate-limited attempt(s)")
            } else if call.latest.backoff_ms == 0 {
                format!("gave up after {attempts} rate-limited attempt(s)")
            } else {
                let seconds = call.latest.backoff_ms as f64 / 1000.0;
                format!("attempt {attempts}, waiting {seconds:.1}s to retry")
            };
            let seq = call.anchor_seq.unwrap_or(last_seq);
            CoordinatorChatItem {
                id: notice_id(&call.id),
                seq,
                updated_seq: seq,
                ts_ms: call.first_ts_ms,
                kind: CoordinatorChatItemKind::Notice(CoordinatorChatNoticeItem {
                    notice_kind: CoordinatorChatNoticeKind::Info,
                    text: format!("{RATE_LIMITED}: {outcome}"),
                    post_tokens: None,
                    pre_tokens: None,
                    trigger: None,
                }),
            }
        })
    }
}

fn notice_id(call_id: &str) -> String {
    format!("rate-limit-{call_id}")
}
