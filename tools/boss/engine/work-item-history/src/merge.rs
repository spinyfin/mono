//! Folds the merge ledger's rows into the few things that happened: a request,
//! its stay in the merge queue, and how it ended. Internal steps stay readable
//! under `merge_steps` on the event they were folded into.

use std::collections::HashMap;

use boss_engine_storage_values::merge_ledger::MergeLedgerEvent;
use boss_protocol::{WorkItemHistoryEvent, WorkItemHistoryEventKind as Kind};
use serde_json::{Value, json};

use crate::{format_duration, humanize_code, short_pr_label};

/// A wait, or a gap between request and merge, shorter than this did not last.
const LASTING_SECS: i64 = 60;

/// Where a request's events sit in the output.
#[derive(Default)]
struct Entries {
    asked: Option<usize>,
    queued: Option<usize>,
    /// The latest event, which absorbs internal steps.
    host: Option<usize>,
}

#[derive(Default)]
struct Seen {
    pressed: bool,
    stopped_short: bool,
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
    wait: Option<(String, WorkItemHistoryEvent)>,
}

#[derive(Default)]
struct Folder {
    out: Vec<Option<WorkItemHistoryEvent>>,
    requests: Vec<Request>,
    current: HashMap<String, usize>,
    merged: HashMap<String, usize>,
}

fn text<'a>(event: &'a WorkItemHistoryEvent, key: &str) -> Option<&'a str> {
    event
        .metadata
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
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

fn step_text(event: &WorkItemHistoryEvent) -> String {
    let mut step = humanize_code(text(event, "merge_event").unwrap_or("unknown"));
    if let Some(reason) = text(event, "reason_code") {
        step.push_str(&format!(" ({})", humanize_code(reason)));
    }
    if let Some(detail) = event.detail.as_deref().filter(|d| !d.is_empty()) {
        step.push_str(&format!(": {detail}"));
    }
    step
}

fn add_step(host: &mut WorkItemHistoryEvent, step: &WorkItemHistoryEvent) {
    for (key, value) in &step.metadata {
        host.metadata.entry(key.clone()).or_insert_with(|| value.clone());
    }
    let steps = host.metadata.entry("merge_steps".into()).or_insert_with(|| json!([]));
    if let Some(steps) = steps.as_array_mut() {
        steps.push(json!(step_text(step)));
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
        let step = step_text(&event);
        event.kind = kind;
        event.title = title;
        event.metadata.insert("merge_steps".into(), json!([step]));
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
        self.requests[r].entries.host = Some(index);
    }

    fn separate(&mut self, r: usize, event: WorkItemHistoryEvent, kind: Kind, title: String) {
        let index = self.push(event, kind, title);
        self.requests[r].entries.host = Some(index);
    }

    /// End an open wait at `until`: its own entry if it lasted, else a step.
    fn close_wait(&mut self, r: usize, pr: &str, until: Option<i64>, ongoing: bool) {
        let Some((reason, event)) = self.requests[r].wait.take() else {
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
        let r = self.request(&pr, fresh);
        if !matches!(
            name,
            E::Accepted | E::OwnerOverride | E::AttemptRecorded | E::QueueState
        ) {
            let same_wait =
                name == E::Deferred && self.requests[r].wait.as_ref().is_some_and(|(open, _)| *open == reason);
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
            E::Accepted | E::OwnerOverride | E::MergeAttempted => self.absorb(r, &pr, event),
            E::AttemptRecorded | E::QueueState => {
                self.requests[r].seen.used_trunk_queue = true;
                self.absorb(r, &pr, event);
            }
            E::Deferred => {
                if self.requests[r].wait.is_some() {
                    self.absorb(r, &pr, event);
                } else {
                    self.requests[r].wait = Some((reason, event));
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
                        self.requests[r].entries.host = Some(index);
                    }
                }
            }
            E::Dequeued if self.requests[r].seen.removed_from_queue => self.absorb(r, &pr, event),
            E::Dequeued => {
                self.requests[r].seen.removed_from_queue = true;
                self.requests[r].entries.queued = None;
                let title = named(format!("Removed from the merge queue{why}"), &pr);
                self.separate(r, event, Kind::MergeDeferred, title);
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
                        self.requests[r].entries.host = Some(index);
                    }
                }
            }
            E::Cleared | E::AttemptEnded => {
                let replaced = matches!(reason.as_str(), "new_request" | "superseded");
                if ended || replaced || self.requests[r].entries.host.is_none() && self.merged.contains_key(&pr) {
                    self.absorb(r, &pr, event);
                } else {
                    self.requests[r].seen.ended = true;
                    let title = named(format!("Merge request cancelled{why}"), &pr);
                    self.separate(r, event, Kind::MergeEnded, title);
                }
            }
            E::ConfirmationRequired => {
                self.requests[r].seen.stopped_short = true;
                let title = named(format!("Merge needs your confirmation{why}"), &pr);
                self.separate(r, event, Kind::MergeDeferred, title);
            }
            E::AttemptFailed => {
                self.requests[r].seen.stopped_short = true;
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
            let request = &self.requests[r];
            let (Some(asked), queued, merged_at) = (request.entries.asked, request.entries.queued, request.merged_at)
            else {
                continue;
            };
            let (used_trunk_queue, stopped_short) = (request.seen.used_trunk_queue, request.seen.stopped_short);
            let Some(event) = self.out[asked].as_ref() else {
                continue;
            };
            let immediately = !used_trunk_queue
                && event
                    .occurred_at_epoch_s
                    .zip(merged_at)
                    .is_some_and(|(asked, merged)| merged - asked < LASTING_SECS);
            let verb = match event.actor.as_deref() {
                Some("human") => "You asked to merge",
                Some("engine") => "Boss started a merge",
                _ => "Merge requested",
            };
            let how = match (immediately, stopped_short && queued.is_none() && merged_at.is_none()) {
                (true, _) => " now",
                (false, true) => "",
                (false, false) => " when ready",
            };
            let pr = pr_of(event);
            if let Some(event) = self.out[asked].as_mut() {
                event.title = named(format!("{verb}{how}"), &pr);
            }
            // A merge that went straight through never sat in a queue.
            if immediately
                && let Some(queued) = queued.and_then(|index| self.out[index].take())
                && let Some(host) = self.out[asked].as_mut()
                && let (Some(Value::Array(into)), Some(Value::Array(from))) =
                    (host.metadata.get_mut("merge_steps"), queued.metadata.get("merge_steps"))
            {
                into.extend(from.iter().cloned());
            }
        }
        self.out.into_iter().flatten().collect()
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
