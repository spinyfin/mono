use std::time::Duration;

use crate::asc::{FinishRequest, en_us_localization_id, finish, parse_resource_list_for_test, write_curl_config};
use crate::credentials::AppStoreConnectCredentials;
use crate::fake_runner::{FAKE_ALTOOL_JWT, FakeRunner, GetFailure};

fn credentials() -> AppStoreConnectCredentials {
    AppStoreConnectCredentials {
        key_id: "KEYID".to_owned(),
        issuer_id: "issuer-id".to_owned(),
        private_key: "-----BEGIN PRIVATE KEY-----\nfake\n-----END PRIVATE KEY-----\n".to_owned(),
    }
}

fn request<'a>(notes: &'a str, wait_valid: bool) -> FinishRequest<'a> {
    let mut request = FinishRequest::new("org.example.App", "738", notes, wait_valid);
    request.poll_attempts = 3;
    request.poll_interval = Duration::from_secs(20);
    request.jwt_refresh_after = Duration::from_secs(15 * 60);
    request
}

#[test]
fn parses_app_store_connect_resource_lists() {
    let ids = parse_resource_list_for_test(r#"{"data":[{"id":"build-123"}]}"#, "builds").expect("parse");
    assert_eq!(ids, ["build-123"]);
}

#[test]
fn finds_only_the_en_us_beta_build_localization() {
    let localization_id = en_us_localization_id(
        r#"{"data":[{"id":"fr","attributes":{"locale":"fr-FR"}},{"id":"en","attributes":{"locale":"en-US"}}]}"#,
    )
    .expect("parse");
    assert_eq!(localization_id.as_deref(), Some("en"));
}

#[test]
fn curl_requests_keep_response_bodies_when_the_server_returns_an_error() {
    let runner = FakeRunner::default();
    finish(&runner, &credentials(), request("Improve iOS sign-in", false)).expect("finish");
    assert!(
        runner.has_call_prefix("curl -q --config") && runner.has_call_containing("--fail-with-body"),
        "calls={:?}",
        runner.calls.borrow()
    );
}

#[test]
fn every_curl_request_disables_the_users_curlrc_first() {
    for runner in [FakeRunner::default(), FakeRunner::default().existing_en_us("loc-en")] {
        finish(&runner, &credentials(), request("notes", true)).expect("finish");
        let calls = runner.calls.borrow();
        let curl: Vec<&String> = calls.iter().filter(|call| call.starts_with("curl ")).collect();
        assert!(curl.iter().any(|call| call.contains(" -X ")), "no mutate: {curl:?}");
        assert!(curl.iter().any(|call| !call.contains(" -X ")), "no GET: {curl:?}");
        assert!(curl.iter().all(|call| call.starts_with("curl -q ")), "{curl:?}");
    }
}

#[test]
fn polling_survives_transient_failures() {
    for failure in [
        GetFailure::Status(0),
        GetFailure::Status(429),
        GetFailure::Status(503),
        GetFailure::Timeout,
    ] {
        for path in ["/builds", "/builds/build-id"] {
            let runner = FakeRunner::default().fail_get(path, failure);
            finish(&runner, &credentials(), request("notes", true)).expect("recovers");
            assert_eq!(runner.sleeps.borrow().len(), 1, "{path}");
        }
    }
}

#[test]
fn polling_fails_at_once_on_a_permanent_error() {
    for status in [401, 403, 404] {
        for path in ["/builds", "/builds/build-id"] {
            let runner = FakeRunner::default().fail_get(path, GetFailure::Status(status));
            let err = finish(&runner, &credentials(), request("notes", true)).expect_err("permanent");
            assert!(format!("{err:#}").contains(&format!("HTTP status {status}")), "{err:#}");
            assert!(runner.sleeps.borrow().is_empty(), "{path}");
        }
    }
}

#[test]
fn polling_returns_the_last_error_when_attempts_run_out() {
    for path in ["/builds", "/builds/build-id"] {
        let runner = FakeRunner::default()
            .fail_get(path, GetFailure::Status(500))
            .fail_get(path, GetFailure::Status(502));
        let mut req = request("notes", true);
        req.poll_attempts = 2;
        let err = finish(&runner, &credentials(), req).expect_err("exhausted");
        assert!(format!("{err:#}").contains("HTTP status 502"), "{err:#}");
        assert_eq!(runner.sleeps.borrow().len(), 1, "{path}");
    }
}

#[test]
fn app_lookup_ignores_a_sibling_bundle_id() {
    let runner = FakeRunner::default().sibling_app_listed_first();
    finish(&runner, &credentials(), request("notes", false)).expect("finish");
    assert!(runner.has_call_containing("filter[app]=app-id&"));
}

#[test]
fn curl_config_is_mode_0600_and_contains_the_bearer_token() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("curl.conf");
    write_curl_config(&path, FAKE_ALTOOL_JWT).expect("write");
    let contents = std::fs::read_to_string(&path).expect("read");
    assert!(contents.contains(&format!("Authorization: Bearer {FAKE_ALTOOL_JWT}")));
    assert!(contents.contains("Accept: application/vnd.api+json"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "curl config must not be group- or world-readable");
    }
}

