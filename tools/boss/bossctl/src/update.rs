//! `bossctl update [--check]`: ask the running macOS app to check, install,
//! and restart into the latest Boss release.

use std::io::{Write, stderr};
use std::time::Duration;

use anyhow::{Result, bail};
use serde::Serialize;
use tokio::time::{Instant, sleep};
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
    // `--no-retry` is honoured by `ApiClient::connect` on the initial Start.
    // After that, polls use `try_connect_no_autostart` until this deadline.
    let deadline = crate::retry_overrides()
        .1
        .map(Duration::from_secs)
        .unwrap_or(DEFAULT_DEADLINE);
    let started = Instant::now();

    let api = ApiClient::connect(socket_path, PermissionHint::CoordinatorAllowed).await?;
    let snapshot = match start(&api, check_only).await {
        Ok(snapshot) => snapshot,
        Err(error) => {
            return fail(json, error);
        }
    };
    progress(&snapshot);
    if is_terminal(&snapshot, check_only) {
        return finish(json, check_only, snapshot);
    }

    let mut last = snapshot;
    loop {
        let remaining = deadline.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return fail(
                json,
                format!(
                    "timed out waiting for Boss to finish updating (last status: {})",
                    last.status
                ),
            );
        }
        sleep(POLL_INTERVAL.min(remaining)).await;
        match poll(socket_path).await {
            Poll::Snapshot(snapshot) => {
                if snapshot.status != last.status {
                    progress(&snapshot);
                }
                last = snapshot;
                if is_terminal(&last, check_only) {
                    return finish(json, check_only, last);
                }
            }
            Poll::Restarting => {
                if last.status != "restarting" {
                    last.status = "restarting".into();
                    progress(&last);
                }
            }
            Poll::TooOld(message) => return fail(json, message),
            Poll::Failed(message) => return fail(json, message),
        }
    }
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
        Code::Unavailable => PollClass::Restarting,
        Code::FailedPrecondition if message.contains("no Boss app session is registered") => PollClass::Restarting,
        Code::DeadlineExceeded | Code::Unimplemented => PollClass::TooOld,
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

fn is_terminal(snapshot: &UpdateSnapshot, check_only: bool) -> bool {
    matches!(
        snapshot.status.as_str(),
        "up_to_date" | "failed" | "rolled_back" | "refused" | "available"
    ) && (check_only || snapshot.status != "available")
}

pub(crate) fn version_prefix(value: &str) -> &str {
    value.split('-').next().unwrap_or(value)
}

pub(crate) fn install_succeeded(snapshot: &UpdateSnapshot) -> bool {
    if snapshot.status != "up_to_date" {
        return false;
    }
    if let Some(to) = snapshot.to.as_deref()
        && version_prefix(&snapshot.app_version) != version_prefix(to)
    {
        return false;
    }
    if snapshot.engine_version.is_empty() || snapshot.engine_version == "unknown" {
        return false;
    }
    version_prefix(&snapshot.engine_version) == version_prefix(&snapshot.app_version)
}

fn finish(json: bool, check_only: bool, snapshot: UpdateSnapshot) -> Result<()> {
    let ok = if check_only {
        matches!(snapshot.status.as_str(), "up_to_date" | "available")
    } else {
        install_succeeded(&snapshot)
    };
    emit(json, &snapshot, check_only);
    if ok {
        Ok(())
    } else {
        let reason = snapshot
            .reason
            .clone()
            .unwrap_or_else(|| format!("update ended as {}", snapshot.status));
        bail!("{reason}");
    }
}

fn fail(json: bool, message: String) -> Result<()> {
    let snapshot = UpdateSnapshot {
        status: "failed".into(),
        from: None,
        to: None,
        attempt: None,
        reason: Some(message.clone()),
        app_version: String::new(),
        engine_version: String::new(),
    };
    emit(json, &snapshot, false);
    bail!("{message}")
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
mod tests {
    use super::*;

    fn snap(status: &str, app: &str, engine: &str, to: Option<&str>) -> UpdateSnapshot {
        UpdateSnapshot {
            status: status.into(),
            from: Some("1.0.1690".into()),
            to: to.map(str::to_owned),
            attempt: Some("att_1".into()),
            reason: None,
            app_version: app.into(),
            engine_version: engine.into(),
        }
    }

    #[test]
    fn check_treats_available_as_terminal_success() {
        let snapshot = snap("available", "1.0.1690", "1.0.1690", Some("1.0.1711"));
        assert!(is_terminal(&snapshot, true));
        assert!(!is_terminal(&snapshot, false));
    }

    #[test]
    fn install_success_requires_matching_app_and_engine_versions() {
        assert!(install_succeeded(&snap(
            "up_to_date",
            "1.0.1711",
            "1.0.1711-dev-abc",
            Some("1.0.1711")
        )));
        assert!(!install_succeeded(&snap(
            "up_to_date",
            "1.0.1711",
            "unknown",
            Some("1.0.1711")
        )));
        assert!(!install_succeeded(&snap(
            "up_to_date",
            "1.0.1690",
            "1.0.1711",
            Some("1.0.1711")
        )));
        assert!(!install_succeeded(&snap(
            "rolled_back",
            "1.0.1690",
            "1.0.1690",
            Some("1.0.1711")
        )));
    }

    #[test]
    fn poll_classifies_restart_and_too_old() {
        assert_eq!(
            classify_poll(
                Code::FailedPrecondition,
                "no Boss app session is registered — launch (or relaunch) the Boss app (`open -a Boss`) and try again"
            ),
            PollClass::Restarting
        );
        assert_eq!(
            classify_poll(Code::Unavailable, "connection refused"),
            PollClass::Restarting
        );
        assert_eq!(classify_poll(Code::DeadlineExceeded, "app too old"), PollClass::TooOld);
        assert_eq!(classify_poll(Code::Unimplemented, "unknown method"), PollClass::TooOld);
        assert_eq!(classify_poll(Code::Internal, "boom"), PollClass::Failed);
    }

    #[test]
    fn engine_replaced_then_rollback_is_failure() {
        let snapshot = UpdateSnapshot {
            status: "rolled_back".into(),
            from: Some("1.0.1711".into()),
            to: Some("1.0.1690".into()),
            attempt: Some("att_rb".into()),
            reason: Some("first launch failed".into()),
            app_version: "1.0.1690".into(),
            engine_version: "1.0.1690".into(),
        };
        assert!(is_terminal(&snapshot, false));
        assert!(!install_succeeded(&snapshot));
    }
}
