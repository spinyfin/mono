//! Merge click history: reads the macOS app's durable Merge click journal
//! (`merge-clicks-YYYY-MM-DD.jsonl` in the diagnostics directory), the app's
//! older merge diagnostics in its IPC log, and the engine's own `requested`
//! merge receipts, and joins them into a [`MergeClickHistoryReport`].
//!
//! The app writes the journal; the engine only reads it. Nothing here sends
//! or replays a merge.

mod assemble;
mod days;
mod journal;
mod legacy;
mod receipts;

#[cfg(test)]
mod tests;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub use assemble::{DEFAULT_LIMIT, MAX_LIMIT, assemble};
pub use journal::{JOURNAL_FILE_PREFIX, journal_file_name};
pub use legacy::LEGACY_IPC_FILE_PREFIX;
pub use receipts::engine_requests_from_audit;

use boss_protocol::{MergeClick, MergeClickCoverage, MergeClickCoverageGap, MergeClickEvent};

static JOURNAL_DIR: OnceLock<Option<PathBuf>> = OnceLock::new();

/// Record where this engine's diagnostics live (the same directory the app
/// journals into). Call once at startup; later calls are ignored and return
/// `false`.
pub fn install_global_journal_dir(dir: Option<PathBuf>) -> bool {
    JOURNAL_DIR.set(dir).is_ok()
}

/// The directory installed by [`install_global_journal_dir`], if any.
pub fn global_journal_dir() -> Option<&'static Path> {
    JOURNAL_DIR.get().and_then(|dir| dir.as_deref())
}

/// Where to read from. Either may be absent.
#[derive(Debug, Clone, Copy, Default)]
pub struct Sources<'a> {
    pub journal_dir: Option<&'a Path>,
    pub legacy_ipc_dir: Option<&'a Path>,
}

/// Half-open press-time window in epoch milliseconds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Window {
    pub since_ms: Option<i64>,
    pub until_ms: Option<i64>,
}

impl Window {
    pub fn contains(&self, ts_ms: i64) -> bool {
        self.since_ms.is_none_or(|since| ts_ms >= since) && self.until_ms.is_none_or(|until| ts_ms < until)
    }
}

/// Which clicks to keep. An empty scope keeps every click.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Scope {
    /// Items explicitly named by `--item`. When `pr_exclusive` is false, these
    /// items match on any PR so a rebound item keeps its earlier-PR presses
    /// and receipts.
    pub requested_work_item_ids: BTreeSet<String>,
    /// All work items in scope: explicitly requested items plus historical
    /// owners and revisions discovered through `prs`.
    pub work_item_ids: BTreeSet<String>,
    /// PRs as `owner/repo#n` (see [`pr_label`]).
    pub prs: BTreeSet<String>,
    /// When true, a click or receipt with a parseable PR is kept only when that
    /// PR is in `prs` (an explicit `--pr` query). When false, clicks and
    /// receipts for `requested_work_item_ids` are kept regardless of PR, while
    /// items discovered only through `prs` still require a parseable PR to be
    /// in `prs`.
    pub pr_exclusive: bool,
}

impl Scope {
    pub fn is_unscoped(&self) -> bool {
        self.requested_work_item_ids.is_empty() && self.work_item_ids.is_empty() && self.prs.is_empty()
    }

    /// Whether `work_item_id` was explicitly requested and is not restricted to
    /// `self.prs` (`--item` without `--pr`).
    pub fn includes_any_pr_for_item(&self, work_item_id: &str) -> bool {
        !self.pr_exclusive && self.requested_work_item_ids.contains(work_item_id)
    }

    pub fn matches(&self, work_item_id: Option<&str>, pr_url: Option<&str>) -> bool {
        if self.is_unscoped() {
            return true;
        }
        if work_item_id.is_some_and(|id| self.includes_any_pr_for_item(id)) {
            return true;
        }
        if !self.prs.is_empty()
            && let Some(label) = pr_url.and_then(pr_label)
        {
            return self.prs.contains(&label);
        }
        work_item_id.is_some_and(|id| self.work_item_ids.contains(id) || self.requested_work_item_ids.contains(id))
            || pr_url.and_then(pr_label).is_some_and(|label| self.prs.contains(&label))
    }
}

