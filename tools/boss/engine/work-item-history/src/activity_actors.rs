//! Which characters to show on each Activity entry.
//!
//! A character is shown only when it is recorded for that particular run, or
//! follows from one: an entry with nothing recorded gets none.

use std::collections::{HashMap, HashSet};

use boss_engine_storage_values::work_item_history::{
    ActivityActorFacts, ActivityFeedSnapshot, ActivityRunRecord, HistoryAuditRow, START_EXECUTION_RUN_BASIS,
    UNATTRIBUTED_WRITE,
};
use boss_protocol::{ActivityActor, ActivityEvent, ActivityFeed, StatusActor, WorkItemHistoryEventKind};
use serde_json::Value;

use WorkItemHistoryEventKind as Kind;

/// The coordinator's character.
const COORDINATOR_PERSONA: &str = "Picard";
/// A run and the status row it caused are stamped in one transaction, by two
/// clock reads.
const START_SKEW_SECS: i64 = 2;
const SUPERVISOR_ROLE: &str = "supervisor";

/// Fill in `actors` on every entry of `feed`, which was built from `snapshot`.
pub fn attach_activity_actors(feed: &mut ActivityFeed, snapshot: &ActivityFeedSnapshot, facts: &ActivityActorFacts) {
    let rows: HashMap<i64, &HistoryAuditRow> = snapshot
        .context_rows
        .iter()
        .chain(&snapshot.rows)
        .map(|row| (row.id, row))
        .collect();
    for event in &mut feed.events {
        if let Some(row) = rows.get(&event.ledger_id) {
            event.actors = actors_for(event, row, facts);
        }
    }
}

fn actors_for(event: &ActivityEvent, row: &HistoryAuditRow, facts: &ActivityActorFacts) -> Vec<ActivityActor> {
    let kind = event.event.kind;
    if kind == Kind::WorkItemCreated {
        return facts
            .coordinator_created
            .iter()
            .find(|created| created.work_item_id == row.work_item_id)
            .map(|created| coordinator("filed it", created.background))
            .into_iter()
            .collect();
    }
    if let Some(verb) = coordinator_verb(kind)
        && let Some(background) = coordinator_on(row)
    {
        return vec![coordinator(verb, background)];
    }
    match kind {
        Kind::WorkItemStarted | Kind::WorkItemResumed => started(kind, row, facts),
        Kind::PrOpened | Kind::PrDrafted | Kind::PrPublished => pull_request(row, facts),
        Kind::ReviewStarted | Kind::ReviewCompleted => review(kind, row, facts),
        _ => Vec::new(),
    }
}

/// What the coordinator did, for the kinds that are its own action when its
/// name is on the row.
fn coordinator_verb(kind: Kind) -> Option<&'static str> {
    Some(match kind {
        Kind::WorkItemStarted => "started it",
        Kind::WorkItemResumed => "resumed it",
        Kind::WorkItemArchived => "archived it",
        Kind::WorkItemDeleted => "deleted it",
        Kind::WorkItemRestored => "restored it",
        Kind::MergeRequested => "asked to merge it",
        Kind::MergeCancelled => "cancelled the merge",
        _ => return None,
    })
}

/// Whether a coordinator made the write behind `row`, and if so whether it
/// was the background one.
fn coordinator_on(row: &HistoryAuditRow) -> Option<bool> {
    if row.basis == UNATTRIBUTED_WRITE {
        return None;
    }
    if row.actor == StatusActor::BgCoordinator.as_str() {
        Some(true)
    } else {
        (row.actor == boss_protocol::LAST_STATUS_ACTOR_BOSS).then_some(false)
    }
}

/// Both coordinators share a character; the role says which one it was.
fn coordinator(verb: &str, background: bool) -> ActivityActor {
    let which = if background {
        "background coordinator"
    } else {
        "coordinator"
    };
    ActivityActor {
        name: COORDINATOR_PERSONA.to_owned(),
        role: format!("{verb} as the {which}"),
        reconciler: false,
        agent_type: None,
        run: None,
    }
}