#[test]
fn publish_reads_jwt_from_stderr_not_stdout() {
    let runner = FakeRunner::default();
    finish(&runner, &credentials(), request("Improve iOS sign-in", false)).expect("publish");
    assert_eq!(runner.jwt_calls(), 1);
    assert!(
        runner
            .calls
            .borrow()
            .iter()
            .any(|call| call.starts_with("xcrun altool --generate-jwt")),
        "calls={:?}",
        runner.calls.borrow()
    );
}

#[test]
fn generate_jwt_failure_error_does_not_contain_token_material() {
    let runner = FakeRunner::default().jwt_fail();
    let err = finish(&runner, &credentials(), request("notes", false)).expect_err("jwt fail");
    let message = format!("{err:#}");
    assert!(
        !message.contains(FAKE_ALTOOL_JWT),
        "error must not contain JWT material: {message}"
    );
    assert!(
        !message.contains("header.payload"),
        "error must not contain JWT-shaped fragments: {message}"
    );
    assert_eq!(runner.jwt_calls(), 1);
}

#[test]
fn second_write_updates_the_existing_en_us_text() {
    let runner = FakeRunner::default().existing_en_us("loc-en");
    finish(&runner, &credentials(), request("Updated notes", false)).expect("patch");
    let mutations = runner.mutations();
    assert_eq!(mutations.len(), 1, "{mutations:?}");
    assert_eq!(mutations[0].0, "PATCH");
    assert!(
        mutations[0].1.contains("/betaBuildLocalizations/loc-en"),
        "{mutations:?}"
    );
    assert!(mutations[0].2.contains("Updated notes"), "{mutations:?}");
}

#[test]
fn first_write_posts_en_us_text() {
    let runner = FakeRunner::default();
    finish(&runner, &credentials(), request("Improve iOS sign-in", false)).expect("post");
    let mutations = runner.mutations();
    assert_eq!(mutations.len(), 1, "{mutations:?}");
    assert_eq!(mutations[0].0, "POST");
    assert!(mutations[0].1.ends_with("/betaBuildLocalizations"), "{mutations:?}");
}

#[test]
fn finish_is_safe_to_run_again_on_the_same_build() {
    let runner = FakeRunner::default();
    finish(&runner, &credentials(), request("Improve iOS sign-in", false)).expect("first");
    finish(&runner, &credentials(), request("Improve iOS sign-in", false)).expect("second");
    let methods: Vec<String> = runner.mutations().into_iter().map(|(method, _, _)| method).collect();
    assert_eq!(methods, ["POST", "PATCH"]);
}

#[test]
fn waits_for_the_build_to_appear_before_writing_notes() {
    let runner = FakeRunner::default().builds_appear_after_empty();
    finish(&runner, &credentials(), request("Improve iOS sign-in", false)).expect("appear");
    assert_eq!(runner.sleeps.borrow().as_slice(), [Duration::from_secs(20)]);
}

#[test]
fn wait_valid_succeeds_when_apple_marks_the_build_valid() {
    let runner = FakeRunner::default().processing_states(&["PROCESSING", "VALID"]);
    finish(&runner, &credentials(), request("Improve iOS sign-in", true)).expect("valid");
    assert!(runner.has_call_containing("/v1/builds/build-id"));
}

#[test]
fn wait_valid_fails_when_apple_marks_the_build_invalid() {
    let runner = FakeRunner::default().processing_states(&["INVALID"]);
    let err = finish(&runner, &credentials(), request("Improve iOS sign-in", true)).expect_err("invalid");
    assert!(err.to_string().contains("processingState is INVALID"), "{err}");
}

