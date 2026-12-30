use super::*;

/// Resolve every derived `Task::review_guide_*` projection (`lifecycle`,
/// `readable_version_id`, `selected_comparison_id`, `stale_source`, `error`) for
/// every task/chore that carries a `pr_url`. Only a PR-bearing row can
/// own a `pr_review_guide_source_series`, and the series is the one whose
/// `canonical_pr_url` matches that row's current `pr_url` (see
/// `tools/boss/docs/designs/automatic-pr-review-guides.md`, "Ownership and
/// invariants"). Replacing the card's PR attaches a different series and
/// preserves the previous one, so a root-id-only lookup would bind the
/// retired PR's guide; until the current PR has a series the fields stay
/// `None`. A revision row's own id is never a series key (the series
/// belongs to the chain root), so this leaves a revision's fields `None`
/// even when its root has a guide — matching the design's card placement
/// (the affordance lives on the root's card, not a revision's). One scan of
/// the series table intersected with the board in memory (see
/// [`query_review_guide_card_states`]).
pub(crate) fn attach_review_guide_eligibility(
    conn: &Connection,
    tasks: &mut [Task],
    chores: &mut [Task],
) -> Result<()> {
    let roots = tasks
        .iter()
        .chain(chores.iter())
        .filter_map(|task| task.pr_url.as_deref().map(|url| (task.id.as_str(), url)))
        .collect();
    let states = query_review_guide_card_states(conn, &roots)?;
    project_review_guide_eligibility(conn, tasks, chores, &states)
}

fn project_review_guide_eligibility(
    conn: &Connection,
    tasks: &mut [Task],
    chores: &mut [Task],
    states: &HashMap<String, ReviewGuideCardState>,
) -> Result<()> {
    let files_rule = crate::review_guide_sources::doc_only::files_rule_enabled(conn)?;
    for task in tasks.iter_mut().chain(chores.iter_mut()) {
        let doc_only = crate::review_guide_sources::doc_only::is_doc_only(
            &task.kind,
            files_rule,
            states.get(&task.id).and_then(|state| state.doc_only),
        );
        let is_root = task.kind != TaskKind::Revision;
        task.review_guide_eligible = Some(is_root && !doc_only);
        let has_pr = task.pr_url.as_deref().is_some_and(|url| !url.trim().is_empty());
        task.review_guide_skip_reason =
            (is_root && doc_only && has_pr && task.review_guide_readable_version_id.is_none())
                .then(|| crate::DOC_ONLY_GUIDE_SKIP_REASON.to_owned());
    }
    Ok(())
}

pub(crate) fn attach_review_guide_state(conn: &Connection, tasks: &mut [Task], chores: &mut [Task]) -> Result<()> {
    let roots: HashMap<&str, &str> = tasks
        .iter()
        .chain(chores.iter())
        .filter_map(|task| task.pr_url.as_deref().map(|url| (task.id.as_str(), url)))
        .collect();
    let states = query_review_guide_card_states(conn, &roots)?;
    for task in tasks.iter_mut().chain(chores.iter_mut()) {
        if let Some(state) = states.get(&task.id) {
            task.review_guide_lifecycle = Some(state.lifecycle.clone());
            task.review_guide_readable_version_id = state.readable_version_id.clone();
            task.review_guide_selected_comparison_id = state.selected_comparison_id.clone();
            task.review_guide_stale_source = state.stale_source;
            task.review_guide_error = state.error.clone();
            if task.review_guide_readable_version_id.is_some() {
                task.review_guide_skip_reason = None;
            }
            if let Some(pr) = &task.pr_url {
                task.review_guide_update_status = super::review_guide_jobs::guide_updates::status(conn, &task.id, pr)?;
            }
        }
    }
    project_review_guide_eligibility(conn, tasks, chores, &states)
}

