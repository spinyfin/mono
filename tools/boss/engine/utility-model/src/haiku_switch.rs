//! A runtime switch between the current Haiku and the previous one.

use std::fmt;
use std::sync::Arc;

use crate::task::{PREVIOUS_HAIKU_MODEL, PREVIOUS_SONNET_MODEL, UtilityModelFamily, UtilityTask};
use crate::{UtilityCall, UtilityModel, UtilityModelError};

/// A provider that puts Haiku-family tasks back on [`PREVIOUS_HAIKU_MODEL`]
/// while `use_current` returns `false`, and optionally puts
/// [`UtilityTask::PaneSummary`] back on [`PREVIOUS_SONNET_MODEL`] while
/// `use_current_pane_summary` returns `false`.
///
/// The predicates are read on every [`resolve`](UtilityModel::resolve), so a
/// toggle reaches an already-built provider without a restart. A model chosen
/// explicitly for a task is left alone.
pub struct HaikuSwitchUtilityModel {
    inner: Arc<dyn UtilityModel>,
    use_current: Box<dyn Fn() -> bool + Send + Sync>,
    use_current_pane_summary: Box<dyn Fn() -> bool + Send + Sync>,
}

impl HaikuSwitchUtilityModel {
    pub fn new(inner: Arc<dyn UtilityModel>, use_current: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self {
            inner,
            use_current: Box::new(use_current),
            use_current_pane_summary: Box::new(|| true),
        }
    }

    /// Gate [`UtilityTask::PaneSummary`] on `use_current_pane_summary`.
    /// When it returns `false`, pane summaries resolve to
    /// [`PREVIOUS_SONNET_MODEL`] unless overridden. Other Sonnet tasks
    /// (including [`UtilityTask::ReviewGuide`]) are unaffected.
    pub fn with_pane_summary_switch(
        mut self,
        use_current_pane_summary: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Self {
        self.use_current_pane_summary = Box::new(use_current_pane_summary);
        self
    }
}

impl fmt::Debug for HaikuSwitchUtilityModel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HaikuSwitchUtilityModel")
            .field("inner", &self.inner)
            .finish_non_exhaustive()
    }
}

impl UtilityModel for HaikuSwitchUtilityModel {
    fn provider_id(&self) -> &str {
        self.inner.provider_id()
    }

    fn overrides_model(&self, task: UtilityTask) -> bool {
        self.inner.overrides_model(task)
    }

    fn resolve(&self, task: UtilityTask) -> Result<UtilityCall, UtilityModelError> {
        let mut call = self.inner.resolve(task)?;
        if !self.inner.overrides_model(task) {
            if task.default_family() == UtilityModelFamily::Haiku && !(self.use_current)() {
                call.model = PREVIOUS_HAIKU_MODEL.to_owned();
            } else if task == UtilityTask::PaneSummary && !(self.use_current_pane_summary)() {
                call.model = PREVIOUS_SONNET_MODEL.to_owned();
            }
        }
        Ok(call)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;
    use crate::{ALL_TASKS, AnthropicUtilityModel};

    #[test]
    fn toggling_moves_only_default_haiku_tasks() {
        let inner = AnthropicUtilityModel::from_lookup(Some("key".to_owned()), |name| {
            (name == UtilityTask::CommentIntent.model_env()).then(|| "claude-haiku-5-5".to_owned())
        });
        let enabled = Arc::new(AtomicBool::new(true));
        let flag = enabled.clone();
        let provider = HaikuSwitchUtilityModel::new(Arc::new(inner), move || flag.load(Ordering::SeqCst));
        let model = |task| provider.resolve(task).unwrap().model;

        for on in [true, false, true] {
            enabled.store(on, Ordering::SeqCst);
            for task in ALL_TASKS {
                let switched =
                    !on && task.default_family() == UtilityModelFamily::Haiku && task != UtilityTask::CommentIntent;
                let expected = if switched {
                    PREVIOUS_HAIKU_MODEL
                } else {
                    task.default_model()
                };
                assert_eq!(model(task), expected, "{task} with the switch {on}");
            }
        }
    }

    #[test]
    fn toggling_pane_summary_switch_moves_only_default_pane_summary() {
        let inner = AnthropicUtilityModel::from_lookup(Some("key".to_owned()), |_| None);
        let enabled = Arc::new(AtomicBool::new(true));
        let flag = enabled.clone();
        let provider = HaikuSwitchUtilityModel::new(Arc::new(inner), || true)
            .with_pane_summary_switch(move || flag.load(Ordering::SeqCst));
        let model = |task| provider.resolve(task).unwrap().model;

        for on in [true, false, true] {
            enabled.store(on, Ordering::SeqCst);
            let expected_pane = if on {
                UtilityModelFamily::Sonnet.current_model()
            } else {
                PREVIOUS_SONNET_MODEL
            };
            assert_eq!(model(UtilityTask::PaneSummary), expected_pane, "PaneSummary with {on}");
            assert_eq!(
                model(UtilityTask::ReviewGuide),
                UtilityModelFamily::Sonnet.current_model(),
                "ReviewGuide must not move when pane_summary switch is {on}"
            );
            assert_eq!(model(UtilityTask::MergeIntentReview), PREVIOUS_SONNET_MODEL);
            assert_eq!(model(UtilityTask::FindingDecision), PREVIOUS_SONNET_MODEL);
            assert_eq!(
                model(UtilityTask::LiveStatus),
                UtilityModelFamily::Haiku.current_model()
            );
        }

        let overridden = AnthropicUtilityModel::from_lookup(Some("key".to_owned()), |name| {
            (name == UtilityTask::PaneSummary.model_env()).then(|| "claude-sonnet-custom".to_owned())
        });
        let provider = HaikuSwitchUtilityModel::new(Arc::new(overridden), || true).with_pane_summary_switch(|| false);
        assert_eq!(
            provider.resolve(UtilityTask::PaneSummary).unwrap().model,
            "claude-sonnet-custom",
            "explicit override must win even when switch is off"
        );
    }
}
