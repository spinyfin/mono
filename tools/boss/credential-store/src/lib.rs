//! Minimal credential-storage contract shared by policy and native storage.
//!
//! This crate sits below both sides of the credential boundary:
//!
//! - consumers such as GitHub OAuth persistence and credential resolution
//!   depend on [`CredentialStore`] and [`CredentialStoreError`] without a
//!   native keychain dependency;
//! - the native `boss_keychain` crate implements the contract and keeps
//!   selecting the same platform backend as before.
//!
//! The contract deliberately exposes only raw get/set/delete operations and
//! an error surface that cannot name `keyring`, Security-framework, or other
//! implementation types. Callers own serialization and storage coordinates.

/// Error returned by [`CredentialStore`] operations.
///
/// The implementation's error is preserved as the source chain so logs keep
/// their existing detail, but the contract type itself exposes no native
/// implementation type. Implementations must keep secret values out of
/// `message` and their source errors.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct CredentialStoreError {
    message: String,
    #[source]
    source: Option<Box<dyn std::error::Error + Send + Sync + 'static>>,
}

impl CredentialStoreError {
    /// Creates an error with a stable, caller-safe summary.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            source: None,
        }
    }

    /// Creates an error preserving the implementation error as its source.
    pub fn with_source(message: impl Into<String>, source: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self {
            message: message.into(),
            source: Some(Box::new(source)),
        }
    }

    /// Returns the caller-safe summary, without any source-chain detail.
    pub fn message(&self) -> &str {
        &self.message
    }
}

/// Low-level secret-storage contract.
///
/// Semantics match the existing native backend: `get_raw` returns `None` when
/// no secret exists, `set_raw` overwrites any previous value, and
/// `delete_raw` is a no-op when no secret exists. Implementations must not
/// include secret values in errors.
pub trait CredentialStore: Send + Sync {
    fn get_raw(&self) -> Result<Option<String>, CredentialStoreError>;
    fn set_raw(&self, value: &str) -> Result<(), CredentialStoreError>;
    fn delete_raw(&self) -> Result<(), CredentialStoreError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::fmt;
    use std::sync::Mutex;

    #[derive(Default)]
    struct FakeStore(Mutex<Option<String>>);

    impl FakeStore {
        fn prefilled(value: &str) -> Self {
            Self(Mutex::new(Some(value.to_owned())))
        }
    }

    impl CredentialStore for FakeStore {
        fn get_raw(&self) -> Result<Option<String>, CredentialStoreError> {
            Ok(self.0.lock().unwrap().clone())
        }

        fn set_raw(&self, value: &str) -> Result<(), CredentialStoreError> {
            *self.0.lock().unwrap() = Some(value.to_owned());
            Ok(())
        }

        fn delete_raw(&self) -> Result<(), CredentialStoreError> {
            *self.0.lock().unwrap() = None;
            Ok(())
        }
    }

    #[test]
    fn store_round_trips_and_overwrites_value() {
        let store = FakeStore::default();
        assert!(store.get_raw().unwrap().is_none());

        store.set_raw("secret_abc").unwrap();
        assert_eq!(store.get_raw().unwrap().as_deref(), Some("secret_abc"));

        store.set_raw("secret_new").unwrap();
        assert_eq!(store.get_raw().unwrap().as_deref(), Some("secret_new"));
    }

    #[test]
    fn store_delete_removes_value_and_is_idempotent() {
        let store = FakeStore::prefilled("secret_abc");
        store.delete_raw().unwrap();
        assert!(store.get_raw().unwrap().is_none());
        store.delete_raw().unwrap();
    }

    #[derive(Debug)]
    struct NativeError(&'static str);

    impl fmt::Display for NativeError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(self.0)
        }
    }

    impl std::error::Error for NativeError {}

    #[test]
    fn error_keeps_native_source_without_exposing_its_type() {
        let error = CredentialStoreError::with_source("keychain error: native backend failed", NativeError("native"));

        assert_eq!(error.to_string(), "keychain error: native backend failed");
        assert_eq!(error.message(), "keychain error: native backend failed");
        assert_eq!(
            std::error::Error::source(&error).map(ToString::to_string).as_deref(),
            Some("native")
        );
    }

    #[test]
    fn error_without_source_still_has_stable_message() {
        let error = CredentialStoreError::new("keychain unavailable");

        assert_eq!(error.to_string(), "keychain unavailable");
        assert!(std::error::Error::source(&error).is_none());
    }
}