/// One series' derived card state, as returned by
/// [`query_review_guide_card_states`].
#[derive(bon::Builder)]
#[builder(on(String, into))]
struct ReviewGuideCardState {
    doc_only: Option<bool>,
    lifecycle: String,
    readable_version_id: Option<String>,
    /// Series' current comparison — the viewer's displayed version may lag
    /// the readable pointer, so the client needs this to derive *displayed*
    /// staleness rather than reusing `stale_source` (which is about the
    /// current readable version only).
    selected_comparison_id: Option<String>,
    /// `true` when the readable version's own `comparison_id` no longer
    /// matches the series' current `selected_comparison_id` — i.e. the PR's
    /// source has actually moved since that version was generated, as
    /// opposed to a same-comparison retry failure. `None` when there is no
    /// readable version to compare.
    stale_source: Option<bool>,
    /// Most recent terminal (`failed` or `cancelled`) attempt's stored error
    /// when `lifecycle` is `"failed"`.
    error: Option<String>,
}

/// Raw `pr_review_guide_source_series` row, see [`review_guide_card_states_sql`].
type ReviewGuideCardRow = (
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
    Option<bool>,
);

fn map_review_guide_card_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ReviewGuideCardRow> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
    ))
}

/// Constant SQL text for [`query_review_guide_card_states`]: root ids arrive
/// as a JSON array bound to `?1`.
pub(crate) fn review_guide_card_states_sql() -> String {
    format!(
        "SELECT s.root_task_id, s.guide_lifecycle, s.readable_version_id,
                s.selected_comparison_id, v.comparison_id,
                {REVIEW_GUIDE_LATEST_TERMINAL_ERROR_SQL}, s.canonical_pr_url, c.doc_only
         FROM pr_review_guide_source_series s
         LEFT JOIN pr_review_guide_source_comparisons c ON c.id = s.selected_comparison_id
         LEFT JOIN pr_review_guide_versions v ON v.id = s.readable_version_id
         WHERE s.root_task_id IN (SELECT value FROM json_each(?1))
         ORDER BY s.latest_observation_sequence DESC, s.id DESC"
    )
}

/// `root_task_id -> ReviewGuideCardState` for every board root in `roots`,
/// for [`attach_review_guide_state`]. A free function (not a `WorkDb`
/// method) so a board/work-tree read can call it on its own already-open
/// connection rather than opening a second one — matches
/// `review_badge::fetch_current_heads`. The `LEFT JOIN` against
/// `pr_review_guide_versions` resolves the readable version's own
/// `comparison_id` so staleness can be derived without a second round trip.
///
/// `roots` maps `root_task_id -> current_pr_url` — the series must match
/// both. One series per canonical PR (UNIQUE on `canonical_pr_url`), but
/// one root may own several series after a PR replacement, so a root-id
/// match without the URL would pick a sibling. Ordering matches
/// `get_latest_pr_review_guide_source_capture` (`latest_observation_sequence
/// DESC, id DESC`) so the two resolvers cannot disagree; first matching row
/// per root wins.
///
/// The root ids are bound as one JSON array and probed through
/// `pr_review_guide_source_series_observation_idx`, once per board root.
/// The statement text is constant (cached across assemblies) and never
/// touches `tasks`, so the cost follows the board rather than the product's
/// history. The URL comparison stays in memory so replaced PRs cannot
/// select a sibling series.
fn query_review_guide_card_states(
    conn: &Connection,
    roots: &HashMap<&str, &str>,
) -> Result<std::collections::HashMap<String, ReviewGuideCardState>> {
    if roots.is_empty() {
        return Ok(HashMap::new());
    }
    let ids = serde_json::to_string(&roots.keys().collect::<Vec<_>>())?;
    let mut stmt = conn.prepare_cached(&review_guide_card_states_sql())?;
    let rows = stmt
        .query_map([ids], map_review_guide_card_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut result = std::collections::HashMap::new();
    for (
        root_task_id,
        lifecycle,
        readable_version_id,
        selected_comparison_id,
        version_comparison_id,
        error,
        pr_url,
        doc_only,
    ) in rows
    {
        if roots.get(root_task_id.as_str()).copied() != Some(pr_url.as_str()) {
            continue;
        }
        let stale_source = readable_version_id
            .is_some()
            .then(|| selected_comparison_id != version_comparison_id);
        // DESC order: first row for this root is the active series.
        result.entry(root_task_id).or_insert(ReviewGuideCardState {
            doc_only,
            lifecycle,
            readable_version_id,
            selected_comparison_id,
            stale_source,
            error,
        });
    }
    Ok(result)
}
