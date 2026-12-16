//! Sorts a window's runs into waste categories.
//!
//! A run is counted in at most one category: the first that matches, in
//! [`Category::ALL`] order. Runs are the same classified set the stage
//! breakdown folds, so the two share one denominator and coverage.

use std::collections::{BTreeMap, HashMap};

use boss_protocol::{
    CostMeasurement, ExecutionStatus, ReviewYieldPhase, TaskStatus, UsageNote, UsageWasteBreakdown,
    UsageWasteCategoryRow, UsageWasteEndReasonRow, UsageWasteItemRow, created_via_origin,
};

use crate::classify::RunFacts;
use crate::dimensions::pipeline_stage_of;
use crate::record::{ChainExecutionRecord, UsageTaskRecord};
use crate::rows::measure;
use crate::stage_breakdown::share;

/// Cards listed per category.
const MAX_ITEMS: usize = 10;

/// The window has runs but none carries a PR outcome.
const PR_OUTCOME_UNAVAILABLE: &str = "pr_outcome_unavailable";

/// The revision stages whose second and later rounds on one PR are repeats.
const CONFLICT_STAGE: &str = "conflict_revision";
const CI_FIX_STAGE: &str = "ci_fix_revision";
const REVIEW_FINDING_STAGE: &str = "review_finding_revision";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Category {
    FailedExecutions,
    DiscardedOutput,
    RepeatConflict,
    RepeatCiFix,
    RepeatReviewFinding,
    Redo,
}

impl Category {
    /// Priority order.
    const ALL: [Category; 6] = [
        Category::FailedExecutions,
        Category::DiscardedOutput,
        Category::RepeatConflict,
        Category::RepeatCiFix,
        Category::RepeatReviewFinding,
        Category::Redo,
    ];

    /// `(id, label, note)`.
    fn describe(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Category::FailedExecutions => (
                "failed_executions",
                "Failed / abandoned / cancelled executions",
                "Executions that ended failed, orphaned or cancelled (not those with the abandoned status). Work on \
                 items that later finished done may have been partly salvaged, so this is an upper bound.",
            ),
            Category::DiscardedOutput => (
                "discarded_output",
                "Discarded output",
                "Runs on work items that ended archived or deleted, or whose PR closed without merging.",
            ),
            Category::RepeatConflict => (
                "repeat_conflict_revisions",
                "Repeat conflict-resolution revisions",
                "The second and later conflict resolutions on one PR.",
            ),
            Category::RepeatCiFix => (
                "repeat_ci_fix_revisions",
                "Repeat CI-fix revisions",
                "The second and later CI fixes on one PR.",
            ),
            Category::RepeatReviewFinding => (
                "repeat_review_revisions",
                "Repeat review-finding revisions",
                "The second and later review rounds on one PR. A soft figure: later rounds can merge real fixes.",
            ),
            Category::Redo => (
                "redo_rows",
                "Redo rows",
                "Work items created by Unstick or Restart to redo earlier work.",
            ),
        }
    }

    fn is_soft(self) -> bool {
        self == Category::RepeatReviewFinding
    }
}

