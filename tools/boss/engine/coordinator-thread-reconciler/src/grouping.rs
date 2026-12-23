//! Decides which open threads are one topic. Only recorded structure counts:
//! the same turn, the same background agent or the same main work item. Titles
//! are never compared, and neither a shared project nor a passing mention of an
//! item is enough.
use super::*;
use boss_work_db::{CoordinatorThreadEvidence as Evidence, CoordinatorThreadTurn};

/// Tags that place a turn in a conversation, as opposed to bookkeeping for an
/// agent or a work item.
const CONVERSATION_TAGS: [&str; 2] = ["active_filter", "utility_followup"];

#[derive(Debug, Default)]
pub struct Combined {
    /// Surviving threads in their final state.
    pub threads: Vec<Thread>,
    /// Ids that no longer exist and must leave every client.
    pub removed: Vec<String>,
    /// History items whose thread tags changed.
    pub item_uids: BTreeSet<String>,
}

/// Combine open threads whose structural evidence shows one topic. Safe to
/// repeat: with nothing left to combine it only reads.
pub fn combine_duplicate_threads(db: &WorkDb, now: i64) -> Result<Combined> {
    let mut survivors = BTreeMap::new();
    let mut combined = Combined::default();
    let mut refused = BTreeSet::new();
    loop {
        let evidence = db.coordinator_thread_evidence()?;
        let Some((keep, gone)) = next_duplicate(&evidence, &refused) else {
            break;
        };
        let Some(merge) = db.merge_coordinator_threads(&keep, &gone, now)? else {
            refused.insert((keep, gone));
            continue;
        };
        survivors.remove(&merge.retired_id);
        survivors.insert(merge.thread.id.clone(), merge.thread);
        combined.removed.push(merge.retired_id);
        combined.item_uids.extend(merge.item_uids);
    }
    combined.threads = survivors.into_values().collect();
    Ok(combined)
}

/// The next pair to combine, survivor first.
fn next_duplicate(evidence: &[Evidence], refused: &BTreeSet<(String, String)>) -> Option<(String, String)> {
    let turns = shared_turn_pairs(evidence);
    evidence.iter().enumerate().find_map(|(index, a)| {
        evidence[index + 1..].iter().find_map(|b| {
            let (a_id, b_id) = (a.thread.id.as_str(), b.thread.id.as_str());
            let conversation = if turns.contains(&(a_id, b_id)) {
                Some(a_id)
            } else if turns.contains(&(b_id, a_id)) {
                Some(b_id)
            } else {
                None
            };
            let same_item = a.main_work_item.is_some() && a.main_work_item == b.main_work_item;
            if conversation.is_none() && !same_item && !opened_for_agent_of(a, b) && !opened_for_agent_of(b, a) {
                return None;
            }
            // Evidence is ordered by age, so `a` is the older thread.
            let keep_b = match (is_manual(a), is_manual(b)) {
                (true, _) => false,
                (_, true) => true,
                _ => conversation == Some(b_id),
            };
            let pair = if keep_b { (b_id, a_id) } else { (a_id, b_id) };
            let pair = (pair.0.to_owned(), pair.1.to_owned());
            (!refused.contains(&pair)).then_some(pair)
        })
    })
}

fn is_manual(evidence: &Evidence) -> bool {
    evidence.thread.creation_trigger == Trigger::Manual
}

/// `opened` exists because of an agent that `other` also carries.
fn opened_for_agent_of(opened: &Evidence, other: &Evidence) -> bool {
    other
        .thread
        .links
        .iter()
        .any(|link| link.target_kind == LinkKind::Subagent && opened.opening_agents.contains(&link.target_id))
}

/// `(conversation, opened)` pairs: a turn belongs to exactly one conversation
/// and its own agent or work item opened exactly one other thread. Anything
/// less clear-cut, such as two unrelated starts in one turn, is left alone.
fn shared_turn_pairs(evidence: &[Evidence]) -> BTreeSet<(&str, &str)> {
    let mut members = BTreeMap::<&str, Vec<(&str, &CoordinatorThreadTurn)>>::new();
    for thread in evidence {
        for turn in &thread.shared_turns {
            members
                .entry(&turn.turn_uid)
                .or_default()
                .push((&thread.thread.id, turn));
        }
    }
    members
        .into_values()
        .filter_map(|members| {
            let conversations = members
                .iter()
                .filter(|(_, turn)| {
                    !turn.opened
                        && CONVERSATION_TAGS
                            .iter()
                            .any(|source| turn.tag_sources.contains(*source))
                })
                .collect::<Vec<_>>();
            let opened = members.iter().filter(|(_, turn)| turn.opened).collect::<Vec<_>>();
            match (conversations.as_slice(), opened.as_slice()) {
                ([conversation], [opened]) => Some((conversation.0, opened.0)),
                _ => None,
            }
        })
        .collect()
}
