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

/// Stage merge-flow event-bus notifications when a PR poll/status update
/// changes mergeability to conflicting or brings an active merge intent to
/// clean+green (or a new head while clean+green). Events are staged on
/// `pending` and published only after the enclosing transaction commits.
pub(super) fn stage_merge_flow_poll_events(
    tx: &rusqlite::Transaction<'_>,
    pending: &mut PendingEvents,
    work_item_id: &str,
    before: Option<&PrObservationColumns>,
    mergeable: &str,
    ci_state: Option<&str>,
    head_sha: Option<&str>,
) -> Result<()> {
    let Some(before) = before else {
        return Ok(());
    };
    let Some(pr_url) = before.pr_url.as_deref().filter(|url| !url.is_empty()) else {
        return Ok(());
    };
    let prior_mergeable = before.pr_mergeable_state.as_deref();
    let became_conflicting = mergeable.eq_ignore_ascii_case("conflicting")
        && !prior_mergeable.is_some_and(|prior| prior.eq_ignore_ascii_case("conflicting"));
    let became_ready_to_settle = mergeable.eq_ignore_ascii_case("mergeable")
        && ci_state == Some("success")
        && (!prior_mergeable.is_some_and(|prior| prior.eq_ignore_ascii_case("mergeable"))
            || before.ci_required_state.as_deref() != Some("success")
            || head_sha.is_some_and(|head| !head.is_empty() && before.pr_head_sha.as_deref() != Some(head)));
    if !became_conflicting && !became_ready_to_settle {
        return Ok(());
    }
    if crate::merge_intent::query_active(tx, work_item_id, pr_url)?.is_none() {
        return Ok(());
    }
    let resolved_head = head_sha
        .filter(|head| !head.is_empty())
        .or(before.pr_head_sha.as_deref())
        .map(str::to_owned);
    if became_conflicting {
        pending.push(boss_event_bus::Event::PrMergeabilityConflicting {
            work_item_id: work_item_id.to_owned(),
            pr_url: pr_url.to_owned(),
            head_sha: resolved_head,
        });
    } else if became_ready_to_settle {
        pending.push(boss_event_bus::Event::MergeIntentReadyToSettle {
            work_item_id: work_item_id.to_owned(),
            pr_url: pr_url.to_owned(),
            head_sha: resolved_head,
        });
    }
    Ok(())
}
