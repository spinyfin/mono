//! Folds the merge ledger's rows into the few things that happened: a request,
//! its stay in the merge queue, and how it ended. Every row stays readable as a
//! record under `merge_records` on the event it was folded into.

use std::collections::{HashMap, HashSet};

use boss_engine_storage_values::merge_ledger::MergeLedgerEvent;
use boss_protocol::{WorkItemHistoryEvent, WorkItemHistoryEventKind as Kind};
use serde_json::{Map, Value, json};

use crate::{format_duration, humanize_code, plain_merge_reason, short_pr_label};

/// A wait shorter than this did not last.
const LASTING_SECS: i64 = 60;
const RECORDS: &str = "merge_records";

/// Where a request's events sit in the output.
#[derive(Default)]
struct Entries {
    asked: Option<usize>,
    /// The first entry stays stable after the queue stay ends.
    first: Option<usize>,
    queued: Option<usize>,
    /// The latest queue-removal entry, whose reason a later row may sharpen.
    dequeued: Option<usize>,
    /// The latest event, which absorbs internal steps.
    host: Option<usize>,
}

/// How far the press got, going by the rows after it.
#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Progress {
    /// Only asked: nothing shows the request was taken up.
    #[default]
    Asked,
    TakenUp,
    StoppedShort,
}

#[derive(Default)]
struct Seen {
    pressed: bool,
    progress: Progress,
    used_trunk_queue: bool,
    removed_from_queue: bool,
    ended: bool,
}

/// One press of Merge and everything recorded until it ended.
#[derive(Default)]
struct Request {
    entries: Entries,
    seen: Seen,
    merged_at: Option<i64>,
    open: Open,
    /// Boss holds a standing request, which records its own end.
    accepted: bool,
}

/// Rows held until what follows them says how to show them.
#[derive(Default)]
struct Open {
    wait: Option<(String, WorkItemHistoryEvent)>,
    /// A retired merge submission that nothing has followed yet.
    stopped: Option<(String, WorkItemHistoryEvent)>,
}

#[derive(Default)]
struct Folder {
    out: Vec<Option<WorkItemHistoryEvent>>,
    requests: Vec<Request>,
    current: HashMap<String, usize>,
    merged: HashMap<String, usize>,
    /// PRs with a request Boss still holds, whichever press it came from.
    standing: HashSet<String>,
}

fn text<'a>(event: &'a WorkItemHistoryEvent, key: &str) -> Option<&'a str> {
    event
        .metadata
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

fn is_generic_dequeue_reason(reason: &str) -> bool {
    reason.is_empty() || reason == "dequeued"
}

fn pr_of(event: &WorkItemHistoryEvent) -> String {
    event
        .links
        .iter()
        .find(|link| link.target.contains("/pull/"))
        .map(|link| link.target.clone())
        .unwrap_or_default()
}

fn named(what: String, pr_url: &str) -> String {
    if pr_url.is_empty() {
        what
    } else {
        format!("{what}: {}", short_pr_label(pr_url))
    }
}

/// Everything one ledger row said, kept whatever event it ends up in.
fn record(event: &WorkItemHistoryEvent) -> Value {
    let mut record = Map::new();
    for (name, key) in [
        ("audit_id", "audit_id"),
        ("event", "merge_event"),
        ("reason", "reason_code"),
        ("basis", "basis"),
        ("intent_id", "intent_id"),
        ("classification", "classification"),
        ("head_sha", "head_sha"),
        ("surface", "surface"),
        ("origin", "origin"),
        ("decision_id", "decision_id"),
        ("policy_digest", "policy_digest"),
    ] {
        if let Some(value) = event.metadata.get(key).filter(|v| !v.is_null()) {
            record.insert(name.into(), value.clone());
        }
    }
    if let Some(time) = event.occurred_at_epoch_s {
        record.insert("time".into(), json!(time));
    }
    if let Some(actor) = &event.actor {
        record.insert("actor".into(), json!(actor));
    }
    if let Some(detail) = event.detail.as_deref().filter(|d| !d.is_empty()) {
        record.insert("detail".into(), json!(detail));
    }
    Value::Object(record)
}

