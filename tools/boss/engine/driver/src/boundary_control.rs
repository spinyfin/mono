//! Native prompt admission, interruption and explicit deadline checks.

/// Additional native evidence required before a persistent terminal accepts input.
/// This is a control contract, not an activity reducer. Engines retain prompts in
/// their existing queue and use the ordinary progress stream for live activity.
pub trait BoundaryControl: Send + Sync {
    fn verify_boundary(&self) -> anyhow::Result<()>;
    fn input_ready(&self) -> anyhow::Result<bool>;
    /// A narrowly corroborated provider refusal can end a native turn without
    /// a Stop. Drivers must retain their ordinary admission fences.
    fn prepare_credit_retry(&self, _pane: &str) -> anyhow::Result<()> {
        anyhow::bail!("driver does not support credit refusal recovery")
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
    fn begin_interrupt(&self) -> anyhow::Result<()>;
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
