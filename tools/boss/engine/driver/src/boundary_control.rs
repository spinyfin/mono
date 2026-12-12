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
    /// Completion may observe a settled cancelled generation while the input
    /// fence remains closed until the interrupt caller returns.
    fn completion_ready(&self) -> anyhow::Result<bool> {
        self.input_ready()
    }
    fn begin_interrupt(&self) -> anyhow::Result<()>;
    /// Reopen the admission fence when cancellation is refused before any key
    /// reaches the transport; the active generation continues unchanged.
    fn abort_interrupt(&self) -> anyhow::Result<()>;
    fn interrupt_settled(&self) -> anyhow::Result<bool>;
    /// The active native generation, so cancellation can follow an already
    /// admitted queued turn without waiting for the previous attempt's deadline.
    fn interrupt_generation(&self) -> anyhow::Result<Option<u64>>;
    fn finish_interrupt(&self) -> anyhow::Result<()>;
    fn stop_delivery(&self) -> anyhow::Result<()>;
}
