use std::collections::BTreeMap;
use std::fmt;
use std::sync::Mutex;

use crate::context::CallbackObserver;
use crate::registry::{CallbackCompletion, CallbackRegistry, RegistrationId, RegistrationMetadata};

/// A coverage failure: a registration never ran, or ran without contributing
/// a single SQL statement.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CoverageError {
    pub not_invoked: Vec<RegistrationId>,
    pub no_statements: Vec<RegistrationId>,
}

impl fmt::Display for CoverageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if !self.no_statements.is_empty() {
            write!(
                f,
                "registered callback(s) contributed no SQL statements: {}",
                self.no_statements
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            )?;
        }
        if !self.not_invoked.is_empty() {
            if !self.no_statements.is_empty() {
                write!(f, "; ")?;
            }
            write!(
                f,
                "registered callback(s) were never invoked: {}",
                self.not_invoked
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            )?;
        }
        Ok(())
    }
}

impl std::error::Error for CoverageError {}

#[derive(Default)]
struct CoverageState {
    statements: BTreeMap<RegistrationId, usize>,
    completions: BTreeMap<RegistrationId, CallbackCompletion>,
}

/// Observer that attributes statement counts and completion to registrations.
///
/// Call [`ensure_all_contributed`](Self::ensure_all_contributed) after driving
/// the registry. A registration that ran but recorded zero statements is a
/// coverage failure, not a pass.
#[derive(Default)]
pub struct StatementCoverage {
    state: Mutex<CoverageState>,
}

impl StatementCoverage {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn statement_count(&self, id: &RegistrationId) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .statements
            .get(id)
            .copied()
            .unwrap_or(0)
    }

    pub fn completion(&self, id: &RegistrationId) -> Option<CallbackCompletion> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .completions
            .get(id)
            .cloned()
    }

    pub fn ensure_all_contributed(&self, registry: &CallbackRegistry) -> Result<(), CoverageError> {
        self.ensure_all_contributed_with_exemptions(registry, &[])
    }

    /// Like [`ensure_all_contributed`](Self::ensure_all_contributed), but
    /// allow explicitly named registrations to complete without SQL. Each
    /// exemption is `(registration id, reason)`; the reason is for the
    /// caller's report and is not otherwise interpreted. An exemption only
    /// waives the statement requirement: an exempt registration that never
    /// ran is still a `not_invoked` failure.
    pub fn ensure_all_contributed_with_exemptions(
        &self,
        registry: &CallbackRegistry,
        exemptions: &[(&str, &str)],
    ) -> Result<(), CoverageError> {
        let exempt: std::collections::HashSet<&str> = exemptions.iter().map(|(id, _)| *id).collect();
        let state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut error = CoverageError::default();
        for registration in registry.registrations() {
            match state.completions.get(registration.id()) {
                None => error.not_invoked.push(registration.id().clone()),
                Some(completion) if completion.statement_count == 0 && !exempt.contains(registration.id().as_str()) => {
                    error.no_statements.push(registration.id().clone());
                }
                Some(_) => {}
            }
        }
        drop(state);
        if error == CoverageError::default() {
            Ok(())
        } else {
            Err(error)
        }
    }
}

impl CallbackObserver for StatementCoverage {
    fn on_registration(&self, _registration: &RegistrationMetadata) {}

    fn on_statement(&self, registration: &RegistrationId, _sql: &str) {
        let mut state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        *state.statements.entry(registration.clone()).or_default() += 1;
    }

    fn on_completion(&self, completion: &CallbackCompletion) {
        let mut state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        state
            .completions
            .insert(completion.registration_id.clone(), completion.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_coverage_passes_for_empty_registry() {
        let registry = CallbackRegistry::new();
        StatementCoverage::new()
            .ensure_all_contributed(&registry)
            .expect("empty registry has no missing callbacks");
    }
}
