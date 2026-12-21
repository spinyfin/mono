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
    pub work_item_ids: BTreeSet<String>,
    /// PRs as `owner/repo#n` (see [`pr_label`]).
    pub prs: BTreeSet<String>,
    /// When true, a click with a parseable PR is kept only when that PR is in
    /// `prs` (an explicit `--pr` query). When false, an item match always keeps
    /// the click, so `--item` still sees presses on an earlier PR.
    pub pr_exclusive: bool,
}

impl Scope {
    pub fn is_unscoped(&self) -> bool {
        self.work_item_ids.is_empty() && self.prs.is_empty()
    }

    pub fn matches(&self, work_item_id: Option<&str>, pr_url: Option<&str>) -> bool {
        if self.is_unscoped() {
            return true;
        }
        let item_match = work_item_id.is_some_and(|id| self.work_item_ids.contains(id));
        if item_match && !self.pr_exclusive {
            return true;
        }
        if self.pr_exclusive
            && !self.prs.is_empty()
            && let Some(label) = pr_url.and_then(pr_label)
        {
            return self.prs.contains(&label);
        }
        item_match || pr_url.and_then(pr_label).is_some_and(|label| self.prs.contains(&label))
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
                if journal_has_equivalent(click, &event) {
                    continue;
                }
                let mut event = event;
                event.event = format!("legacy_{}", event.event);
                click.events.push(event);
            }
            click.events.sort_by_key(|event| event.ts_epoch_ms);
        } else {
            clicks.push(legacy);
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

fn journal_has_equivalent(click: &MergeClick, legacy: &MergeClickEvent) -> bool {
    click.events.iter().any(|event| {
        events_equivalent(&event.event, &legacy.event)
            && request_ids_compatible(event.request_id.as_deref(), legacy.request_id.as_deref())
    })
}

fn events_equivalent(journal: &str, legacy: &str) -> bool {
    match (journal, legacy) {
        ("press", "button_clicked") => true,
        ("scheduled", "request_scheduled") => true,
        ("sent", "request_sent") => true,
        ("dropped", "click_dropped") => true,
        ("requested", "request_started") => true,
        (
            "confirmation_confirmed" | "confirmation_cancelled" | "confirmation_stale" | "confirmation_shown",
            "confirmation_answer",
        ) => true,
        (a, b) => a == b,
    }
}

fn request_ids_compatible(journal: Option<&str>, legacy: Option<&str>) -> bool {
    match (journal, legacy) {
        (Some(journal), Some(legacy)) => journal == legacy,
        _ => true,
    }
}
