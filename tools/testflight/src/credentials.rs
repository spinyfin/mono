use anyhow::{Result, bail};

const KEY_ID: &str = "APP_STORE_CONNECT_KEY_ID";
const ISSUER_ID: &str = "APP_STORE_CONNECT_ISSUER_ID";
const PRIVATE_KEY: &str = "APP_STORE_CONNECT_PRIVATE_KEY";

/// App Store Connect API key loaded from the `APP_STORE_CONNECT_*` environment
/// variables.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppStoreConnectCredentials {
    pub key_id: String,
    pub issuer_id: String,
    pub private_key: String,
}

impl AppStoreConnectCredentials {
    /// Load credentials from this process's environment.
    pub fn from_env() -> Result<Self> {
        Self::from_vars(|name| std::env::var(name).ok())
    }

    pub fn from_vars(mut get: impl FnMut(&str) -> Option<String>) -> Result<Self> {
        let mut missing = Vec::new();
        let key_id = take_var(&mut get, KEY_ID, &mut missing);
        let issuer_id = take_var(&mut get, ISSUER_ID, &mut missing);
        let private_key = take_var(&mut get, PRIVATE_KEY, &mut missing);
        if !missing.is_empty() {
            bail!("missing App Store Connect credentials ({})", missing.join(" "));
        }
        let key_id = key_id.expect("checked missing");
        let issuer_id = issuer_id.expect("checked missing");
        let private_key = normalize_private_key(&private_key.expect("checked missing"))?;
        if !key_id.chars().all(|c| c.is_ascii_alphanumeric()) {
            bail!("{KEY_ID} must be letters and digits only.");
        }
        if issuer_id.is_empty() {
            bail!("{ISSUER_ID} must not be empty.");
        }
        Ok(Self {
            key_id,
            issuer_id,
            private_key,
        })
    }
}

fn take_var(
    get: &mut impl FnMut(&str) -> Option<String>,
    name: &'static str,
    missing: &mut Vec<&'static str>,
) -> Option<String> {
    match get(name).filter(|value| !value.is_empty()) {
        Some(value) => Some(value),
        None => {
            missing.push(name);
            None
        }
    }
}

fn normalize_private_key(material: &str) -> Result<String> {
    let normalized = material.replace("\\n", "\n").replace('\r', "");
    if !normalized.contains("PRIVATE KEY") {
        bail!("{PRIVATE_KEY} does not look like a .p8 private key (no PEM header).");
    }
    Ok(normalized)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn vars(pairs: &[(&str, &str)]) -> impl FnMut(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
        move |name| map.get(name).cloned()
    }

    #[test]
    fn loads_complete_credentials_and_expands_literal_newlines() {
        let creds = AppStoreConnectCredentials::from_vars(vars(&[
            (KEY_ID, "KEYID12345"),
            (ISSUER_ID, "00000000-1111-2222-3333-444444444444"),
            (
                PRIVATE_KEY,
                "-----BEGIN PRIVATE KEY-----\\nMII\\n-----END PRIVATE KEY-----",
            ),
        ]))
        .expect("credentials load");
        assert_eq!(creds.key_id, "KEYID12345");
        assert!(creds.private_key.contains('\n'));
        assert!(!creds.private_key.contains("\\n"));
    }

    #[test]
    fn names_each_missing_variable() {
        let err = AppStoreConnectCredentials::from_vars(|_| None).expect_err("missing");
        let message = err.to_string();
        assert!(message.contains(KEY_ID), "{message}");
        assert!(message.contains(ISSUER_ID), "{message}");
        assert!(message.contains(PRIVATE_KEY), "{message}");
    }

    #[test]
    fn rejects_a_key_id_with_path_characters() {
        let err = AppStoreConnectCredentials::from_vars(vars(&[
            (KEY_ID, "../escape"),
            (ISSUER_ID, "issuer"),
            (PRIVATE_KEY, "-----BEGIN PRIVATE KEY-----\nx\n-----END PRIVATE KEY-----"),
        ]))
        .expect_err("bad key id");
        assert!(err.to_string().contains("must be letters and digits only"), "{err}");
    }

    #[test]
    fn rejects_material_that_is_not_a_p8() {
        let err = AppStoreConnectCredentials::from_vars(vars(&[
            (KEY_ID, "KEYID"),
            (ISSUER_ID, "issuer"),
            (PRIVATE_KEY, "some unrelated text"),
        ]))
        .expect_err("bad key");
        assert!(
            err.to_string().contains("does not look like a .p8 private key"),
            "{err}"
        );
    }
}
