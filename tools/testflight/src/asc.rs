use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::altool::{generate_jwt, stage_private_key};
use crate::credentials::AppStoreConnectCredentials;
use crate::notes::truncate_whats_new;
use crate::runner::{Command, CommandRunner};

const APP_STORE_CONNECT_API: &str = "https://api.appstoreconnect.apple.com/v1";
const CURL_TIMEOUT: Duration = Duration::from_secs(60);

/// Default wait: 90 attempts × 20 s = 30 minutes, matching production waits
/// that outlast Apple's 20-minute JWTs, so [`FinishRequest::jwt_refresh_after`]
/// mints a replacement during a long poll.
pub const DEFAULT_POLL_ATTEMPTS: usize = 90;
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(20);
pub const DEFAULT_JWT_REFRESH_AFTER: Duration = Duration::from_secs(15 * 60);

/// Arguments for [`finish`].
pub struct FinishRequest<'a> {
    pub bundle_id: &'a str,
    pub build_number: &'a str,
    pub notes: &'a str,
    pub wait_valid: bool,
    pub(crate) poll_attempts: usize,
    pub(crate) poll_interval: Duration,
    pub(crate) jwt_refresh_after: Duration,
}

impl<'a> FinishRequest<'a> {
    #[must_use]
    pub fn new(bundle_id: &'a str, build_number: &'a str, notes: &'a str, wait_valid: bool) -> Self {
        Self {
            bundle_id,
            build_number,
            notes,
            wait_valid,
            poll_attempts: DEFAULT_POLL_ATTEMPTS,
            poll_interval: DEFAULT_POLL_INTERVAL,
            jwt_refresh_after: DEFAULT_JWT_REFRESH_AFTER,
        }
    }
}

#[derive(Deserialize)]
struct Resource {
    id: String,
}

#[derive(Deserialize)]
struct ResourceList {
    data: Vec<Resource>,
}

#[derive(Deserialize)]
struct BetaBuildLocalization {
    id: String,
    attributes: BetaBuildLocalizationAttributes,
}

#[derive(Deserialize)]
struct BetaBuildLocalizationAttributes {
    locale: String,
}

#[derive(Deserialize)]
struct BetaBuildLocalizationList {
    data: Vec<BetaBuildLocalization>,
}

#[derive(Deserialize)]
struct BuildAttributes {
    #[serde(default, rename = "processingState")]
    processing_state: Option<String>,
}

#[derive(Deserialize)]
struct Build {
    #[serde(default)]
    attributes: Option<BuildAttributes>,
}

#[derive(Deserialize)]
struct BuildResponse {
    data: Build,
}

fn parse_resource_list(response: &str, resource_name: &str) -> Result<ResourceList> {
    serde_json::from_str(response).with_context(|| format!("invalid App Store Connect {resource_name} response"))
}

pub(crate) fn write_curl_config(path: &Path, jwt: &str) -> Result<()> {
    fs::write(
        path,
        format!("header = \"Authorization: Bearer {jwt}\"\nheader = \"Accept: application/vnd.api+json\"\n"),
    )
    .with_context(|| {
        format!(
            "failed to write App Store Connect curl configuration `{}`",
            path.display()
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).with_context(|| {
            format!(
                "failed to set permissions on App Store Connect curl configuration `{}`",
                path.display()
            )
        })?;
    }
    Ok(())
}

/// Wait for a build to appear in App Store Connect, write its en-US "What to
/// Test" text, and optionally wait until Apple marks it `VALID`.
///
/// Safe to run again on the same build: a second write updates the existing
/// `en-US` localization. A JWT is minted again during a long wait because
/// Apple's tokens last 20 minutes.
pub fn finish<R: CommandRunner>(
    runner: &R,
    credentials: &AppStoreConnectCredentials,
    request: FinishRequest<'_>,
) -> Result<()> {
    let whats_new = truncate_whats_new(request.notes.trim());
    if whats_new.is_empty() {
        bail!("TestFlight notes are empty");
    }
    let (_key_dir, key_file) = stage_private_key(credentials)?;
    let curl_dir = tempfile::Builder::new()
        .prefix("testflight-curl-")
        .tempdir()
        .context("failed to create a temporary directory for the App Store Connect curl configuration")?;
    let curl_config = curl_dir.path().join("curl.conf");
    let mut session = AscSession {
        runner,
        credentials,
        key_file: &key_file,
        curl_config: &curl_config,
        minted_at: SystemTime::UNIX_EPOCH,
        jwt_refresh_after: request.jwt_refresh_after,
    };
    session.mint()?;
    let publish_result = (|| -> Result<()> {
        let app_id = session.resolve_app_id(request.bundle_id)?;
        let build_id = session.wait_for_build_id(
            &app_id,
            request.build_number,
            request.poll_attempts,
            request.poll_interval,
        )?;
        session.upsert_en_us_localization(&build_id, &whats_new)?;
        println!(
            "Published en-US TestFlight release notes for build {}.",
            request.build_number
        );
        if request.wait_valid {
            session.wait_until_valid(
                &build_id,
                request.build_number,
                request.poll_attempts,
                request.poll_interval,
            )?;
        }
        Ok(())
    })();
    let cleanup_result = fs::remove_file(&curl_config).map_err(|err| {
        anyhow::anyhow!("failed to remove App Store Connect curl configuration after publishing release notes: {err}")
    });
    match (publish_result, cleanup_result) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(publish_err), Ok(())) => Err(publish_err),
        (Ok(()), Err(cleanup_err)) => Err(cleanup_err),
        (Err(publish_err), Err(cleanup_err)) => Err(anyhow::anyhow!("{publish_err}; {cleanup_err}")),
    }
}

