//! One thread per request: filed work joins the conversation it came from, and
//! a mention reopens a finished thread only when the turn is about that item.
use super::*;

pub(super) struct Filed {
    pub entity: selectors::Entity,
    /// The command also started a run.
    pub kickoff: bool,
    /// A project kickoff or an explicit start, never part of a plain batch.
    pub deliberate: bool,
}

/// Work the root turn itself filed or started, by target id. RPC peer ancestry
/// alone is insufficient: a completed root Execute must also identify the
/// observed target in this exact turn.
pub(super) fn filed(
    db: &WorkDb,
    turn_id: &str,
    snapshot: &AttributionSnapshot,
    observations: &[CoordinatorThreadRpc],
) -> Result<BTreeMap<String, Filed>> {
    let mut filed: BTreeMap<String, Filed> = BTreeMap::new();
    for rpc in observations.iter().filter(|rpc| rpc.turn_id == turn_id) {
        let Some(entity) = selectors::entity(db, &rpc.target_id)? else {
            continue;
        };
        let mut proven = false;
        for tool in &snapshot.root_executions {
            if tool.turn_id.as_deref() == Some(turn_id)
                && proof::proves(db, tool, &rpc.operation, &rpc.target_id, &entity)?
            {
                proven = true;
                break;
            }
        }
        if proven {
            let deliberate = matches!(rpc.operation.as_str(), "project" | "start");
            let found = filed.entry(entity.link.target_id.clone()).or_insert(Filed {
                entity,
                kickoff: false,
                deliberate: false,
            });
            found.kickoff |= deliberate || rpc.started;
            found.deliberate |= deliberate;
        }
    }
    Ok(filed)
}

pub(super) struct Mention {
    pub seeds: Vec<Thread>,
    pub anchors: Vec<String>,
    pub reopen: bool,
    /// A thread made now from filings recorded before filings had threads.
    pub promoted: bool,
}

pub(super) struct MentionTurn {
    pub completed: bool,
    pub mentions: usize,
    pub filing: bool,
    pub discussing: bool,
    pub activity_at: i64,
}

/// What the owner naming `entity` does to the threads about it. An open thread
/// takes the turn. A finished one is touched only when the finished turn names
/// this item alone and is asking about or discussing it: reopened to discuss
/// it, or left resolved when the turn went on to file more work. Closed threads
/// are never the conversation a new filing attaches to.
pub(super) fn mention(
    db: &WorkDb,
    entity: &selectors::Entity,
    turn_uid: &str,
    turn: MentionTurn,
) -> Result<Option<Mention>> {
    let mut candidates = db.coordinator_thread_candidates(&entity.link)?;
    let mut anchors = vec![turn_uid.to_owned()];
    let (open, mut finished): (Vec<_>, Vec<_>) = candidates
        .drain(..)
        .partition(|thread| matches!(thread.status, ThreadStatus::Active | ThreadStatus::Reported));
    if !open.is_empty() {
        return Ok(Some(Mention {
            seeds: open,
            anchors,
            reopen: false,
            promoted: false,
        }));
    }
    if !turn.completed || turn.mentions != 1 {
        return Ok(None);
    }
    if turn.filing {
        finished.retain(|thread| thread.status != ThreadStatus::Closed);
    } else if !turn.discussing {
        return Ok(None);
    }
    finished.sort_by_key(|thread| thread.last_activity_at);
    if let Some(latest) = finished.pop() {
        return Ok(Some(Mention {
            seeds: vec![latest],
            anchors,
            reopen: !turn.filing,
            promoted: false,
        }));
    }
    let latent = db.coordinator_latent_turns(&entity.link.target_id)?;
    if turn.filing || latent.is_empty() {
        return Ok(None);
    }
    anchors.splice(0..0, latent);
    Ok(Some(Mention {
        seeds: vec![entity.seed(
            &format!("thr_followup_{}", entity.link.target_id),
            Trigger::Followup,
            turn.activity_at,
        )],
        anchors,
        reopen: true,
        promoted: true,
    }))
}

/// Attach everything a turn filed to its conversation. Without one, items that
/// already have a thread return to it and the rest share one new thread.
pub(super) fn attach(
    db: &WorkDb,
    turn_uid: &str,
    filed: &BTreeMap<String, Filed>,
    conversation: BTreeMap<String, Thread>,
    activity_at: i64,
) -> Result<Vec<Thread>> {
    let links = |items: &[&Filed]| items.iter().map(|f| f.entity.link.clone()).collect::<Vec<_>>();
    let mut targets = Vec::new();
    let mut new = Vec::new();
    if conversation.is_empty() {
        for item in filed.values() {
            let mut own = db.coordinator_thread_candidates(&item.entity.link)?;
            own.retain(|thread| {
                thread.status != ThreadStatus::Closed
                    && thread
                        .links
                        .iter()
                        .any(|link| link.target_id == item.entity.link.target_id)
            });
            match own.into_iter().max_by_key(|thread| thread.last_activity_at) {
                Some(mut thread) => {
                    thread.links = links(&[item]);
                    targets.push(thread);
                }
                None => new.push(item),
            }
        }
    } else {
        let all = filed.values().collect::<Vec<_>>();
        for mut thread in conversation.into_values() {
            thread.links = links(&all);
            targets.push(thread);
        }
    }
    if let Some(first) = new.first() {
        let shared = first
            .entity
            .project
            .clone()
            .filter(|project| new.iter().all(|f| f.entity.project.as_ref() == Some(project)));
        let mut seed = first.entity.seed(
            &format!("thr_work_{}", first.entity.link.target_id),
            Trigger::WorkItem,
            activity_at,
        );
        seed.links = links(&new);
        seed.primary_project_id = shared.clone();
        if new.len() > 1 {
            let project = match shared.as_deref() {
                Some(id) => selectors::entity(db, id)?,
                None => None,
            };
            let title = project.map_or_else(
                || {
                    format!(
                        "{} +{}",
                        first.entity.name.chars().take(42).collect::<String>(),
                        new.len() - 1
                    )
                },
                |project| project.name.chars().take(48).collect(),
            );
            // A placeholder the follow-up pass may name after the topic.
            seed.title = title;
            seed.title_source = "seed".into();
        }
        targets.push(seed);
    }
    targets
        .into_iter()
        .map(|seed| {
            db.reconcile_coordinator_thread(
                &seed,
                std::slice::from_ref(&turn_uid.to_owned()),
                "engine_work_item",
                false,
            )
        })
        .collect()
}