#[test]
fn wait_valid_fails_when_apple_marks_the_build_failed() {
    let runner = FakeRunner::default().processing_states(&["FAILED"]);
    let err = finish(&runner, &credentials(), request("Improve iOS sign-in", true)).expect_err("failed");
    assert!(err.to_string().contains("processingState is FAILED"), "{err}");
}

#[test]
fn wait_valid_times_out_while_still_processing() {
    let runner = FakeRunner::default().processing_states(&["PROCESSING"]);
    let mut req = request("Improve iOS sign-in", true);
    req.poll_attempts = 2;
    let err = finish(&runner, &credentials(), req).expect_err("timeout");
    assert!(err.to_string().contains("was not VALID after 2 attempts"), "{err}");
}

#[test]
fn finish_requests_a_fresh_token_during_a_long_wait() {
    let runner = FakeRunner::default().builds_appear_after_empty();
    let mut req = request("Improve iOS sign-in", false);
    req.jwt_refresh_after = Duration::from_secs(15);
    finish(&runner, &credentials(), req).expect("refresh");
    assert_eq!(
        runner.jwt_calls(),
        2,
        "Apple JWTs last 20 minutes; a 20s poll past the refresh mark must mint again"
    );
}

#[test]
fn missing_app_is_an_error() {
    let runner = FakeRunner::default().no_app();
    let err = finish(&runner, &credentials(), request("notes", false)).expect_err("no app");
    assert!(
        err.to_string()
            .contains("App Store Connect app with bundle ID `org.example.App` was not found"),
        "{err}"
    );
}

#[test]
fn build_that_never_appears_is_an_error() {
    let runner = FakeRunner::default().never_appears();
    let mut req = request("notes", false);
    req.poll_attempts = 2;
    let err = finish(&runner, &credentials(), req).expect_err("missing build");
    assert!(
        err.to_string()
            .contains("did not appear in App Store Connect after 2 attempts"),
        "{err}"
    );
}

#[test]
fn app_and_localization_reads_retry_transient_errors() {
    let runner = FakeRunner::default()
        .fail_get("/apps", GetFailure::Status(429))
        .fail_get("/betaBuildLocalizations", GetFailure::Timeout);
    finish(&runner, &credentials(), request("Notes", false)).expect("recovered");
    assert_eq!(
        *runner.sleeps.borrow(),
        [Duration::from_secs(5), Duration::from_secs(5)]
    );
    assert_eq!(runner.mutations().len(), 1);
}

#[test]
fn uncertain_post_is_reconciled_and_patched_instead_of_created_twice() {
    let runner = FakeRunner::default().fail_mutation(503);
    finish(&runner, &credentials(), request("Notes", false)).expect("recovered write");
    let mutations = runner.mutations();
    assert_eq!(mutations[0].0, "POST");
    assert_eq!(mutations[1].0, "PATCH");
    assert!(mutations[1].1.ends_with("/loc-new"));
    assert_eq!(mutations.len(), 2);
}

#[test]
fn localization_retries_stop_on_permanent_failure_or_exhaustion() {
    for (status, expected) in [(403, 1), (503, 3)] {
        let runner = FakeRunner::default()
            .existing_en_us("loc-id")
            .fail_mutation(status)
            .fail_mutation(status)
            .fail_mutation(status);
        let error = finish(&runner, &credentials(), request("Notes", false)).expect_err("failed write");
        assert!(error.to_string().contains(&status.to_string()), "{error}");
        assert_eq!(runner.mutations().len(), expected);
        assert_eq!(runner.sleeps.borrow().len(), expected - 1);
    }
}

#[test]
fn app_lookup_retries_stop_on_permanent_failure_or_exhaustion() {
    for (status, expected) in [(403, 1), (503, 3)] {
        let runner = FakeRunner::default()
            .fail_get("/apps", GetFailure::Status(status))
            .fail_get("/apps", GetFailure::Status(status))
            .fail_get("/apps", GetFailure::Status(status));
        let error = finish(&runner, &credentials(), request("Notes", false)).expect_err("failed lookup");
        assert!(error.to_string().contains(&status.to_string()), "{error}");
        assert!(runner.mutations().is_empty());
        assert_eq!(runner.sleeps.borrow().len(), expected - 1);
    }
}