fn agent(run: &ActivityRunRecord, role: &str) -> ActivityActor {
    ActivityActor {
        name: run.persona.clone(),
        role: role.to_owned(),
        reconciler: false,
        agent_type: run.agent_type.clone(),
        run: Some(run.source.clone()),
    }
}

/// The one run started by the write behind `row`. A replacement for a launch
/// deferred before it reached a worker carries the first cancelled attempt's
/// `started_at`, so it still matches the original Started row. Two candidates
/// means it cannot be told which, so neither is shown. A coordinator that
/// asked for that run is shown ahead of the agent doing it.
fn started(kind: Kind, row: &HistoryAuditRow, facts: &ActivityActorFacts) -> Vec<ActivityActor> {
    if row.basis != START_EXECUTION_RUN_BASIS {
        return Vec::new();
    }
    let Ok(changed_at) = row.changed_at.parse::<i64>() else {
        return Vec::new();
    };
    let mut matches = facts.started_runs.iter().filter(|started| {
        started.source.work_item_id == row.work_item_id
            && (0..=START_SKEW_SECS).contains(&(changed_at - started.started_at))
    });
    match (matches.next(), matches.next()) {
        (Some(only), None) => {
            let requester = facts
                .coordinator_started
                .iter()
                .find(|start| start.run_id == only.source.run_id)
                .zip(coordinator_verb(kind))
                .map(|(start, verb)| coordinator(verb, start.background));
            requester.into_iter().chain([agent(only, "did the work")]).collect()
        }
        _ => Vec::new(),
    }
}

/// Everyone who had worked on the pull request by the time of `row`, each
/// character once.
fn pull_request(row: &HistoryAuditRow, facts: &ActivityActorFacts) -> Vec<ActivityActor> {
    let (Some(url), Ok(changed_at)) = (row.new_value.as_deref(), row.changed_at.parse::<i64>()) else {
        return Vec::new();
    };
    let mut actors: Vec<ActivityActor> = Vec::new();
    for pr in &facts.pr_runs {
        if pr.pr_url == url
            && pr.run.created_at <= changed_at
            && !actors.iter().any(|actor| actor.name == pr.run.persona)
        {
            actors.push(agent(&pr.run, "did the work"));
        }
    }
    actors
}

/// The reviewers, then, once the review is over, whoever combined them.
fn review(kind: Kind, row: &HistoryAuditRow, facts: &ActivityActorFacts) -> Vec<ActivityActor> {
    let batch_id = row
        .detail
        .as_deref()
        .and_then(|detail| serde_json::from_str::<Value>(detail).ok())
        .and_then(|detail| detail.get("batch_id").and_then(Value::as_str).map(str::to_owned));
    let Some(batch_id) = batch_id else {
        return Vec::new();
    };
    let completed = kind == Kind::ReviewCompleted;
    // A failed review shares the completed kind; nobody finished it.
    if completed && row.new_value.as_deref() != Some("completed") {
        return Vec::new();
    }
    let Ok(changed_at) = row.changed_at.parse::<i64>() else {
        return Vec::new();
    };
    let mut seen_roles = HashSet::new();
    let members: Vec<_> = facts
        .review_runs
        .iter()
        .filter(|member| {
            member.batch_id == batch_id
                && member.run.created_at <= changed_at
                && (!completed || member.reported)
                && seen_roles.insert(member.role.as_str())
        })
        .collect();
    let (supervisors, reviewers): (Vec<_>, Vec<_>) =
        members.into_iter().partition(|member| member.role == SUPERVISOR_ROLE);
    let verb = if completed { "reviewed" } else { "reviewing" };
    let mut actors: Vec<ActivityActor> = reviewers.iter().map(|member| agent(&member.run, verb)).collect();
    if completed {
        actors.extend(supervisors.iter().map(|member| ActivityActor {
            reconciler: true,
            ..agent(&member.run, "combined the reviews")
        }));
    }
    actors
}