struct AscSession<'a, R: CommandRunner> {
    runner: &'a R,
    credentials: &'a AppStoreConnectCredentials,
    key_file: &'a Path,
    curl_config: &'a Path,
    minted_at: SystemTime,
    jwt_refresh_after: Duration,
}

impl<'a, R: CommandRunner> AscSession<'a, R> {
    fn mint(&mut self) -> Result<()> {
        let jwt = generate_jwt(self.runner, self.credentials, self.key_file)?;
        write_curl_config(self.curl_config, &jwt)?;
        self.minted_at = self.runner.now();
        Ok(())
    }

    fn ensure_jwt(&mut self) -> Result<()> {
        let now = self.runner.now();
        if now
            .duration_since(self.minted_at)
            .is_ok_and(|elapsed| elapsed >= self.jwt_refresh_after)
        {
            self.mint()?;
        }
        Ok(())
    }

    fn resolve_app_id(&mut self, bundle_id: &str) -> Result<String> {
        self.ensure_jwt()?;
        let url = format!("{APP_STORE_CONNECT_API}/apps?filter[bundleId]={bundle_id}&limit=1");
        let apps = parse_resource_list(&self.asc_get(&url)?, "apps")?;
        apps.data
            .into_iter()
            .next()
            .map(|app| app.id)
            .ok_or_else(|| anyhow::anyhow!("App Store Connect app with bundle ID `{bundle_id}` was not found"))
    }

    fn wait_for_build_id(
        &mut self,
        app_id: &str,
        build_number: &str,
        attempts: usize,
        interval: Duration,
    ) -> Result<String> {
        let url = format!("{APP_STORE_CONNECT_API}/builds?filter[app]={app_id}&filter[version]={build_number}&limit=1");
        for attempt in 1..=attempts {
            self.ensure_jwt()?;
            let builds = parse_resource_list(&self.asc_get(&url)?, "builds")?;
            if let Some(build) = builds.data.into_iter().next() {
                return Ok(build.id);
            }
            if attempt < attempts {
                println!(
                    "Waiting for TestFlight build {build_number} to appear in App Store Connect ({attempt}/{attempts})."
                );
                self.runner.sleep(interval);
            }
        }
        bail!(
            "TestFlight build {build_number} did not appear in App Store Connect after {attempts} attempts; the IPA upload itself succeeded, but App Store Connect ingestion is still incomplete"
        );
    }

    fn existing_en_us_localization_id(&mut self, build_id: &str) -> Result<Option<String>> {
        self.ensure_jwt()?;
        let url = format!("{APP_STORE_CONNECT_API}/builds/{build_id}/betaBuildLocalizations?limit=200");
        let response = self.asc_get(&url)?;
        let localizations: BetaBuildLocalizationList =
            serde_json::from_str(&response).context("invalid App Store Connect beta build localizations response")?;
        Ok(localizations
            .data
            .into_iter()
            .find(|localization| localization.attributes.locale == "en-US")
            .map(|localization| localization.id))
    }

