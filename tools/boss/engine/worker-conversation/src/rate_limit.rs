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
    status: u16,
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
        // Any other status ends a request, well or badly.
        let open = self
            .calls
            .iter()
            .rposition(|call| call.id == event.call_id && call.latest.status == 429);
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
            status: event.status,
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

    /// Requests in a backoff begun at or after `since_ts_ms`.
    fn waiting_calls(&self, since_ts_ms: u64) -> impl Iterator<Item = &Call> {
        self.calls.iter().filter(move |call| call.waiting(Some(since_ts_ms)))
    }

    /// The newest backoff still being waited out, when nothing has reached the
    /// journal since. Each request waits on its own.
    pub(crate) fn waiting(&self, since_ts_ms: u64) -> Option<CoordinatorChatApiRetry> {
        self.waiting_calls(since_ts_ms)
            .max_by_key(|call| call.latest.ts_ms)
            .map(|call| CoordinatorChatApiRetry {
                attempt: call.attempts,
                max_retries: MAX_RETRIES,
                retry_delay_ms: call.latest.backoff_ms,
                message: RATE_LIMITED.to_owned(),
            })
    }

    /// The ids of the notices of [`Self::waiting_calls`].
    pub(crate) fn waiting_ids(&self, since_ts_ms: u64) -> impl Iterator<Item = String> + '_ {
        self.waiting_calls(since_ts_ms).map(|call| notice_id(&call.id))
    }

    /// The ids of notices that stop waiting once the journal moves from
    /// `since_ts_ms` to `ts_ms`.
    pub(crate) fn lapsed(&self, since_ts_ms: u64, ts_ms: u64) -> impl Iterator<Item = String> + '_ {
        self.waiting_calls(since_ts_ms)
            .filter(move |call| call.latest.ts_ms < ts_ms)
            .map(|call| notice_id(&call.id))
    }

    /// Notices, placed after the last record when not yet anchored.
    /// `waiting_since` is `None` when no retry can still be waiting.
    pub(crate) fn items(
        &self,
        last_seq: u64,
        waiting_since: Option<u64>,
    ) -> impl Iterator<Item = CoordinatorChatItem> + '_ {
        self.calls.iter().map(move |call| {
            let outcome = call.outcome(waiting_since);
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

impl Call {
    /// Whether the request is in a backoff it may still come out of.
    fn waiting(&self, since_ts_ms: Option<u64>) -> bool {
        self.latest.status == 429
            && self.latest.backoff_ms > 0
            && since_ts_ms.is_some_and(|since| self.latest.ts_ms >= since)
    }

    /// What became of the request, for its notice.
    fn outcome(&self, waiting_since: Option<u64>) -> String {
        let attempts = self.attempts;
        let after = format!("after {attempts} rate-limited attempt(s)");
        match self.latest.status {
            429 if self.latest.backoff_ms == 0 => format!("gave up {after}"),
            429 if self.waiting(waiting_since) => {
                let seconds = self.latest.backoff_ms as f64 / 1000.0;
                format!("attempt {attempts}, waiting {seconds:.1}s to retry")
            }
            // The plugin records nothing when a backoff is interrupted.
            429 => format!("abandoned {after}"),
            200..300 => format!("succeeded {after}"),
            status => format!("failed with HTTP {status} {after}"),
        }
    }
}

fn notice_id(call_id: &str) -> String {
    format!("rate-limit-{call_id}")
}
