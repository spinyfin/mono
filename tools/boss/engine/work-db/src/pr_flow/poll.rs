use super::*;

/// The `tasks` columns a `boss pr status --refresh` observation can move, in
/// one comparable value, so [`WorkDb::set_pr_status_observation`] can report
/// whether it changed anything.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct PrObservationColumns {
    pub(super) pr_url: Option<String>,
    pub(super) pr_mergeable_state: Option<String>,
    pub(super) pr_merge_state_status: Option<String>,
    pub(super) pr_head_sha: Option<String>,
    pub(super) ci_required_state: Option<String>,
}

/// `None` when the row is absent or deleted.
pub(super) fn read_pr_observation_columns(
    conn: &Connection,
    work_item_id: &str,
) -> Result<Option<PrObservationColumns>> {
    conn.query_row(
        "SELECT pr_mergeable_state, pr_merge_state_status, pr_head_sha, ci_required_state, pr_url
         FROM tasks WHERE id = ?1 AND deleted_at IS NULL",
        params![work_item_id],
        |row| {
            Ok(PrObservationColumns {
                pr_url: row.get(4)?,
                pr_mergeable_state: row.get(0)?,
                pr_merge_state_status: row.get(1)?,
                pr_head_sha: row.get(2)?,
                ci_required_state: row.get(3)?,
            })
        },
    )
    .optional()
    .map_err(anyhow::Error::from)
}

/// GitHub's UNKNOWN means recomputation, not a new mergeability verdict.
/// Share this rule with on-demand refreshes so either writer preserves facts.
pub(super) fn retain_known_poll_value<'a>(prior: Option<&'a str>, incoming: &'a str) -> &'a str {
    if incoming.eq_ignore_ascii_case("unknown")
        && let Some(known) = prior.filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("unknown"))
    {
        return known;
    }
    incoming
}
