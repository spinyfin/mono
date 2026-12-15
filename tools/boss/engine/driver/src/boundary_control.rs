//! Native prompt admission, interruption and explicit deadline checks.

/// Engine runtime switches for a driver's boundary control.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BoundaryControlOptions {
    /// Count only native turns that consumed a prompt admission, and ignore
    /// `user` records that carry no prompt, when deciding whether the pane is
    /// settled. Off restores the raw turn-count comparison.
    pub attribute_native_turns: bool,
    /// Reconcile prompt admissions by native transcript offsets and completed
    /// hook records, normalize composer paste text before digest authorization,
    /// skip Escape when no native turn is active, and fail unrecoverable sends
    /// terminally instead of leaving them queued.
    pub kiro_probe_delivery: bool,
}

impl Default for BoundaryControlOptions {
    fn default() -> Self {
        Self {
            attribute_native_turns: true,
            kiro_probe_delivery: true,
        }
    }
}

/// Additional native evidence required before a persistent terminal accepts input.
/// This is a control contract, not an activity reducer. Engines retain prompts in
/// their existing queue and use the ordinary progress stream for live activity.
pub trait BoundaryControl: Send + Sync {
    fn verify_boundary(&self) -> anyhow::Result<()>;
    fn input_ready(&self) -> anyhow::Result<bool>;
    /// Whether the driver's native delivery fence has been permanently closed
    /// for teardown or an expired admission deadline.
    fn delivery_stopped(&self) -> anyhow::Result<bool> {
        Ok(false)
    }
    /// Whether an outstanding reservation is still waiting within its admission deadline.
    fn input_admission_pending(&self) -> anyhow::Result<bool> {
        Ok(false)
    }
    /// Transform outbound pane text into the exact bytes the driver's composer
    /// forwards to its prompt-admission hook.
    fn prepare_input<'a>(&self, text: &'a str) -> std::borrow::Cow<'a, str> {
        std::borrow::Cow::Borrowed(text)
    }
    /// Optional settle pause between pasting text and pressing Return so the
    /// driver's composer commits the paste rather than treating Return as a
    /// newline inside it.
    fn pane_submit_settle(&self) -> Option<std::time::Duration> {
        None
    }
    /// Optional per-attempt confirmation window for parked-write Return
    /// retries, keeping all retries within any native admission deadline.
    fn parked_confirm_timeout(&self) -> Option<std::time::Duration> {
        None
    }
    /// Whether an explicit native interrupt sequence currently holds the
    /// admission fence closed.
    fn interrupt_active(&self) -> anyhow::Result<bool> {
        Ok(false)
    }
    /// Whether the native prompt-admission hook consumed the most recent input
    /// reservation and its native `turn_start` has been recorded.
    fn reserved_input_started(&self) -> anyhow::Result<bool> {
        Ok(false)
    }
    /// Whether the native prompt-admission hook already accepted the reserved
    /// prompt and is waiting only for its `turn_start` row to flush.
    fn reserved_input_awaiting_turn_start(&self) -> anyhow::Result<bool> {
        Ok(false)
    }
    /// A narrowly corroborated turn failure can end a native turn without
    /// a Stop. Drivers must retain their ordinary admission fences.
    fn prepare_failed_turn_retry(&self, _pane: &str) -> anyhow::Result<()> {
        anyhow::bail!("driver does not support failed-turn recovery")
    }
    /// After a native turn ended on a provider throttle, release only the
    /// driver's own un-started placeholder prompt so the same session can take
    /// a continuation. Must not admit over a real pending prompt.
    fn prepare_throttled_turn_retry(&self) -> anyhow::Result<()> {
        anyhow::bail!("driver does not support throttled-turn recovery")
    }
    fn authorize_input(&self, text: &str) -> anyhow::Result<()>;
    /// Release only this delivery's unconsumed reservation after a transport error.
    fn revoke_input(&self, _text: &str) -> anyhow::Result<()> {
        Ok(())
    }
    /// Check explicit native approval and prompt-admission deadlines.
    fn check_health(&self) -> anyhow::Result<()> {
        Ok(())
    }
    /// Latest native generation, including a settled turn. Deferred completion
    /// must be discarded when this changes, even if the newer turn also ends.
    fn completion_generation(&self) -> anyhow::Result<Option<u64>> {
        Ok(None)
    }
    /// Completion may observe a settled cancelled generation while the input
    /// fence remains closed until the interrupt caller returns.
    fn completion_ready(&self) -> anyhow::Result<bool> {
        self.input_ready()
    }
    /// Close admission and report whether an unadmitted reservation was revoked.
    fn begin_interrupt(&self) -> anyhow::Result<bool>;
    /// Reopen the admission fence after an unconfirmed cancellation. This does
    /// not settle a generation or authorize input without boundary evidence.
    fn abort_interrupt(&self) -> anyhow::Result<()>;
    fn interrupt_settled(&self) -> anyhow::Result<bool>;
    /// The active native generation, so cancellation can follow an already
    /// admitted queued turn without waiting for the previous attempt's deadline.
    fn interrupt_generation(&self) -> anyhow::Result<Option<u64>>;
    /// Explain which native evidence prevented cancellation confirmation.
    fn unsettled_detail(&self) -> anyhow::Result<String> {
        Ok("native turn boundary is unconfirmed".into())
    }
    fn finish_interrupt(&self) -> anyhow::Result<()>;
    fn stop_delivery(&self) -> anyhow::Result<()>;
}