fn add_step(host: &mut WorkItemHistoryEvent, step: &WorkItemHistoryEvent) {
    for (key, value) in &step.metadata {
        host.metadata.entry(key.clone()).or_insert_with(|| value.clone());
    }
    let records = host.metadata.entry(RECORDS.into()).or_insert_with(|| json!([]));
    if let Some(records) = records.as_array_mut() {
        records.push(record(step));
    }
}

fn wait_subject(reason: &str) -> Option<&'static str> {
    Some(match reason {
        "waiting_for_ci" => "CI",
        "waiting_for_checks" => "required checks",
        "waiting_for_ci_fix" => "a CI fix",
        "waiting_for_review" => "review",
        "waiting_for_conflict_resolution" => "conflict resolution",
        "waiting_for_mergeability" => "GitHub to report mergeability",
        "waiting_for_auto_merge_disarm" => "auto-merge to be turned off",
        "waiting_for_queue" => "the merge queue",
        _ => return None,
    })
}

impl Folder {
    /// Append `event` as its own entry, listing itself as its first step.
    fn push(&mut self, mut event: WorkItemHistoryEvent, kind: Kind, title: String) -> usize {
        let record = record(&event);
        event.kind = kind;
        event.title = title;
        event.metadata.insert(RECORDS.into(), json!([record]));
        self.out.push(Some(event));
        self.out.len() - 1
    }

    fn step(&mut self, index: usize, event: &WorkItemHistoryEvent) {
        if let Some(host) = self.out[index].as_mut() {
            add_step(host, event);
        }
    }

    /// The request this PR's next row belongs to; `fresh` starts another.
    fn request(&mut self, pr: &str, fresh: bool) -> usize {
        match self.current.get(pr) {
            Some(&index) if !fresh => index,
            _ => {
                self.requests.push(Request::default());
                self.current.insert(pr.to_owned(), self.requests.len() - 1);
                self.requests.len() - 1
            }
        }
    }

    /// Whether the request is still standing, or already recorded its own end,
    /// when an attempt to merge fails. The writers record the standing request
    /// before the failure. A failed merge queue submission is always terminal.
    fn survives(&self, r: usize, pr: &str, reason: &str, classification: Option<&str>) -> bool {
        if reason == "trunk_submit_error" {
            return false;
        }
        // A later press that was refused leaves the earlier request retrying.
        let retried = matches!(
            classification,
            Some("waiting_for_checks" | "mergeability_unsettled" | "not_answered")
        );
        self.requests[r].accepted || retried && self.standing.contains(pr)
    }

    /// Fold `event` into the request's latest entry, or open the request with it.
    fn absorb(&mut self, r: usize, pr: &str, event: WorkItemHistoryEvent) {
        match self.requests[r].entries.host {
            Some(host) => self.step(host, &event),
            None => self.ask(r, pr, event),
        }
    }

    fn ask(&mut self, r: usize, pr: &str, event: WorkItemHistoryEvent) {
        // Retitled by `finish`, once it is known how the request went.
        let index = self.push(event, Kind::MergeRequested, named("Merge requested".into(), pr));
        self.requests[r].entries.asked = Some(index);
        self.requests[r].entries.first.get_or_insert(index);
        self.requests[r].entries.host = Some(index);
    }

    fn separate(&mut self, r: usize, event: WorkItemHistoryEvent, kind: Kind, title: String) {
        let index = self.push(event, kind, title);
        self.requests[r].entries.first.get_or_insert(index);
        self.requests[r].entries.host = Some(index);
    }

