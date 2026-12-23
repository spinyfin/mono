//! Metering: every call resolved through a [`MeteredUtilityModel`] reports the
//! provider's usage to one [`UtilityUsageSink`].
//!
//! Utility calls create no run row, so this is the only place their spend is
//! seen. A call site cannot send one without it by accident:
//! [`UtilityCall::config`] is how every call builds its transport config, and
//! it takes the call's [`UtilityAttribution`].

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use boss_claude_client::{CallConfig, ReportedUsage, UsageObserver};

use crate::{UtilityCall, UtilityModel, UtilityModelError, UtilityTask};

/// Whose spend a call is. Every field is optional: give what the call site
/// knows, and the sink derives the rest.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UtilityAttribution {
    /// The task or chore the call was made for.
    pub owner_task_id: Option<String>,
    /// The execution that triggered the call.
    pub source_execution_id: Option<String>,
    /// The PR the call was about, for sites that know no task id.
    pub pr_url: Option<String>,
    /// Canonical experiment arm set the call ran under, when the call is itself
    /// an experiment's treatment and no execution records the arm.
    pub experiment_arms: Option<String>,
}

impl UtilityAttribution {
    /// A call with no work item behind it.
    pub fn unattributed() -> Self {
        Self::default()
    }

    pub fn for_task(task_id: impl Into<String>) -> Self {
        Self {
            owner_task_id: Some(task_id.into()),
            ..Self::default()
        }
    }

    pub fn for_execution(execution_id: impl Into<String>) -> Self {
        Self {
            source_execution_id: Some(execution_id.into()),
            ..Self::default()
        }
    }

    pub fn for_pr(pr_url: impl Into<String>) -> Self {
        Self {
            pr_url: Some(pr_url.into()),
            ..Self::default()
        }
    }

    pub fn with_experiment_arms(mut self, arms: impl Into<String>) -> Self {
        self.experiment_arms = Some(arms.into());
        self
    }
}

/// The call a response belongs to.
#[derive(Debug, Clone, Copy)]
pub struct MeteredCall<'a> {
    pub task: UtilityTask,
    pub provider: &'a str,
    pub requested_model: &'a str,
    pub attribution: &'a UtilityAttribution,
}

/// Where usage goes. Implementations report their own failures: recording
/// never fails a call.
pub trait UtilityUsageSink: fmt::Debug + Send + Sync {
    fn record(&self, call: MeteredCall<'_>, usage: &ReportedUsage);
}

/// What a [`UtilityCall`] was resolved for, and who hears its usage.
#[derive(Debug, Clone)]
pub struct CallMeter {
    task: UtilityTask,
    sink: Option<Arc<dyn UtilityUsageSink>>,
}

impl CallMeter {
    /// What a plain provider resolves: nothing is recorded.
    pub fn unmetered(task: UtilityTask) -> Self {
        Self { task, sink: None }
    }
}

#[derive(Debug)]
struct CallObserver {
    sink: Arc<dyn UtilityUsageSink>,
    task: UtilityTask,
    provider: String,
    requested_model: String,
    attribution: UtilityAttribution,
}

impl UsageObserver for CallObserver {
    fn observe(&self, usage: &ReportedUsage) {
        let call = MeteredCall {
            task: self.task,
            provider: &self.provider,
            requested_model: &self.requested_model,
            attribution: &self.attribution,
        };
        self.sink.record(call, usage);
    }
}

impl UtilityCall {
    /// The transport config of this call: `timeout` per attempt, the resolved
    /// endpoint, the default retry policy, and usage reporting under
    /// `attribution`.
    pub fn config(&self, timeout: Duration, attribution: UtilityAttribution) -> CallConfig {
        let config = CallConfig::new(timeout).with_endpoint(self.endpoint.clone());
        match &self.meter.sink {
            Some(sink) => config.with_observer(Arc::new(CallObserver {
                sink: sink.clone(),
                task: self.meter.task,
                provider: self.provider.clone(),
                requested_model: self.model.clone(),
                attribution,
            })),
            None => config,
        }
    }
}

/// A provider whose every resolved call reports usage to `sink`.
#[derive(Debug)]
pub struct MeteredUtilityModel {
    inner: Arc<dyn UtilityModel>,
    sink: Arc<dyn UtilityUsageSink>,
}

impl MeteredUtilityModel {
    pub fn new(inner: Arc<dyn UtilityModel>, sink: Arc<dyn UtilityUsageSink>) -> Self {
        Self { inner, sink }
    }
}

impl UtilityModel for MeteredUtilityModel {
    fn provider_id(&self) -> &str {
        self.inner.provider_id()
    }

    fn overrides_model(&self, task: UtilityTask) -> bool {
        self.inner.overrides_model(task)
    }

    fn resolve(&self, task: UtilityTask) -> Result<UtilityCall, UtilityModelError> {
        let mut call = self.inner.resolve(task)?;
        call.meter = CallMeter {
            task,
            sink: Some(self.sink.clone()),
        };
        Ok(call)
    }
}
