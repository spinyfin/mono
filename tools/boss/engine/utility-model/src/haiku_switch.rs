//! A runtime switch between the current Haiku and the previous one.

use std::fmt;
use std::sync::Arc;

use crate::task::{PREVIOUS_HAIKU_MODEL, UtilityModelFamily, UtilityTask};
use crate::{UtilityCall, UtilityModel, UtilityModelError};

/// A provider that puts Haiku-family tasks back on [`PREVIOUS_HAIKU_MODEL`]
/// while `use_current` returns `false`.
///
/// The predicate is read on every [`resolve`](UtilityModel::resolve), so a
/// toggle reaches an already-built provider without a restart. A model chosen
/// explicitly for a task is left alone.
pub struct HaikuSwitchUtilityModel {
    inner: Arc<dyn UtilityModel>,
    use_current: Box<dyn Fn() -> bool + Send + Sync>,
}

impl HaikuSwitchUtilityModel {
    pub fn new(inner: Arc<dyn UtilityModel>, use_current: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self {
            inner,
            use_current: Box::new(use_current),
        }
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
        if task.default_family() == UtilityModelFamily::Haiku
            && !self.inner.overrides_model(task)
            && !(self.use_current)()
        {
            call.model = PREVIOUS_HAIKU_MODEL.to_owned();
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
                let switched = !on
                    && task.default_family() == UtilityModelFamily::Haiku
                    && task != UtilityTask::CommentIntent;
                let expected = if switched {
                    PREVIOUS_HAIKU_MODEL
                } else {
                    task.default_model()
                };
                assert_eq!(model(task), expected, "{task} with the switch {on}");
            }
        }
    }
}