    /// End an open wait at `until`: its own entry if it lasted, else a step.
    fn close_wait(&mut self, r: usize, pr: &str, until: Option<i64>, ongoing: bool) {
        let Some((reason, event)) = self.requests[r].open.wait.take() else {
            return;
        };
        let lasted = event.occurred_at_epoch_s.zip(until).map(|(start, end)| end - start);
        // Waiting for the queue after joining it is what being queued means.
        let in_queue = reason == "waiting_for_queue" && self.requests[r].entries.queued.is_some();
        match lasted {
            Some(secs) if secs >= LASTING_SECS && !in_queue => {
                let how_long = format_duration(secs - secs % 60);
                let title = match (wait_subject(&reason), ongoing) {
                    (Some(subject), false) => format!("Merge waited {how_long} for {subject}"),
                    (Some(subject), true) => format!("Merge waiting for {subject}"),
                    (None, false) => format!("Merge waited {how_long} ({})", humanize_code(&reason)),
                    (None, true) => format!("Merge waiting ({})", humanize_code(&reason)),
                };
                self.push(event, Kind::MergeDeferred, named(title, pr));
            }
            _ => self.absorb(r, pr, event),
        }
    }

    fn add(&mut self, event: WorkItemHistoryEvent) {
        use MergeLedgerEvent as E;
        let pr = pr_of(&event);
        let name = text(&event, "merge_event").unwrap_or("unknown").to_owned();
        let reason = text(&event, "reason_code").unwrap_or_default().to_owned();
        let why = if reason.is_empty() {
            String::new()
        } else {
            format!(" ({})", humanize_code(&reason))
        };
        let plain_reason = plain_merge_reason(&reason);
        let plain_why = if plain_reason.is_empty() {
            String::new()
        } else {
            format!(" ({plain_reason})")
        };
        let Some(mut name) = E::parse(&name) else {
            let title = format!("Merge record: {}", humanize_code(&name));
            self.push(event, Kind::MergeNote, named(title, &pr));
            return;
        };
        if name == E::HistoricalState {
            name = match text(&event, "status").or(event.outcome.as_deref()) {
                Some("merged") => E::Merged,
                Some("active" | "requested") => E::Accepted,
                _ => E::Cleared,
            };
        }

        let open = self.current.get(&pr).map(|&r| &self.requests[r]);
        let ended = open.is_some_and(|request| request.seen.ended);
        let fresh = match name {
            E::Requested => open.is_some_and(|request| request.seen.pressed || request.seen.ended),
            E::Accepted | E::Enqueued | E::MergeAttempted => ended,
            _ => false,
        };
        // The request being replaced keeps the wait it was in.
        if fresh && let Some(&replaced) = self.current.get(&pr) {
            self.close_wait(replaced, &pr, event.occurred_at_epoch_s, false);
        }
        let r = self.request(&pr, fresh);
        if !matches!(name, E::Requested | E::OwnerOverride | E::ConfirmationRequired) {
            let progress = &mut self.requests[r].seen.progress;
            if *progress == Progress::Asked {
                *progress = Progress::TakenUp;
            }
        }
        match name {
            E::Accepted => {
                self.standing.insert(pr.clone());
            }
            E::Cleared | E::Merged => {
                self.standing.remove(&pr);
            }
            _ => {}
        }
        // A failed attempt the request outlives moves nothing on: the wait it
        // is in continues, and nothing stopped short.
        if name == E::AttemptFailed && self.survives(r, &pr, &reason, text(&event, "classification")) {
            self.absorb(r, &pr, event);
            return;
        }
        // Anything that moves the merge on shows a retired submission was a step.
        if !matches!(
            name,
            E::Accepted | E::OwnerOverride | E::Deferred | E::ConfirmationRequired | E::DisarmFailed
        ) && let Some((_, stopped)) = self.requests[r].open.stopped.take()
        {
            self.absorb(r, &pr, stopped);
        }
        if !matches!(
            name,
            E::Accepted | E::OwnerOverride | E::AttemptRecorded | E::QueueState | E::AttemptEnded
        ) {
            let same_wait = name == E::Deferred
                && self.requests[r]
                    .open
                    .wait
                    .as_ref()
                    .is_some_and(|(open, _)| *open == reason);
            if !same_wait {
                self.close_wait(r, &pr, event.occurred_at_epoch_s, false);
            }
        }

        match name {
            E::Requested => {
                self.requests[r].seen.pressed = true;
                match self.requests[r].entries.asked {
                    Some(asked) => self.step(asked, &event),
                    None => self.ask(r, &pr, event),
                }
            }
            E::Accepted => {
                // A fresh standing request starts its own queue stay.
                self.requests[r].seen.removed_from_queue = false;
                self.requests[r].accepted = true;
                self.absorb(r, &pr, event);
            }
            E::OwnerOverride | E::MergeAttempted => self.absorb(r, &pr, event),
            E::AttemptRecorded | E::QueueState => {
                self.requests[r].seen.used_trunk_queue = true;
                self.absorb(r, &pr, event);
            }
            E::Deferred => {
                if self.requests[r].open.wait.is_some() {
                    self.absorb(r, &pr, event);
                } else {
                    self.requests[r].open.wait = Some((reason, event));
                }
            }
            E::Enqueued => {
                self.requests[r].seen.removed_from_queue = false;
                match self.requests[r].entries.queued {
                    Some(queued) => self.step(queued, &event),
                    None => {
                        let title = named("Added to the merge queue".into(), &pr);
                        let index = self.push(event, Kind::MergeQueued, title);
                        self.requests[r].entries.queued = Some(index);
                        self.requests[r].entries.first.get_or_insert(index);
                        self.requests[r].entries.host = Some(index);
                    }
                }
            }
            E::Dequeued if self.requests[r].seen.removed_from_queue => {
                // One removal can be recorded twice, first with the generic
                // reason. The entry keeps the first row's identity and takes
                // only the specific reason from the later row.
                if let Some(index) = self.requests[r].entries.dequeued
                    && is_generic_dequeue_reason(
                        self.out[index]
                            .as_ref()
                            .and_then(|e| text(e, "reason_code"))
                            .unwrap_or_default(),
                    )
                    && !is_generic_dequeue_reason(&reason)
                    && let Some(host) = self.out[index].as_mut()
                {
                    host.title = named(format!("Removed from the merge queue{plain_why}"), &pr);
                    host.metadata.insert("reason_code".into(), json!(reason));
                    add_step(host, &event);
                } else {
                    self.absorb(r, &pr, event);
                }
            }
            E::Dequeued => {
                self.requests[r].seen.removed_from_queue = true;
                self.requests[r].entries.queued = None;
                let title = named(format!("Removed from the merge queue{plain_why}"), &pr);
                self.separate(r, event, Kind::MergeDequeued, title);
                self.requests[r].entries.dequeued = self.requests[r].entries.host;
            }
            E::Merged | E::HistoricalState => {
                self.requests[r].seen.ended = true;
                self.requests[r].merged_at = event.occurred_at_epoch_s;
                match self.merged.get(&pr) {
                    Some(&index) => self.step(index, &event),
                    None => {
                        let title = named("Pull request merged".into(), &pr);
                        let index = self.push(event, Kind::PrMerged, title);
                        self.merged.insert(pr, index);
                        self.requests[r].entries.first.get_or_insert(index);
                        self.requests[r].entries.host = Some(index);
                    }
                }
            }
            E::AttemptEnded if ended || self.merged.contains_key(&pr) => self.absorb(r, &pr, event),
            // Retiring a submission leaves the request standing: it may be
            // re-armed, and the request records its own end.
            E::AttemptEnded => self.requests[r].open.stopped = Some((reason, event)),
            E::Cleared => {
                let replaced = matches!(reason.as_str(), "new_request" | "superseded");
                if ended || replaced || self.requests[r].entries.host.is_none() && self.merged.contains_key(&pr) {
                    self.absorb(r, &pr, event);
                } else {
                    self.requests[r].seen.ended = true;
                    let label = (!pr.is_empty()).then(|| short_pr_label(&pr));
                    let title = crate::merge_intent_title(
                        "cleared",
                        label.as_deref(),
                        &reason,
                        event.actor.as_deref(),
                        event.metadata.get("basis").and_then(Value::as_str),
                    );
                    self.separate(r, event, Kind::MergeCancelled, title);
                }
            }
            E::ConfirmationRequired => {
                self.requests[r].seen.progress = Progress::StoppedShort;
                let title = named(format!("Merge needs your confirmation{why}"), &pr);
                self.separate(r, event, Kind::MergeDeferred, title);
            }
            E::AttemptFailed => {
                self.requests[r].seen.progress = Progress::StoppedShort;
                let title = named(format!("Merge attempt failed{why}"), &pr);
                self.separate(r, event, Kind::MergeEnded, title);
            }
            E::DisarmFailed => {
                let title = named("Could not withdraw the merge request".into(), &pr);
                self.separate(r, event, Kind::MergeEnded, title);
            }
        }
    }

