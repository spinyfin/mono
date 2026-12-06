//! Typed authentication failures shared by driver admission checks.

/// The host's driver credential cannot authenticate. The reason must contain
/// diagnostics only, never credential contents or raw provider output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriverCredentialsUnavailable {
    pub driver: String,
    pub reason: String,
}

impl DriverCredentialsUnavailable {
    pub fn new(driver: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            driver: driver.into(),
            reason: reason.into(),
        }
    }
}

impl std::fmt::Display for DriverCredentialsUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} credentials missing or invalid in worker home: {}",
            self.driver, self.reason
        )
    }
}

impl std::error::Error for DriverCredentialsUnavailable {}
