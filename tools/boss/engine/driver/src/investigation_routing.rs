//! The step a driver takes down for the `investigation_routing` experiment.

/// One step down for a design or investigation run under the
/// `investigation_routing` experiment.
///
/// Returned by [`crate::ModelMenu::investigation_routing`] so each driver owns
/// its own model and effort vocabulary. A field that is `None` leaves what the
/// ordinary tier resolution chose.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvestigationRouting {
    /// The model to launch on instead of the design/investigation tier's.
    pub model: Option<&'static str>,
    /// The `--effort` value to launch with instead of the level's own.
    pub effort_value: Option<&'static str>,
}
