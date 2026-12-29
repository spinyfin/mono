use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tempfile::TempDir;

use crate::credentials::AppStoreConnectCredentials;
use crate::runner::{Command, CommandRunner};

pub(crate) const ALTOOL_UPLOAD_TIMEOUT: Duration = Duration::from_secs(30 * 60);
pub(crate) const ALTOOL_JWT_TIMEOUT: Duration = Duration::from_secs(60);

/// Arguments for [`upload_ipa`].
pub struct UploadRequest<'a> {
    pub ipa: &'a Path,
    pub validate: bool,
}

/// Upload a finished IPA with `xcrun altool --upload-app`.
///
/// With `validate`, Apple's `--validate-app` runs first and the upload is
/// skipped if validation fails.
pub fn upload_ipa<R: CommandRunner>(
    runner: &R,
    credentials: &AppStoreConnectCredentials,
    request: UploadRequest<'_>,
) -> Result<()> {
    if !request.ipa.is_file() {
        bail!("IPA not found: {}", request.ipa.display());
    }
    let (_dir, key_file) = stage_private_key(credentials)?;
    if request.validate {
        run_altool(
            runner,
            credentials,
            &key_file,
            "validate-app",
            request.ipa,
            "Apple validation",
        )?;
    }
    run_altool(
        runner,
        credentials,
        &key_file,
        "upload-app",
        request.ipa,
        "Apple upload",
    )?;
    Ok(())
}

fn run_altool<R: CommandRunner>(
    runner: &R,
    credentials: &AppStoreConnectCredentials,
    key_file: &Path,
    action: &str,
    ipa: &Path,
    label: &str,
) -> Result<()> {
    let ipa = ipa.display().to_string();
    let key_file = key_file.display().to_string();
    let command = Command::new(
        "xcrun",
        [
            "altool",
            &format!("--{action}"),
            "--type",
            "ios",
            "--file",
            &ipa,
            "--apiKey",
            &credentials.key_id,
            "--apiIssuer",
            &credentials.issuer_id,
            "--p8-file-path",
            &key_file,
        ],
    );
    let output = runner
        .run_with_timeout(&command, ALTOOL_UPLOAD_TIMEOUT)
        .with_context(|| format!("failed to run {}", command.line()))?;
    if !output.stdout.is_empty() {
        print!("{}", output.stdout);
    }
    if !output.stderr.is_empty() {
        eprint!("{}", output.stderr);
    }
    if !output.success {
        bail!("{label} failed: `{}`", command.line());
    }
    Ok(())
}

pub(crate) fn generate_jwt<R: CommandRunner>(
    runner: &R,
    credentials: &AppStoreConnectCredentials,
    key_file: &Path,
) -> Result<String> {
    let key_file = key_file.display().to_string();
    let command = Command::new(
        "xcrun",
        [
            "altool",
            "--generate-jwt",
            "--apiKey",
            &credentials.key_id,
            "--apiIssuer",
            &credentials.issuer_id,
            "--p8-file-path",
            &key_file,
        ],
    );
    let output = runner
        .run_with_timeout(&command, ALTOOL_JWT_TIMEOUT)
        .with_context(|| format!("failed to run {}", command.line()))?;
    if !output.success {
        // Do not interpolate stdout/stderr: stderr may hold a live JWT.
        bail!("command failed: `{}` (status: failed)", command.line());
    }
    let jwt = extract_jwt_from_altool_stderr(&output.stderr)?;
    validate_jwt(&jwt)?;
    Ok(jwt)
}

pub(crate) fn stage_private_key(credentials: &AppStoreConnectCredentials) -> Result<(TempDir, PathBuf)> {
    let dir = tempfile::Builder::new()
        .prefix("testflight-key-")
        .tempdir()
        .context("failed to create a temporary directory for the App Store Connect key")?;
    let path = dir.path().join(format!("AuthKey_{}.p8", credentials.key_id));
    fs::write(&path, &credentials.private_key)
        .with_context(|| format!("failed to write App Store Connect private key `{}`", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).with_context(|| {
            format!(
                "failed to set permissions on App Store Connect private key `{}`",
                path.display()
            )
        })?;
    }
    Ok((dir, path))
}

fn is_jwt_shaped_line(line: &str) -> bool {
    let parts: Vec<&str> = line.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'))
}

/// `xcrun altool --generate-jwt` writes a banner plus the token to stderr, not stdout.
/// Extract the single JWT-shaped line without echoing raw output into errors.
pub(crate) fn extract_jwt_from_altool_stderr(stderr: &str) -> Result<String> {
    let candidates: Vec<&str> = stderr
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .filter(|line| is_jwt_shaped_line(line))
        .collect();
    match candidates.as_slice() {
        [jwt] => Ok((*jwt).to_string()),
        [] if stderr.trim().is_empty() => {
            bail!("xcrun altool --generate-jwt returned an empty token");
        }
        _ => bail!("xcrun altool --generate-jwt returned unexpected output"),
    }
}

pub(crate) fn validate_jwt(jwt: &str) -> Result<()> {
    if jwt.is_empty() {
        bail!("xcrun altool --generate-jwt returned an empty token");
    }
    if jwt.lines().count() != 1 || !is_jwt_shaped_line(jwt) {
        bail!("xcrun altool --generate-jwt returned unexpected output");
    }
    Ok(())
}
