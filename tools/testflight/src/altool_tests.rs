use std::fs;

use crate::altool::{UploadRequest, extract_jwt_from_altool_stderr, upload_ipa, validate_jwt};
use crate::credentials::AppStoreConnectCredentials;
use crate::fake_runner::{FAKE_ALTOOL_JWT, FAKE_ALTOOL_JWT_STDERR, FakeRunner};

fn credentials() -> AppStoreConnectCredentials {
    AppStoreConnectCredentials {
        key_id: "KEYID".to_owned(),
        issuer_id: "issuer-id".to_owned(),
        private_key: "-----BEGIN PRIVATE KEY-----\nfake\n-----END PRIVATE KEY-----\n".to_owned(),
    }
}

fn temp_ipa() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    let ipa = dir.path().join("app.ipa");
    fs::write(&ipa, b"fake-ipa").expect("ipa");
    (dir, ipa)
}

#[test]
fn extracts_jwt_from_altool_stderr_banner() {
    let jwt = extract_jwt_from_altool_stderr(FAKE_ALTOOL_JWT_STDERR).expect("jwt extracted");
    assert_eq!(jwt, FAKE_ALTOOL_JWT);
}

#[test]
fn extract_jwt_rejects_empty_or_banner_only_without_echoing() {
    assert_eq!(
        extract_jwt_from_altool_stderr("").unwrap_err().to_string(),
        "xcrun altool --generate-jwt returned an empty token"
    );
    let banner_only = "Running altool at path '/Applications/Xcode.app/.../altool'...\n\n";
    let err = extract_jwt_from_altool_stderr(banner_only).expect_err("banner-only rejected");
    assert_eq!(
        err.to_string(),
        "xcrun altool --generate-jwt returned unexpected output"
    );
    assert!(!err.to_string().contains("Running altool"));
}

#[test]
fn rejects_multiline_or_malformed_jwt_output_without_echoing_it() {
    let err = validate_jwt("warning\nheader.payload.signature").expect_err("multiline jwt rejected");
    assert_eq!(
        err.to_string(),
        "xcrun altool --generate-jwt returned unexpected output"
    );
    assert!(validate_jwt("header.payload.signature").is_ok());
}

#[test]
fn upload_runs_apples_upload_for_an_ipa() {
    let (_dir, ipa) = temp_ipa();
    let runner = FakeRunner::default();
    upload_ipa(
        &runner,
        &credentials(),
        UploadRequest {
            ipa: &ipa,
            validate: false,
        },
    )
    .expect("upload");
    assert!(runner.has_call_containing("--upload-app"));
    assert!(!runner.has_call_containing("--validate-app"));
}

#[test]
fn upload_streams_apples_output_but_never_the_token() {
    let (_dir, ipa) = temp_ipa();
    let runner = FakeRunner::default();
    upload_ipa(
        &runner,
        &credentials(),
        UploadRequest {
            ipa: &ipa,
            validate: true,
        },
    )
    .expect("upload");
    let streamed = runner.streamed.borrow();
    assert!(
        streamed.iter().any(|call| call.contains("--validate-app")),
        "{streamed:?}"
    );
    assert!(
        streamed.iter().any(|call| call.contains("--upload-app")),
        "{streamed:?}"
    );
    assert!(
        !streamed.iter().any(|call| call.contains("--generate-jwt")),
        "{streamed:?}"
    );
}

#[test]
fn upload_with_validate_runs_apples_validation_first() {
    let (_dir, ipa) = temp_ipa();
    let runner = FakeRunner::default();
    upload_ipa(
        &runner,
        &credentials(),
        UploadRequest {
            ipa: &ipa,
            validate: true,
        },
    )
    .expect("upload");
    let calls = runner.calls.borrow().clone();
    let validate_at = calls
        .iter()
        .position(|call| call.contains("--validate-app"))
        .expect("validate");
    let upload_at = calls
        .iter()
        .position(|call| call.contains("--upload-app"))
        .expect("upload");
    assert!(validate_at < upload_at, "calls={calls:?}");
}

#[test]
fn upload_skips_the_upload_when_validation_fails() {
    let (_dir, ipa) = temp_ipa();
    let runner = FakeRunner::default().validate_fail();
    let err = upload_ipa(
        &runner,
        &credentials(),
        UploadRequest {
            ipa: &ipa,
            validate: true,
        },
    )
    .expect_err("validate fails");
    assert!(err.to_string().contains("Apple validation failed"), "{err}");
    assert!(!runner.has_call_containing("--upload-app"));
}

#[test]
fn upload_surfaces_an_altool_failure() {
    let (_dir, ipa) = temp_ipa();
    let runner = FakeRunner::default().upload_fail();
    let err = upload_ipa(
        &runner,
        &credentials(),
        UploadRequest {
            ipa: &ipa,
            validate: false,
        },
    )
    .expect_err("upload fails");
    assert!(err.to_string().contains("Apple upload failed"), "{err}");
}

#[test]
fn upload_fails_when_the_ipa_is_missing() {
    let runner = FakeRunner::default();
    let err = upload_ipa(
        &runner,
        &credentials(),
        UploadRequest {
            ipa: std::path::Path::new("/no/such.ipa"),
            validate: false,
        },
    )
    .expect_err("missing ipa");
    assert!(err.to_string().contains("IPA not found"), "{err}");
    assert!(runner.calls.borrow().is_empty());
}

#[cfg(unix)]
#[test]
fn staged_credentials_and_curl_directory_are_private() {
    use std::os::unix::fs::PermissionsExt;
    let (dir, path) = crate::altool::stage_private_key(&credentials()).expect("stage key");
    assert_eq!(fs::metadata(dir.path()).unwrap().permissions().mode() & 0o777, 0o700);
    assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(fs::read_to_string(path).unwrap(), credentials().private_key);
    let curl_dir = crate::secret_file::tempdir("testflight-curl-").unwrap();
    assert_eq!(
        fs::metadata(curl_dir.path()).unwrap().permissions().mode() & 0o777,
        0o700
    );
}