    fn upsert_en_us_localization(&mut self, build_id: &str, whats_new: &str) -> Result<()> {
        let attributes = serde_json::json!({ "whatsNew": whats_new });
        if let Some(localization_id) = self.existing_en_us_localization_id(build_id)? {
            let payload = serde_json::json!({
                "data": {
                    "type": "betaBuildLocalizations",
                    "id": localization_id,
                    "attributes": attributes,
                }
            })
            .to_string();
            return self.asc_mutate(
                "PATCH",
                &format!("{APP_STORE_CONNECT_API}/betaBuildLocalizations/{localization_id}"),
                &payload,
            );
        }
        let payload = serde_json::json!({
            "data": {
                "type": "betaBuildLocalizations",
                "attributes": {
                    "locale": "en-US",
                    "whatsNew": whats_new,
                },
                "relationships": {
                    "build": {
                        "data": {
                            "type": "builds",
                            "id": build_id,
                        }
                    }
                }
            }
        })
        .to_string();
        self.asc_mutate(
            "POST",
            &format!("{APP_STORE_CONNECT_API}/betaBuildLocalizations"),
            &payload,
        )
    }

    fn wait_until_valid(
        &mut self,
        build_id: &str,
        build_number: &str,
        attempts: usize,
        interval: Duration,
    ) -> Result<()> {
        let url = format!("{APP_STORE_CONNECT_API}/builds/{build_id}");
        for attempt in 1..=attempts {
            self.ensure_jwt()?;
            let response: BuildResponse =
                serde_json::from_str(&self.asc_get(&url)?).context("invalid App Store Connect build response")?;
            let state = response
                .data
                .attributes
                .as_ref()
                .and_then(|attributes| attributes.processing_state.as_deref())
                .unwrap_or("PROCESSING");
            match state {
                "VALID" => {
                    println!("TestFlight build {build_number} is VALID.");
                    return Ok(());
                }
                "INVALID" | "FAILED" => {
                    bail!("TestFlight build {build_number} processingState is {state}");
                }
                _ => {
                    if attempt < attempts {
                        println!(
                            "Waiting for TestFlight build {build_number} to become VALID ({attempt}/{attempts}, state={state})."
                        );
                        self.runner.sleep(interval);
                    }
                }
            }
        }
        bail!("TestFlight build {build_number} was not VALID after {attempts} attempts");
    }

    fn asc_get(&self, url: &str) -> Result<String> {
        let config = self.curl_config.display().to_string();
        let command = Command::new(
            "curl",
            ["--config", &config, "--globoff", "-sSL", "--fail-with-body", url],
        );
        self.capture_curl(&command)
    }

    fn asc_mutate(&self, method: &str, url: &str, payload: &str) -> Result<()> {
        let config = self.curl_config.display().to_string();
        let command = Command::new(
            "curl",
            [
                "--config",
                &config,
                "--globoff",
                "-sSL",
                "--fail-with-body",
                "-X",
                method,
                "-H",
                "Content-Type: application/json",
                "-d",
                payload,
                url,
            ],
        );
        self.capture_curl(&command).map(|_| ())
    }

    fn capture_curl(&self, command: &Command) -> Result<String> {
        let output = self
            .runner
            .run_with_timeout(command, CURL_TIMEOUT)
            .with_context(|| format!("failed to run {}", command.line()))?;
        if !output.success {
            let stdout = output.stdout.trim();
            let stderr = output.stderr.trim();
            let mut details = Vec::new();
            if !stdout.is_empty() {
                details.push(format!("stdout: {stdout}"));
            }
            if !stderr.is_empty() {
                details.push(format!("stderr: {stderr}"));
            }
            if details.is_empty() {
                bail!("command failed: `{}`", command.line());
            }
            bail!("command failed: `{}`, {}", command.line(), details.join(", "));
        }
        Ok(output.stdout)
    }
}

#[cfg(test)]
pub(crate) fn parse_resource_list_for_test(response: &str, resource_name: &str) -> Result<Vec<String>> {
    Ok(parse_resource_list(response, resource_name)?
        .data
        .into_iter()
        .map(|resource| resource.id)
        .collect())
}

#[cfg(test)]
pub(crate) fn en_us_localization_id_from_json(response: &str) -> Result<Option<String>> {
    let localizations: BetaBuildLocalizationList =
        serde_json::from_str(response).context("invalid App Store Connect beta build localizations response")?;
    Ok(localizations
        .data
        .into_iter()
        .find(|localization| localization.attributes.locale == "en-US")
        .map(|localization| localization.id))
}
