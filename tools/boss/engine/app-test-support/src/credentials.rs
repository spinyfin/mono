//! In-memory credentials for isolated app fixtures.
use anyhow::Result;

/// Every app unit test owns fresh storage; no native backend is in this crate.
#[derive(Default)]
pub struct MemoryCredentialStore(std::sync::Mutex<Option<String>>);

impl boss_credential_store::CredentialStore for MemoryCredentialStore {
    fn get_raw(&self) -> Result<Option<String>, boss_credential_store::CredentialStoreError> {
        Ok(self.0.lock().unwrap().clone())
    }
    fn set_raw(&self, value: &str) -> Result<(), boss_credential_store::CredentialStoreError> {
        *self.0.lock().unwrap() = Some(value.to_owned());
        Ok(())
    }
    fn delete_raw(&self) -> Result<(), boss_credential_store::CredentialStoreError> {
        *self.0.lock().unwrap() = None;
        Ok(())
    }
}