/// Each execution's position among the revisions of its kind on one PR,
/// counting from 1. Executions that are not conflict, CI-fix or review-finding
/// work are absent. A revision counts once however many executions it took; an
/// execution that ran on the PR's own card counts by itself.
fn revision_ordinals(executions: &[ChainExecutionRecord]) -> HashMap<&str, u32> {
    // (root, stage) → unit → (first creation time, execution ids).
    type Units<'a> = BTreeMap<&'a str, (i64, Vec<&'a str>)>;
    let mut families: BTreeMap<(&str, &str), Units<'_>> = BTreeMap::new();
    for execution in executions {
        let stage = pipeline_stage_of(&execution.execution_kind, None, execution.created_via.as_deref());
        if ![CONFLICT_STAGE, CI_FIX_STAGE, REVIEW_FINDING_STAGE].contains(&stage) {
            continue;
        }
        let unit = if execution.is_revision {
            execution.task_id.as_str()
        } else {
            execution.execution_id.as_str()
        };
        let entry = families
            .entry((execution.chain_root_id.as_str(), stage))
            .or_default()
            .entry(unit)
            .or_insert_with(|| (execution.created_at_epoch_s, Vec::new()));
        entry.0 = entry.0.min(execution.created_at_epoch_s);
        entry.1.push(execution.execution_id.as_str());
    }
    let mut ordinals = HashMap::new();
    for units in families.into_values() {
        let mut ordered: Vec<(&str, (i64, Vec<&str>))> = units.into_iter().collect();
        ordered.sort_by_key(|(unit, (first, _))| (*first, *unit));
        for (ordinal, (_, (_, execution_ids))) in (1u32..).zip(ordered) {
            ordinals.extend(execution_ids.into_iter().map(|id| (id, ordinal)));
        }
    }
    ordinals
}

fn is_discarded(task: &UsageTaskRecord) -> bool {
    task.deleted || task.status.parse() == Ok(TaskStatus::Archived)
}

fn category_of(facts: &RunFacts<'_>, root: Option<&UsageTaskRecord>, ordinal: Option<u32>) -> Option<Category> {
    if matches!(
        facts.rec.execution_status.parse(),
        Ok(ExecutionStatus::Failed | ExecutionStatus::Orphaned | ExecutionStatus::Cancelled)
    ) {
        return Some(Category::FailedExecutions);
    }
    if facts.task.is_some_and(is_discarded)
        || root.is_some_and(is_discarded)
        || facts.rec.cost_attribution.pr_outcome.as_deref() == Some("closed_unmerged")
    {
        return Some(Category::DiscardedOutput);
    }
    let repeat = ordinal.is_some_and(|ordinal| ordinal >= 2);
    let repeat_category = match facts.pipeline_stage {
        CONFLICT_STAGE => repeat.then_some(Category::RepeatConflict),
        CI_FIX_STAGE => repeat.then_some(Category::RepeatCiFix),
        REVIEW_FINDING_STAGE => {
            // The recorded review round decides; revision order stands in when
            // there is none.
            let later_round = match facts.rec.cost_attribution.review_round {
                Some(ReviewYieldPhase::PreMergeRound1) => false,
                Some(ReviewYieldPhase::PreMergeRound2 | ReviewYieldPhase::PreMergeRound3Plus) => true,
                Some(ReviewYieldPhase::PostMerge) | None => repeat,
            };
            later_round.then_some(Category::RepeatReviewFinding)
        }
        _ => None,
    };
    if repeat_category.is_some() {
        return repeat_category;
    }
    let task = facts.task?;
    matches!(
        created_via_origin(task.created_via.as_deref(), &task.name),
        "progression:unstick" | "progression:restart"
    )
    .then_some(Category::Redo)
}

/// The card a run is listed under: the one owning its PR, else its own.
fn card_of<'a>(facts: &RunFacts<'a>, tasks: &HashMap<&str, &'a UsageTaskRecord>) -> Option<&'a UsageTaskRecord> {
    let own = facts.task?;
    Some(tasks.get(own.chain_root_id.as_str()).copied().unwrap_or(own))
}

fn end_reason_rows(runs: &[&RunFacts<'_>]) -> Vec<UsageWasteEndReasonRow> {
    let mut by_reason: BTreeMap<&str, (&str, Vec<&RunFacts<'_>>)> = BTreeMap::new();
    for facts in runs {
        by_reason
            .entry(facts.end_reason.value)
            .or_insert_with(|| (facts.end_reason.label, Vec::new()))
            .1
            .push(facts);
    }
    let mut rows: Vec<UsageWasteEndReasonRow> = by_reason
        .into_iter()
        .map(|(value, (label, runs))| UsageWasteEndReasonRow {
            value: value.to_owned(),
            label: label.to_owned(),
            measurement: measure(&runs),
        })
        .collect();
    rows.sort_by(|a, b| {
        b.measurement
            .total_tokens
            .cmp(&a.measurement.total_tokens)
            .then_with(|| a.value.cmp(&b.value))
    });
    rows
}

/// The costliest cards among `runs`, and how many cards there are in all.
fn item_rows(runs: &[&RunFacts<'_>], tasks: &HashMap<&str, &UsageTaskRecord>) -> (Vec<UsageWasteItemRow>, u32) {
    let mut by_card: BTreeMap<Option<&str>, (Option<&UsageTaskRecord>, Vec<&RunFacts<'_>>)> = BTreeMap::new();
    for facts in runs {
        let card = card_of(facts, tasks);
        by_card
            .entry(card.map(|card| card.task_id.as_str()))
            .or_insert_with(|| (card, Vec::new()))
            .1
            .push(facts);
    }
    let total = by_card.len() as u32;
    let mut rows: Vec<UsageWasteItemRow> = by_card
        .into_values()
        .map(|(card, runs)| {
            UsageWasteItemRow::builder()
                .maybe_task_id(card.map(|card| card.task_id.clone()))
                .maybe_product_id(card.map(|card| card.product_id.clone()))
                .maybe_short_id(card.and_then(|card| card.short_id))
                .name(card.map_or("No work item", |card| card.name.as_str()))
                .deleted(card.is_some_and(|card| card.deleted))
                .measurement(measure(&runs))
                .build()
        })
        .collect();
    rows.sort_by(|a, b| {
        b.measurement
            .total_tokens
            .cmp(&a.measurement.total_tokens)
            .then_with(|| a.task_id.cmp(&b.task_id))
    });
    rows.truncate(MAX_ITEMS);
    (rows, total)
}

/// Builds the breakdown over the window's runs. `overall` is the measurement
/// of all of `runs` and is the denominator of every share.
pub(crate) fn build_waste_breakdown<'a>(
    runs: &[&RunFacts<'a>],
    tasks: &HashMap<&str, &'a UsageTaskRecord>,
    chain_executions: &[ChainExecutionRecord],
    overall: &CostMeasurement,
) -> UsageWasteBreakdown {
    let ordinals = revision_ordinals(chain_executions);
    let counted: Vec<&RunFacts<'a>> = runs
        .iter()
        .copied()
        .filter(|facts| facts.contributes_token_coverage())
        .collect();
    let mut by_category: [Vec<&RunFacts<'a>>; Category::ALL.len()] = Default::default();
    let mut wasted = Vec::new();
    for facts in &counted {
        let root = card_of(facts, tasks);
        let ordinal = ordinals.get(facts.rec.execution_id.as_str()).copied();
        if let Some(category) = category_of(facts, root, ordinal) {
            by_category[category as usize].push(facts);
            wasted.push(*facts);
        }
    }

    let categories = Category::ALL
        .into_iter()
        .zip(by_category)
        .map(|(category, runs)| {
            let (id, label, note) = category.describe();
            let measurement = measure(&runs);
            let (items, items_total) = item_rows(&runs, tasks);
            UsageWasteCategoryRow::builder()
                .id(id)
                .label(label)
                .note(note)
                .soft(category.is_soft())
                .maybe_share_of_total_tokens(share(&measurement, overall))
                .measurement(measurement)
                .end_reasons(if category == Category::FailedExecutions {
                    end_reason_rows(&runs)
                } else {
                    Vec::new()
                })
                .items(items)
                .items_total(items_total)
                .build()
        })
        .collect();

    let mut notes = Vec::new();
    if !counted.is_empty()
        && counted
            .iter()
            .all(|facts| facts.rec.cost_attribution.pr_outcome.is_none())
    {
        notes.push(UsageNote {
            code: PR_OUTCOME_UNAVAILABLE.to_owned(),
            detail: "PR outcomes and review rounds were not attributed (cost_review_attribution is off), so PRs \
                     closed without merging are not counted and review rounds are inferred from revision order"
                .to_owned(),
        });
    }

    let total = measure(&wasted);
    UsageWasteBreakdown {
        share_of_total_tokens: share(&total, overall),
        total,
        categories,
        notes,
    }
}

#[cfg(test)]
mod tests {
    use boss_protocol::{
        CREATED_VIA_CI_FIX_PREFIX, CREATED_VIA_MERGE_CONFLICT_PREFIX, CREATED_VIA_PR_REVIEW_PREFIX, ReviewYieldPhase,
        UsageWasteBreakdown, UsageWasteCategoryRow,
    };

    use crate::*;

    const CAPTURE_START: i64 = 1_785_144_180;
    const BASE_EPOCH_S: i64 = 1_790_000_000;

    fn query() -> UsageRowsQuery {
        UsageRowsQuery::builder()
            .since_epoch_s(BASE_EPOCH_S - 100)
            .until_epoch_s(BASE_EPOCH_S + 100_000)
            .generated_at_epoch_s(BASE_EPOCH_S + 100_000)
            .capture_start_epoch_s(CAPTURE_START)
            .retention_max_age_secs(14 * 86_400)
            .build()
    }

    /// A completed run on `item` whose execution is `e_<id>`, with `total`
    /// output tokens.
    fn run(id: &str, item: &str, total: i64) -> UsageRunRecord {
        let mut record = UsageRunRecord::builder()
            .run_id(id)
            .run_status("completed")
            .run_created_at_epoch_s(BASE_EPOCH_S)
            .run_host_id("local")
            .execution_id(format!("e_{id}"))
            .work_item_id(item)
            .execution_kind("task_implementation")
            .execution_status("completed")
            .execution_created_at_epoch_s(BASE_EPOCH_S)
            .driver(RecordedDriver::LaunchTuple("claude".to_owned()))
            .build();
        record.input_tokens = Some(0);
        record.output_tokens = Some(total);
        record.cache_creation_tokens = Some(0);
        record.cache_read_tokens = Some(0);
        record.cost_attribution.pr_outcome = Some("merged".to_owned());
        record
    }

    fn task(id: &str, root: &str, created_via: &str) -> UsageTaskRecord {
        UsageTaskRecord::builder()
            .task_id(id)
            .name(format!("card {id}"))
            .kind(if id == root { "task" } else { "revision" })
            .status("done")
            .product_id("prod")
            .product_name("Product")
            .chain_root_id(root)
            .run_count_all_time(1)
            .created_via(created_via)
            .build()
    }

    /// The chain row behind `run(id, item, ..)`, created `order` seconds in.
    fn chain(id: &str, item: &str, root: &str, created_via: &str, order: i64) -> ChainExecutionRecord {
        ChainExecutionRecord::builder()
            .execution_id(format!("e_{id}"))
            .chain_root_id(root)
            .task_id(item)
            .is_revision(item != root)
            .execution_kind("revision_implementation")
            .created_via(created_via)
            .created_at_epoch_s(BASE_EPOCH_S + order)
            .build()
    }

    fn waste(records: UsageWindowRecords) -> UsageWasteBreakdown {
        build_usage_stage_breakdown_report(&query(), &records, None)
            .waste
            .expect("the engine always sends the breakdown")
    }

    fn category<'a>(waste: &'a UsageWasteBreakdown, id: &str) -> &'a UsageWasteCategoryRow {
        waste
            .categories
            .iter()
            .find(|row| row.id == id)
            .unwrap_or_else(|| panic!("no category {id}"))
    }

    fn tokens(waste: &UsageWasteBreakdown) -> Vec<(&str, i64)> {
        waste
            .categories
            .iter()
            .filter(|row| row.measurement.runs_total > 0)
            .map(|row| (row.id.as_str(), row.measurement.total_tokens))
            .collect()
    }

    #[test]
    fn a_run_matching_several_categories_counts_only_in_the_first() {
        // Failed, on an archived card, and the second CI fix on its PR.
        let mut failed = run("failed", "ci2", 100);
        failed.execution_status = "failed".to_owned();
        let mut archived = task("ci2", "root", CREATED_VIA_CI_FIX_PREFIX);
        archived.status = "archived".to_owned();
        // Archived only.
        let discarded = run("discarded", "ci2", 10);
        let kept = run("kept", "root", 890);
        let result = waste(UsageWindowRecords {
            runs: vec![failed, discarded, kept],
            tasks: vec![archived, task("root", "root", "cli")],
            chain_executions: vec![
                chain("old", "ci1", "root", CREATED_VIA_CI_FIX_PREFIX, 0),
                chain("failed", "ci2", "root", CREATED_VIA_CI_FIX_PREFIX, 1),
                chain("discarded", "ci2", "root", CREATED_VIA_CI_FIX_PREFIX, 2),
            ],
            ..Default::default()
        });

        assert_eq!(tokens(&result), [("failed_executions", 100), ("discarded_output", 10)]);
        assert_eq!(result.total.total_tokens, 110);
        assert_eq!(result.share_of_total_tokens, Some(0.11));
        let failed = category(&result, "failed_executions");
        assert_eq!(failed.end_reasons.len(), 1);
        assert_eq!(failed.end_reasons[0].measurement.total_tokens, 100);
    }

    #[test]
    fn only_the_second_and_later_revision_of_a_kind_on_a_pr_is_a_repeat() {
        let conflict = CREATED_VIA_MERGE_CONFLICT_PREFIX;
        let ci = CREATED_VIA_CI_FIX_PREFIX;
        let result = waste(UsageWindowRecords {
            runs: vec![
                run("k1", "k1", 1),
                run("k2", "k2", 2),
                run("c1", "c1", 4),
                run("k3", "k3", 8),
            ],
            tasks: vec![
                task("root", "root", "cli"),
                task("k1", "root", conflict),
                task("k2", "root", conflict),
                task("c1", "root", ci),
                task("k3", "other", conflict),
            ],
            chain_executions: vec![
                chain("k1", "k1", "root", conflict, 0),
                // A second execution of the first revision is not a repeat.
                chain("k1b", "k1", "root", conflict, 5),
                chain("k2", "k2", "root", conflict, 1),
                chain("c1", "c1", "root", ci, 2),
                chain("k3", "k3", "other", conflict, 3),
            ],
            ..Default::default()
        });

        assert_eq!(tokens(&result), [("repeat_conflict_revisions", 2)]);
        let items = &category(&result, "repeat_conflict_revisions").items;
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].task_id.as_deref(), Some("root"));
        assert_eq!(items[0].name, "card root");
    }

    #[test]
    fn the_review_round_decides_review_repeats_and_order_stands_in_without_one() {
        let review = CREATED_VIA_PR_REVIEW_PREFIX;
        let mut first_round = run("r1", "r1", 1);
        first_round.cost_attribution.review_round = Some(ReviewYieldPhase::PreMergeRound1);
        let mut second_round = run("r2", "r2", 2);
        second_round.cost_attribution.review_round = Some(ReviewYieldPhase::PreMergeRound2);
        let unrounded = run("r3", "r3", 4);
        let result = waste(UsageWindowRecords {
            runs: vec![first_round, second_round, unrounded],
            tasks: vec![
                task("root", "root", "cli"),
                task("r1", "root", review),
                task("r2", "root", review),
                task("r3", "root", review),
            ],
            // `r1` sorts after `r2` here; its recorded round still wins.
            chain_executions: vec![
                chain("r2", "r2", "root", review, 0),
                chain("r1", "r1", "root", review, 1),
                chain("r3", "r3", "root", review, 2),
            ],
            ..Default::default()
        });

        assert_eq!(tokens(&result), [("repeat_review_revisions", 6)]);
        assert!(category(&result, "repeat_review_revisions").soft);
    }

    #[test]
    fn closed_prs_and_redo_cards_are_counted() {
        let mut closed = run("closed", "a", 3);
        closed.cost_attribution.pr_outcome = Some("closed_unmerged".to_owned());
        let mut redo = task("b", "b", "progression:exec_1");
        redo.name = "Restart: the thing".to_owned();
        let result = waste(UsageWindowRecords {
            runs: vec![closed, run("redo", "b", 5)],
            tasks: vec![task("a", "a", "cli"), redo],
            ..Default::default()
        });

        assert_eq!(tokens(&result), [("discarded_output", 3), ("redo_rows", 5)]);
        assert!(result.notes.is_empty());
    }

    #[test]
    fn an_empty_window_lists_every_category_with_no_share() {
        let result = waste(UsageWindowRecords::default());

        assert!(result.categories.len() > 1);
        assert!(result.categories.iter().all(|row| {
            row.measurement.runs_total == 0 && row.share_of_total_tokens.is_none() && row.items.is_empty()
        }));
        assert_eq!(result.share_of_total_tokens, None);
        assert!(result.notes.is_empty());
    }

    #[test]
    fn missing_pr_outcomes_are_disclosed() {
        let mut record = run("a", "a", 1);
        record.cost_attribution.pr_outcome = None;
        let result = waste(UsageWindowRecords {
            runs: vec![record],
            tasks: vec![task("a", "a", "cli")],
            ..Default::default()
        });

        assert_eq!(result.notes.len(), 1);
        assert_eq!(result.notes[0].code, "pr_outcome_unavailable");
    }
}
