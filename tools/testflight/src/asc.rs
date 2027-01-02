use std::path::Path;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::altool::{generate_jwt, stage_private_key};
use crate::credentials::AppStoreConnectCredentials;
use crate::notes::truncate_whats_new;
use crate::runner::{Command, CommandRunner};

pub const APP_STORE_CONNECT_API: &str = "https://api.appstoreconnect.apple.com/v1";
const CURL_TIMEOUT: Duration = Duration::from_secs(60);
/// curl `-w` format: the HTTP status on its own line after the body.
const CURL_WRITE_STATUS: &str = r"\n%{http_code}";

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
struct App {
    id: String,
    attributes: AppAttributes,
}

#[derive(Deserialize)]
struct AppAttributes {
    #[serde(rename = "bundleId")]
    bundle_id: String,
}

#[derive(Deserialize)]
struct AppList {
    data: Vec<App>,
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

/// Pick the `en-US` entry out of a beta build localizations response.
pub(crate) fn en_us_localization_id(response: &str) -> Result<Option<String>> {
    let localizations: BetaBuildLocalizationList =
        serde_json::from_str(response).context("invalid App Store Connect beta build localizations response")?;
    Ok(localizations
        .data
        .into_iter()
        .find(|localization| localization.attributes.locale == "en-US")
        .map(|localization| localization.id))
}

/// A failed App Store Connect request, and whether asking again could help.
#[derive(Debug)]
struct CurlError {
    message: String,
    retryable: bool,
}

impl std::fmt::Display for CurlError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for CurlError {}

/// `000` means no response arrived, and a 2xx on a failed curl means the body
/// was cut short. Other statuses outside 408, 429 and 5xx will not change.
fn is_retryable_status(status: u16) -> bool {
    matches!(status, 0 | 200..=299 | 408 | 429 | 500..=599)
}

pub(crate) fn write_curl_config(path: &Path, jwt: &str) -> Result<()> {
    crate::secret_file::write(
        path,
        &format!("header = \"Authorization: Bearer {jwt}\"\nheader = \"Accept: application/vnd.api+json\"\n"),
    )
    .with_context(|| {
        format!(
            "failed to write App Store Connect curl configuration `{}`",
            path.display()
        )
    })?;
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
    let curl_dir = crate::secret_file::tempdir("testflight-curl-")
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

    /// Retry the whole operation so uncertain writes are reconciled by a read.
    fn retry<T>(&mut self, mut operation: impl FnMut(&mut Self) -> Result<T>) -> Result<T> {
        const ATTEMPTS: usize = 3;
        for attempt in 1..=ATTEMPTS {
            match operation(self) {
                Ok(value) => return Ok(value),
                Err(error)
                    if attempt < ATTEMPTS && error.downcast_ref::<CurlError>().is_some_and(|error| error.retryable) =>
                {
                    println!("App Store Connect request failed ({attempt}/{ATTEMPTS}), retrying: {error}");
                    self.runner.sleep(Duration::from_secs(5 * attempt as u64));
                }
                Err(error) => return Err(error),
            }
        }
        unreachable!("the last attempt returns")
    }

    fn resolve_app_id(&mut self, bundle_id: &str) -> Result<String> {
        // The filter can also match longer bundle IDs, so compare exactly.
        let url = format!("{APP_STORE_CONNECT_API}/apps?filter[bundleId]={bundle_id}&limit=200");
        let apps: AppList = serde_json::from_str(&self.retry(|session| {
            session.ensure_jwt()?;
            Ok(session.asc_get(&url)?)
        })?)
        .context("invalid App Store Connect apps response")?;
        apps.data
            .into_iter()
            .find(|app| app.attributes.bundle_id == bundle_id)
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
            let Some(response) = self.poll_get(&url, attempt, attempts, interval)? else {
                continue;
            };
            let builds = parse_resource_list(&response, "builds")?;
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
        en_us_localization_id(&self.asc_get(&url)?)
    }

    fn upsert_en_us_localization(&mut self, build_id: &str, whats_new: &str) -> Result<()> {
        self.retry(|session| session.upsert_en_us_localization_once(build_id, whats_new))
    }

    fn upsert_en_us_localization_once(&mut self, build_id: &str, whats_new: &str) -> Result<()> {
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
            let Some(response) = self.poll_get(&url, attempt, attempts, interval)? else {
                continue;
            };
            let response: BuildResponse =
                serde_json::from_str(&response).context("invalid App Store Connect build response")?;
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

    /// One GET inside a polling loop. A retryable failure with attempts left
    /// is logged, slept on and reported as `None`; any other failure is final.
    fn poll_get(&mut self, url: &str, attempt: usize, attempts: usize, interval: Duration) -> Result<Option<String>> {
        self.ensure_jwt()?;
        match self.asc_get(url) {
            Ok(response) => Ok(Some(response)),
            Err(error) if error.retryable && attempt < attempts => {
                println!("App Store Connect request failed ({attempt}/{attempts}), retrying: {error}");
                self.runner.sleep(interval);
                Ok(None)
            }
            Err(error) => Err(error.into()),
        }
    }

    // `-q` must come first: it stops curl loading the user's curlrc, which
    // could log the Authorization header.
    fn asc_get(&self, url: &str) -> Result<String, CurlError> {
        let config = self.curl_config.display().to_string();
        let command = Command::new(
            "curl",
            [
                "-q",
                "--config",
                &config,
                "--globoff",
                "-sSL",
                "--fail-with-body",
                "-w",
                CURL_WRITE_STATUS,
                url,
            ],
        );
        self.capture_curl(&command)
    }

    fn asc_mutate(&self, method: &str, url: &str, payload: &str) -> Result<()> {
        let config = self.curl_config.display().to_string();
        let command = Command::new(
            "curl",
            [
                "-q",
                "--config",
                &config,
                "--globoff",
                "-sSL",
                "--fail-with-body",
                "-w",
                CURL_WRITE_STATUS,
                "-X",
                method,
                "-H",
                "Content-Type: application/json",
                "-d",
                payload,
                url,
            ],
        );
        self.capture_curl(&command)?;
        Ok(())
    }

    /// Run curl and return the response body, without the status line that
    /// [`CURL_WRITE_STATUS`] appends.
    fn capture_curl(&self, command: &Command) -> Result<String, CurlError> {
        let output = self
            .runner
            .run_with_timeout(command, CURL_TIMEOUT)
            .map_err(|error| CurlError {
                message: format!("failed to run {}: {error}", command.line()),
                retryable: true,
            })?;
        let (body, status) = output.stdout.rsplit_once('\n').unwrap_or((output.stdout.as_str(), ""));
        if !output.success {
            let status = status.trim().parse().unwrap_or(0);
            let mut message = format!("command failed: `{}`, HTTP status {status:03}", command.line());
            for (name, stream) in [("stdout", body), ("stderr", output.stderr.as_str())] {
                if !stream.trim().is_empty() {
                    message.push_str(&format!(", {name}: {}", stream.trim()));
                }
            }
            return Err(CurlError {
                message,
                retryable: is_retryable_status(status),
            });
        }
        Ok(body.to_owned())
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
