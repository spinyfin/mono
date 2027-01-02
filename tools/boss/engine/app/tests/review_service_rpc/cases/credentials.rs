use super::super::*;
use boss_credential_store::{CredentialStore, CredentialStoreError};
use boss_engine_runtime::external_tracker::github_oauth::TokenRecord;

#[tokio::test]
async fn injected_github_storage_is_shared_by_startup_sync_and_disconnect() {
    let credentials = test_credentials();
    let storage = credentials.github.clone();
    let record = TokenRecord {
        token: "fixture-github-token".into(),
        login: "fixture-user".into(),
        granted_scopes: vec!["repo".into()],
        obtained_at: 1,
    };
    KeychainTokenStore::from_shared(storage.clone()).set(&record).unwrap();
    let (state, _temp) = test_server_state_with_credentials(ServerStateOverrides::default(), credentials);

    assert!(state.github_auth.restore_from_store());
    assert!(
        matches!(&*state.github_auth.subscribe().borrow(), GitHubAuthState::Authorized { record, .. }
        if record.login == "fixture-user")
    );
    let resolved = state
        .tracker_credential_resolver
        .resolve("github", &serde_json::json!({}))
        .await
        .unwrap();
    assert_eq!(resolved.token, "fixture-github-token");

    state.github_auth.disconnect().await;
    assert!(storage.get_raw().unwrap().is_none());
    assert!(!state.github_auth.restore_from_store());
    assert!(matches!(
        &*state.github_auth.subscribe().borrow(),
        GitHubAuthState::Disconnected
    ));
}

#[tokio::test]
async fn injected_trunk_storage_connects_set_status_and_api_reads() {
    use boss_trunk_client::{CallConfig, SubmitPullRequestRequest, TrunkClient, TrunkPrRef, TrunkRepoRef};
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    let credentials = test_credentials();
    let provider = Arc::new(boss_trunk_auth::TrunkTokenStore::from_shared(credentials.trunk.clone()));
    let client = TrunkClient::new(provider, CallConfig::default().with_base_url(server.uri()));
    let (state, _temp) = test_server_state_with_credentials(
        ServerStateOverrides::builder().trunk_client(client).build(),
        credentials,
    );
    let request = SubmitPullRequestRequest::builder()
        .repo(TrunkRepoRef::new("github.com", "fixture", "repo"))
        .pr(TrunkPrRef::new(1))
        .target_branch("main")
        .build();

    for token in ["initial-token", "replacement-token"] {
        Mock::given(method("POST"))
            .and(path("/submitPullRequest"))
            .and(header("x-api-token", token))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .expect(1)
            .mount(&server)
            .await;
        state.trunk_token_store.set(token).unwrap();
        assert_eq!(
            state.trunk_token_store.source().unwrap(),
            Some(boss_trunk_auth::TokenSource::Keychain)
        );
        state.trunk_client.submit_pull_request(&request).await.unwrap();
    }
}

struct UnavailableStore;

impl CredentialStore for UnavailableStore {
    fn get_raw(&self) -> Result<Option<String>, CredentialStoreError> {
        Err(CredentialStoreError::new("fixture storage unavailable"))
    }
    fn set_raw(&self, _value: &str) -> Result<(), CredentialStoreError> {
        Err(CredentialStoreError::new("fixture storage unavailable"))
    }
    fn delete_raw(&self) -> Result<(), CredentialStoreError> {
        Err(CredentialStoreError::new("fixture storage unavailable"))
    }
}

#[tokio::test]
async fn unavailable_storage_preserves_auth_failure_behavior_at_startup() {
    let (state, _temp) = test_server_state_with_credentials(
        ServerStateOverrides::default(),
        Credentials {
            github: Arc::new(UnavailableStore),
            trunk: Arc::new(UnavailableStore),
            runbook_asc: Arc::new(UnavailableStore),
            runbook_buildkite: Arc::new(UnavailableStore),
        },
    );
    assert!(!state.github_auth.restore_from_store());
    state.github_auth.disconnect().await;
    assert!(matches!(
        &*state.github_auth.subscribe().borrow(),
        GitHubAuthState::Disconnected
    ));
    assert_eq!(
        state.trunk_token_store.source().unwrap_err().to_string(),
        "keychain error: fixture storage unavailable"
    );
    assert_eq!(
        state.trunk_token_store.set("fixture-secret").unwrap_err().to_string(),
        "keychain error: fixture storage unavailable"
    );
}