/// `owner/repo#n` for a github.com PR URL or an `owner/repo#n` reference;
/// `None` for anything else (including a bare number, which the engine
/// resolves against its own work items).
pub fn pr_label(reference: &str) -> Option<String> {
    let reference = reference.trim();
    if let Some(label) = boss_pr_reference::compact_pr_label(reference) {
        return Some(label);
    }
    let (repo, number) = reference.split_once('#')?;
    let (owner, name) = repo.split_once('/')?;
    let valid = |part: &str| !part.is_empty() && !part.contains('/') && !part.contains(char::is_whitespace);
    (valid(owner) && valid(name) && !number.is_empty() && number.chars().all(|c| c.is_ascii_digit()))
        .then(|| format!("{owner}/{name}#{number}"))
}

/// Clicks read from disk, before engine receipts are joined in.
#[derive(Debug, Clone, Default)]
pub struct LoadedClicks {
    /// Every click in scope and window, oldest first.
    pub clicks: Vec<MergeClick>,
    pub coverage: MergeClickCoverage,
}

impl LoadedClicks {
    /// Work items the loaded clicks name, for loading their engine receipts.
    pub fn work_item_ids(&self) -> BTreeSet<String> {
        self.clicks
            .iter()
            .filter_map(|click| click.work_item_id.clone())
            .collect()
    }
}

/// Read and reconcile journal and surviving merge IPC evidence throughout
/// the requested period. Blocking file I/O; call it off the async runtime.
pub fn load(sources: Sources<'_>, window: Window, scope: &Scope) -> LoadedClicks {
    let mut coverage = MergeClickCoverage::default();
    let mut clicks = journal::load(sources.journal_dir, window, scope, &mut coverage);
    let journal_request_owners: std::collections::HashMap<_, _> = clicks
        .iter()
        .flat_map(|click| {
            click
                .events
                .iter()
                .filter_map(|event| event.request_id.as_ref())
                .map(|id| (id.clone(), click.click_id.clone()))
        })
        .collect();
    let mut matched_journal: Vec<Vec<bool>> = clicks.iter().map(|click| vec![false; click.events.len()]).collect();
    let mut needs_event_sort = vec![false; clicks.len()];
    for legacy in legacy::load(sources.legacy_ipc_dir, window, scope, &mut coverage) {
        // An explicit press identity outranks the legacy reader's inferred
        // request grouping (a dropped repeat can intervene before a resend).
        let matched = clicks
            .iter()
            .position(|click| click.click_id == legacy.click_id)
            .or_else(|| {
                clicks.iter().position(|click| {
                    legacy
                        .events
                        .iter()
                        .filter_map(|event| event.request_id.as_ref())
                        .any(|id| journal_request_owners.get(id) == Some(&click.click_id))
                })
            });
        if let Some(index) = matched {
            let click = &mut clicks[index];
            let journal_len = matched_journal[index].len();
            if click.kind == "orphan_events" && legacy.kind == "press" {
                // IPC can retain the press while only later journal events
                // survived. Count it once as inferred, never as recorded.
                click.kind = "press".into();
                click.source = "legacy_ipc".into();
                click.certainty = "inferred".into();
                click.pressed_at_epoch_ms = legacy.pressed_at_epoch_ms;
                if click.surface.is_none() {
                    click.surface = legacy.surface.clone();
                }
            }
            // Journal `sent` events are authoritative. A scheduled-only id
            // (a press while disconnected) is not a send; `legacy.request_ids`
            // already excludes those.
            for id in legacy.request_ids {
                if journal_request_owners
                    .get(&id)
                    .is_none_or(|owner| owner == &click.click_id)
                    && !click.request_ids.contains(&id)
                {
                    click.request_ids.push(id);
                }
            }
            for event in legacy.events {
                if consume_equivalent_journal_event(&click.events[..journal_len], &mut matched_journal[index], &event) {
                    continue;
                }
                let mut event = event;
                event.event = format!("legacy_{}", event.event);
                click.events.push(event);
                needs_event_sort[index] = true;
            }
        } else {
            clicks.push(legacy);
        }
    }
    for (index, dirty) in needs_event_sort.into_iter().enumerate() {
        if dirty {
            clicks[index].events.sort_by_key(|event| event.ts_epoch_ms);
        }
    }
    clicks.sort_by(|a, b| {
        a.pressed_at_epoch_ms
            .cmp(&b.pressed_at_epoch_ms)
            .then_with(|| a.click_id.cmp(&b.click_id))
    });
    if clicks.iter().any(|click| click.source == "legacy_ipc") {
        coverage.gaps.push(
            MergeClickCoverageGap::builder()
                .kind("legacy_inferred")
                .detail(
                    "Clicks marked legacy_ipc were reconstructed from the app's older merge diagnostics. Those \
                     older records have no click id, so grouping events into one press can be inferred; presses on \
                     disabled controls, keyboard or accessibility input, and presses that never reached the \
                     merge handler were not recorded; the IPC log keeps only seven days.",
                )
                .build(),
        );
    }
    LoadedClicks { clicks, coverage }
}