    fn finish(mut self, now_epoch_s: i64) -> Vec<WorkItemHistoryEvent> {
        let open: Vec<(String, usize)> = self.current.iter().map(|(pr, &r)| (pr.clone(), r)).collect();
        for (pr, r) in open {
            self.close_wait(r, &pr, Some(now_epoch_s), true);
        }
        for r in 0..self.requests.len() {
            self.settle_stopped(r);
            let request = &self.requests[r];
            // Acceptance belongs to the request, even when its ledger row was
            // absorbed by a later queue entry. Keep the existing grouping and
            // mark one representative for cross-item Activity selection.
            if request.accepted
                && let Some(index) = request.entries.asked.or(request.entries.first)
                && let Some(event) = self.out[index].as_mut()
            {
                event.metadata.insert("merge_request_accepted".into(), json!(true));
            }
            let Some(asked) = request.entries.asked else {
                continue;
            };
            let unqueued = request.entries.queued.is_none() && request.merged_at.is_none();
            let how = if request.seen.progress != Progress::TakenUp && unqueued {
                ""
            } else {
                " when ready"
            };
            let Some(event) = self.out[asked].as_mut() else {
                continue;
            };
            let pr = pr_of(event);
            let basis = event.metadata.get("basis").and_then(Value::as_str);
            let is_accepted = matches!(text(event, "merge_event"), Some("accepted" | "historical_state"));
            if is_accepted {
                let label = (!pr.is_empty()).then(|| short_pr_label(&pr));
                event.title =
                    crate::merge_intent_title("accepted", label.as_deref(), "", event.actor.as_deref(), basis);
            } else {
                let verb = match event.actor.as_deref() {
                    Some(actor) => match boss_protocol::actor_subject_with_basis(actor, basis).as_str() {
                        "You" => "You asked to merge".to_owned(),
                        "Boss engine" => "Boss started a merge".to_owned(),
                        "Someone" => "Merge requested".to_owned(),
                        subject => format!("{subject} asked to merge"),
                    },
                    None => "Merge requested".to_owned(),
                };
                event.title = named(format!("{verb}{how}"), &pr);
            }
        }
        let mut events: Vec<_> = self.out.into_iter().flatten().collect();
        for event in &mut events {
            if let Some(Value::Array(records)) = event.metadata.get_mut(RECORDS) {
                records.sort_by_key(|record| record["audit_id"].as_i64());
            }
        }
        events
    }

    /// A retirement nothing followed is shown only where no standing request
    /// will say how things ended, or the merge queue gave the PR up.
    fn settle_stopped(&mut self, r: usize) {
        let Some((reason, event)) = self.requests[r].open.stopped.take() else {
            return;
        };
        let seen = &self.requests[r].seen;
        let pr = pr_of(&event);
        if self.requests[r].accepted && !seen.used_trunk_queue {
            self.absorb(r, &pr, event);
            return;
        }
        let what = if seen.used_trunk_queue {
            "Merge queue attempt stopped"
        } else {
            "Merge attempt stopped"
        };
        let title = named(format!("{what} ({})", humanize_code(&reason)), &pr);
        self.separate(r, event, Kind::MergeEnded, title);
    }
}

/// Replace one-event-per-row merge events, given in ledger order, with one
/// event per thing that happened.
pub(crate) fn fold(rows: Vec<WorkItemHistoryEvent>, now_epoch_s: i64) -> Vec<WorkItemHistoryEvent> {
    let mut folder = Folder::default();
    for row in rows {
        folder.add(row);
    }
    folder.finish(now_epoch_s)
}
