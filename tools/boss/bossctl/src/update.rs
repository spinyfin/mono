//! `bossctl update [--check]`: ask the running macOS app to check, install,
//! and restart into the latest Boss release.

use std::io::{Write, stderr};
use std::time::Duration;

use anyhow::{Result, bail};
use serde::Serialize;
use tokio::time::{Instant, sleep, timeout_at};
use tonic::Code;

use crate::api_client::{ApiCallOutcome, ApiClient, PermissionHint, request};
use boss_protocol_client_operator::v1::{
    self as proto, AppUpdateResponse, AppUpdateStatus, GetAppUpdateStatusRequest, StartAppUpdateRequest,
    settings_service_client::SettingsServiceClient,
};

const START_PATH: &str = "/boss.client.v1.SettingsService/StartAppUpdate";
const STATUS_PATH: &str = "/boss.client.v1.SettingsService/GetAppUpdateStatus";
const POLL_INTERVAL: Duration = Duration::from_millis(500);
const DEFAULT_DEADLINE: Duration = Duration::from_secs(600);

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct UpdateJson {
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attempt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub(crate) struct UpdateSnapshot {
    pub status: String,
    pub from: Option<String>,
    pub to: Option<String>,
    pub attempt: Option<String>,
    pub reason: Option<String>,
    pub app_version: String,
    pub engine_version: String,
}

impl UpdateSnapshot {
    fn from_proto(reply: AppUpdateResponse) -> Self {
        Self {
            status: status_name(reply.status).to_owned(),
            from: reply.from,
            to: reply.to,
            attempt: reply.attempt,
            reason: reply.reason,
            app_version: reply.app_version,
            engine_version: reply.engine_version,
        }
    }

    fn json(&self) -> UpdateJson {
        UpdateJson {
            status: self.status.clone(),
            from: self.from.clone(),
            to: self.to.clone(),
            attempt: self.attempt.clone(),
            reason: self.reason.clone(),
        }
    }
}

pub(crate) async fn run(socket_path: &Option<String>, json: bool, check_only: bool) -> Result<()> {
    let limit = crate::retry_overrides()
        .1
        .map(Duration::from_secs)
        .unwrap_or(DEFAULT_DEADLINE);
    let report = drive(socket_path, check_only, Instant::now() + limit).await;
    emit(json, &report.snapshot, check_only);
    match report.error {
        None => Ok(()),
        Some(reason) => bail!("{reason}"),
    }
}

/// How `bossctl update` ended: what to print, and why it failed if it did.
struct Report {
    snapshot: UpdateSnapshot,
    error: Option<String>,
}

/// Start the update and wait for its outcome, across the engine and app
/// restart. No await here outlives `deadline`.
async fn drive(socket_path: &Option<String>, check_only: bool, deadline: Instant) -> Report {
    // `--no-retry` is honoured by `ApiClient::connect` on the initial Start.
    // After that, polls use `try_connect_no_autostart` until the deadline.
    let connecting = ApiClient::connect(socket_path, PermissionHint::CoordinatorAllowed);
    let api = match timeout_at(deadline, connecting).await {
        Ok(Ok(api)) => api,
        Ok(Err(error)) => {
            return fail(
                None,
                format!("{error:#} — if the Boss app is not running, launch it (`open -a Boss`) and try again"),
            );
        }
        Err(_) => return fail(None, "timed out connecting to the Boss engine".into()),
    };
    let mut last = match timeout_at(deadline, start(&api, check_only)).await {
        Ok(Ok(snapshot)) => snapshot,
        Ok(Err(error)) => return fail(None, error),
        Err(_) => return fail(None, "timed out asking Boss to start the update".into()),
    };
    progress(&last);
    let mut restarted = false;
    loop {
        if is_settled(&last, check_only, restarted) {
            return finish(check_only, last);
        }
        if Instant::now() >= deadline {
            break;
        }
        sleep(POLL_INTERVAL.min(deadline - Instant::now())).await;
        let Ok(polled) = timeout_at(deadline, poll(socket_path)).await else {
            break;
        };
        match polled {
            Poll::Snapshot(mut snapshot) => {
                carry_identity(&last, &mut snapshot);
                if snapshot.status != last.status {
                    progress(&snapshot);
                }
                restarted |= snapshot.status == "restarting";
                last = snapshot;
            }
            Poll::Restarting => {
                restarted = true;
                if last.status != "restarting" {
                    last.status = "restarting".into();
                    progress(&last);
                }
            }
            Poll::TooOld(message) | Poll::Failed(message) => return fail(Some(last), message),
        }
    }
    let mut message = format!(
        "timed out waiting for Boss to finish updating (last status: {})",
        last.status
    );
    if restarted && !last.app_version.is_empty() && !engine_matches_app(&last) {
        message.push_str(&format!(
            "; the app is {} but the engine is {}",
            last.app_version, last.engine_version
        ));
    }
    fail(Some(last), message)
}

/// The relaunched app may not know which update it came from, so the first
/// `from`, `to` and `attempt` seen are kept for the rest of the wait.
fn carry_identity(previous: &UpdateSnapshot, next: &mut UpdateSnapshot) {
    let keep = |old: &Option<String>, new: &mut Option<String>| {
        if let Some(old) = old.as_ref().filter(|value| !value.is_empty()) {
            *new = Some(old.clone());
        }
    };
    keep(&previous.from, &mut next.from);
    keep(&previous.to, &mut next.to);
    keep(&previous.attempt, &mut next.attempt);
}

async fn start(api: &ApiClient, check_only: bool) -> Result<UpdateSnapshot, String> {
    let client = SettingsServiceClient::new(api.channel());
    match api
        .call_outcome_with_status(START_PATH, || {
            let mut client = client.clone();
            async move {
                client
                    .start_app_update(request(StartAppUpdateRequest { check_only }))
                    .await
            }
        })
        .await
    {
        Ok(ApiCallOutcome::Ok(response)) => Ok(UpdateSnapshot::from_proto(response.into_inner())),
        Ok(ApiCallOutcome::DisabledByFlag { flag, message }) => Err(format!(
            "{message}; run `bossctl flags set {flag} on` to enable `bossctl update`"
        )),
        Err(status) => Err(explain_start(*status)),
    }
}

enum Poll {
    Snapshot(UpdateSnapshot),
    Restarting,
    TooOld(String),
    Failed(String),
}

async fn poll(socket_path: &Option<String>) -> Poll {
    let api = match ApiClient::try_connect_no_autostart(socket_path, PermissionHint::CoordinatorAllowed).await {
        Ok(Some(api)) => api,
        Ok(None) => return Poll::Restarting,
        Err(error) => return Poll::Failed(error.to_string()),
    };
    let client = SettingsServiceClient::new(api.channel());
    match api
        .call_outcome_with_status(STATUS_PATH, || {
            let mut client = client.clone();
            async move {
                client
                    .get_app_update_status(request(GetAppUpdateStatusRequest {}))
                    .await
            }
        })
        .await
    {
        Ok(ApiCallOutcome::Ok(response)) => Poll::Snapshot(UpdateSnapshot::from_proto(response.into_inner())),
        Ok(ApiCallOutcome::DisabledByFlag { flag, message }) => {
            Poll::Failed(format!("{message}; run `bossctl flags set {flag} on`"))
        }
        Err(status) => match classify_poll(status.code(), status.message()) {
            PollClass::Restarting => Poll::Restarting,
            PollClass::TooOld => Poll::TooOld(status.message().to_owned()),
            PollClass::Failed => Poll::Failed(status.message().to_owned()),
        },
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PollClass {
    Restarting,
    TooOld,
    Failed,
}

fn classify_poll(code: Code, message: &str) -> PollClass {
    match code {
        // A slow reply is normal while the app restarts; the deadline decides.
        Code::Unavailable | Code::DeadlineExceeded => PollClass::Restarting,
        Code::FailedPrecondition if message.contains(boss_protocol::NO_APP_SESSION_MESSAGE) => PollClass::Restarting,
        Code::Unimplemented => PollClass::TooOld,
        _ => PollClass::Failed,
    }
}

fn explain_start(status: tonic::Status) -> String {
    match status.code() {
        Code::FailedPrecondition => status.message().to_owned(),
        Code::DeadlineExceeded | Code::Unimplemented => {
            format!(
                "this Boss app is too old to support `bossctl update` ({})",
                status.message()
            )
        }
        Code::Unavailable => {
            format!(
                "{} — launch the Boss app (`open -a Boss`) and try again",
                status.message()
            )
        }
        _ => status.message().to_owned(),
    }
}

fn is_settled(snapshot: &UpdateSnapshot, check_only: bool, restarted: bool) -> bool {
    match snapshot.status.as_str() {
        "failed" | "rolled_back" | "refused" => true,
        status if check_only => matches!(status, "up_to_date" | "available"),
        // With a target, only the new app and a matching engine settle it. A
        // freshly launched app may report `idle`.
        "idle" | "up_to_date" if snapshot.to.is_some() => runs_target(snapshot),
        // The new app can register before the old engine is replaced.
        "up_to_date" => !restarted || engine_matches_app(snapshot),
        _ => false,
    }
}

pub(crate) fn version_prefix(value: &str) -> &str {
    value.split('-').next().unwrap_or(value)
}

fn engine_matches_app(snapshot: &UpdateSnapshot) -> bool {
    !snapshot.engine_version.is_empty()
        && snapshot.engine_version != "unknown"
        && version_prefix(&snapshot.engine_version) == version_prefix(&snapshot.app_version)
}

fn runs_target(snapshot: &UpdateSnapshot) -> bool {
    snapshot
        .to
        .as_deref()
        .is_some_and(|to| version_prefix(&snapshot.app_version) == version_prefix(to))
        && engine_matches_app(snapshot)
}

pub(crate) fn install_succeeded(snapshot: &UpdateSnapshot) -> bool {
    snapshot.status == "up_to_date"
        && if snapshot.to.is_some() {
            runs_target(snapshot)
        } else {
            engine_matches_app(snapshot)
        }
}

fn finish(check_only: bool, mut snapshot: UpdateSnapshot) -> Report {
    let ok = if check_only {
        matches!(snapshot.status.as_str(), "up_to_date" | "available")
    } else {
        // `idle` only settles once the target is running.
        if snapshot.status == "idle" {
            snapshot.status = "up_to_date".into();
        }
        install_succeeded(&snapshot)
    };
    // The app has nothing to install, so only the engine can be out of step.
    if !ok && snapshot.status == "up_to_date" {
        let engine = match snapshot.engine_version.as_str() {
            "" => "unknown",
            version => version,
        };
        let message = format!(
            "the Boss app is up to date ({}) but the engine is {engine}; quit and reopen Boss, then try again",
            snapshot.app_version
        );
        return fail(Some(snapshot), message);
    }
    let error = (!ok).then(|| {
        snapshot
            .reason
            .clone()
            .unwrap_or_else(|| format!("update ended as {}", snapshot.status))
    });
    Report { snapshot, error }
}

/// A failed report that keeps what `last` already said about the update.
fn fail(last: Option<UpdateSnapshot>, message: String) -> Report {
    let mut snapshot = last.unwrap_or_else(|| UpdateSnapshot {
        status: String::new(),
        from: None,
        to: None,
        attempt: None,
        reason: None,
        app_version: String::new(),
        engine_version: String::new(),
    });
    snapshot.status = "failed".into();
    snapshot.reason = Some(message.clone());
    Report {
        snapshot,
        error: Some(message),
    }
}

fn emit(json: bool, snapshot: &UpdateSnapshot, check_only: bool) {
    if json {
        println!(
            "{}",
            serde_json::to_string(&snapshot.json()).expect("UpdateJson serializes")
        );
        return;
    }
    let message = match snapshot.status.as_str() {
        "up_to_date" if snapshot.to.is_some() => format!(
            "Updated Boss from {} to {}",
            snapshot.from.as_deref().unwrap_or("unknown"),
            snapshot.to.as_deref().unwrap_or(&snapshot.app_version)
        ),
        "up_to_date" => format!("Boss is up to date ({})", snapshot.app_version),
        "available" if check_only => format!(
            "Update available: {} → {}",
            snapshot.from.as_deref().unwrap_or(&snapshot.app_version),
            snapshot.to.as_deref().unwrap_or("unknown")
        ),
        _ => snapshot
            .reason
            .clone()
            .unwrap_or_else(|| format!("update status: {}", snapshot.status)),
    };
    println!("{message}");
}

fn progress(snapshot: &UpdateSnapshot) {
    let _ = writeln!(stderr(), "{}", snapshot.status.replace('_', " "));
}

fn status_name(status: i32) -> &'static str {
    match proto::AppUpdateStatus::try_from(status).unwrap_or(AppUpdateStatus::Unspecified) {
        AppUpdateStatus::Idle => "idle",
        AppUpdateStatus::Checking => "checking",
        AppUpdateStatus::Available => "available",
        AppUpdateStatus::Downloading => "downloading",
        AppUpdateStatus::Installing => "installing",
        AppUpdateStatus::Restarting => "restarting",
        AppUpdateStatus::UpToDate => "up_to_date",
        AppUpdateStatus::Failed => "failed",
        AppUpdateStatus::RolledBack => "rolled_back",
        AppUpdateStatus::Refused => "refused",
        AppUpdateStatus::Unspecified => "unspecified",
    }
}

#[cfg(test)]
#[path = "update_tests.rs"]
mod tests;