fn consume_equivalent_journal_event(
    journal_events: &[MergeClickEvent],
    matched: &mut [bool],
    legacy: &MergeClickEvent,
) -> bool {
    if is_redundant_legacy_event(journal_events, legacy) {
        return true;
    }
    if let Some(index) = journal_events
        .iter()
        .enumerate()
        .position(|(index, event)| !matched[index] && events_equivalent(event, legacy))
    {
        matched[index] = true;
        true
    } else {
        false
    }
}

fn is_redundant_legacy_event(journal_events: &[MergeClickEvent], legacy: &MergeClickEvent) -> bool {
    // `awaiting_reply` is a local UI feedback marker emitted alongside
    // `request_started`/`request_scheduled`; the journal does not write a
    // separate event for it.
    legacy.event == "awaiting_reply"
        && journal_events
            .iter()
            .any(|event| matches!(event.event.as_str(), "requested" | "scheduled"))
}

fn events_equivalent(journal: &MergeClickEvent, legacy: &MergeClickEvent) -> bool {
    if !request_ids_compatible(journal.request_id.as_deref(), legacy.request_id.as_deref()) {
        return false;
    }
    match (journal.event.as_str(), legacy.event.as_str()) {
        ("press", "button_clicked") => true,
        ("scheduled", "request_scheduled") => true,
        ("sent", "request_sent") => true,
        ("dropped", "click_dropped") => true,
        ("requested", "request_started") => true,
        ("settled", "settled_from_intent") => true,
        ("confirmation_shown", "confirmation_accepted") => journal
            .reason
            .as_deref()
            .is_none_or(|reason| reason == "open_revisions"),
        ("confirmation_shown", "confirmation_shown") | ("confirmation_dismissed", "confirmation_dismissed") => {
            journal.reason.is_none() || legacy.reason.is_none() || journal.reason == legacy.reason
        }
        ("confirmation_confirmed", "confirmation_answer") => {
            legacy.reason.as_deref() == Some("confirm") && journal.reason.as_deref() == legacy.detail.as_deref()
        }
        ("confirmation_cancelled", "confirmation_answer") => {
            legacy.reason.as_deref() == Some("cancel") && journal.reason.as_deref() == legacy.detail.as_deref()
        }
        ("confirmation_stale", "confirmation_answer") => journal.reason.as_deref() == legacy.detail.as_deref(),
        (a, b) => a == b,
    }
}

fn request_ids_compatible(journal: Option<&str>, legacy: Option<&str>) -> bool {
    match (journal, legacy) {
        (Some(journal), Some(legacy)) => journal == legacy,
        _ => true,
    }
}
