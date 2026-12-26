//! Walk a waiting item's dependency and findings-revision edges to the root
//! blocker(s), and say who acts next.
//!
//! Cards must not stop at "waiting for X to finish" when X is itself blocked.
//! The walk follows unmet `blocks` prerequisites and outstanding family
//! revisions (findings, CI-fix, conflict-fix) from the chain owner until it
//! reaches a node that is making progress, ready for a person, or waiting on
//! CI / a merge queue. Cycles are reported as an error instead of looping.

use std::collections::{HashMap, HashSet};

use anyhow::Result;
use rusqlite::Connection;

use super::merge_blocking::REVIEW_AND_MERGE_STEP;
use super::query_ensure::id_array;
use super::review_badge::{ReviewKey, review_family_cte};
use super::status_reason::qualified_name;
use super::work_dependencies as deps;
use super::*;
use boss_engine_storage_values::dispatch_wait::{
    DISPATCH_WAIT_REASON_AWAITING_REDISPATCH, DISPATCH_WAIT_REASON_DISPATCH_PAUSED, actor_for_wait_reason,
    dispatch_wait_phrase,
};
use boss_github::pr_url::repo_pr_label;
use boss_protocol::{
    DispatchWaitBlocker, MERGE_INTENT_REASON_REPAIR_MISSING_MAIN_SNAPSHOT, MERGE_INTENT_REASON_REPAIR_OUTSIDE_SCOPE,
    MERGE_INTENT_REASON_REPAIR_REVERSED_OWNER_DECISION, MergeBlockingState, MergeIntent, NEXT_ACTOR_BOSS,
    NEXT_ACTOR_EXTERNAL, NEXT_ACTOR_HUMAN, WaitBlockerRef,
};

/// One hop on a wait chain, or a root blocker.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub(super) struct WaitHop {
    pub id: String,
    pub product_id: String,
    pub short_id: Option<i64>,
    pub kind: String,
    pub title: String,
    pub status: String,
    pub pr_url: Option<String>,
    pub pr_label: Option<String>,
    pub state_label: String,
    pub next_actor: Option<String>,
    /// The blocker card's own engine-written instruction, reworded to be read
    /// on a card waiting for it.
    pub action: Option<String>,
}

impl WaitHop {
    fn to_ref(&self) -> WaitBlockerRef {
        WaitBlockerRef::builder()
            .work_item_id(&self.id)
            .product_id(&self.product_id)
            .maybe_short_id(self.short_id)
            .kind(&self.kind)
            .title(&self.title)
            .status(&self.status)
            .maybe_pr_url(self.pr_url.clone())
            .maybe_pr_label(self.pr_label.clone())
            .state_label(&self.state_label)
            .maybe_next_actor(self.next_actor.clone())
            .build()
    }

    fn to_dispatch_blocker(&self) -> DispatchWaitBlocker {
        DispatchWaitBlocker::builder()
            .work_item_id(&self.id)
            .product_id(&self.product_id)
            .maybe_short_id(self.short_id)
            .kind(&self.kind)
            .title(&self.title)
            .maybe_pr_url(self.pr_url.clone())
            .maybe_pr_label(self.pr_label.clone())
            .state_label(&self.state_label)
            .maybe_next_actor(self.next_actor.clone())
            .build()
    }

    fn short_target(&self) -> String {
        match self.pr_label.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(pr) => pr.to_owned(),
            None => format!("'{}'", self.title),
        }
    }

    fn is_pr_in_review(&self) -> bool {
        self.status == "in_review" && self.pr_label.as_deref().is_some_and(|s| !s.trim().is_empty())
    }
}

/// Root blockers reached from one waiting item, plus the compact chain to the
/// first root. `cycle` is set when the walk closed on itself.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(super) struct WaitRoot {
    pub roots: Vec<WaitHop>,
    pub chain: Vec<WaitHop>,
    pub cycle: Option<Vec<WaitHop>>,
}

impl WaitRoot {
    pub(super) fn is_empty(&self) -> bool {
        self.roots.is_empty() && self.cycle.is_none()
    }

    pub(super) fn next_actor(&self) -> Option<String> {
        self.roots.first().and_then(|hop| hop.next_actor.clone())
    }

    pub(super) fn first_blocker(&self) -> Option<DispatchWaitBlocker> {
        self.roots.first().map(WaitHop::to_dispatch_blocker)
    }

    pub(super) fn chain_refs(&self) -> Vec<WaitBlockerRef> {
        self.chain.iter().map(WaitHop::to_ref).collect()
    }

    pub(super) fn root_refs(&self) -> Vec<WaitBlockerRef> {
        self.roots.iter().map(WaitHop::to_ref).collect()
    }

    pub(super) fn caption(&self) -> String {
        if let Some(cycle) = &self.cycle {
            let names: Vec<String> = cycle.iter().map(WaitHop::short_target).collect();
            return format!("Wait cycle: {}", names.join(" → "));
        }
        match self.roots.as_slice() {
            [] => String::new(),
            [only] => {
                let target = only.short_target();
                if only.is_pr_in_review() {
                    format!("Waiting for {target} to merge")
                } else {
                    format!("Waiting for {target}")
                }
            }
            [first, second] => {
                let suffix = if first.is_pr_in_review() && second.is_pr_in_review() {
                    " to merge"
                } else {
                    ""
                };
                format!(
                    "Waiting for {} and {}{suffix}",
                    first.short_target(),
                    second.short_target()
                )
            }
            [first, rest @ ..] => format!("Waiting for {} and {} more", first.short_target(), rest.len()),
        }
    }

    /// [`Self::caption`], followed by the next step when a person has to act.
    /// For surfaces that show the caption alone.
    pub(super) fn caption_with_action(&self) -> String {
        let caption = self.caption();
        let needs_person = self.cycle.is_some()
            || self
                .roots
                .iter()
                .any(|hop| hop.next_actor.as_deref() == Some(NEXT_ACTOR_HUMAN));
        match self.next_step().filter(|_| needs_person && !caption.is_empty()) {
            Some(step) => format!("{caption}. {step}"),
            None => caption,
        }
    }

    pub(super) fn next_step(&self) -> Option<String> {
        if self.cycle.is_some() {
            return Some("Break the dependency cycle on one of those cards.".to_owned());
        }
        if self.roots.is_empty() {
            return None;
        }
        let human_roots: Vec<&WaitHop> = self
            .roots
            .iter()
            .filter(|hop| hop.next_actor.as_deref() == Some(NEXT_ACTOR_HUMAN))
            .collect();
        match (self.roots.len(), human_roots.as_slice()) {
            (_, []) => Some(NOTHING_NEEDED_STEP.to_owned()),
            (1, [only]) => Some(human_next_step(only, "that card")),
            (_, [only]) => {
                let target = only.short_target();
                Some(human_next_step(only, &target))
            }
            _ => Some("Your move on those cards: review each item below.".to_owned()),
        }
    }
}

/// [`WaitRoot::next_step`] when no root is waiting on a person.
pub(crate) const NOTHING_NEEDED_STEP: &str = "Nothing is needed from you.";

fn human_next_step(hop: &WaitHop, place: &str) -> String {
    if let Some(action) = &hop.action {
        return format!("Your move, on {place}: {action}");
    }
    let state = hop.state_label.to_ascii_lowercase();
    let action = if state == "ready to merge" {
        "press Merge."
    } else if state.contains("conflict") {
        "resolve the merge conflict."
    } else if state == "ci failed" || state.contains("ci auto-fix exhausted") {
        "fix the failing checks or retry."
    } else if state == "changes requested" {
        "address the requested changes."
    } else if state.contains("human review") {
        "review and approve it."
    } else if state == "awaiting your answer" {
        "answer its question."
    } else if state == "awaiting gatekeeper decision" {
        "review the gatekeeper decision."
    } else if state == "awaiting your brief edit" {
        "edit its brief."
    } else if state == "waiting for you to start" {
        "start it."
    } else if state == "dispatch paused" {
        "resume dispatch."
    } else if state == "in review" {
        "review and merge it."
    } else {
        "check its status."
    };
    format!("Your move, on {place}: {action}")
}

/// A conflict fix parked after a failed attempt is a root of its own, but the
/// way to resume it is the step on the PR card that owns it, so it takes that
/// card's instruction.
fn attach_parked_fix_actions(conn: &Connection, tasks: &[Task], rows: &mut HashMap<String, NodeRow>) -> Result<()> {
    let parked: Vec<&Task> = tasks
        .iter()
        .filter(|task| task.blocked_reason.as_deref() == Some(crate::BLOCKED_REASON_SPAWNING_ATTEMPT_RETIRED))
        .collect();
    // The walk loads one level at a time, so the owners are usually not in
    // `tasks`.
    let owner_ids: Vec<&str> = parked.iter().filter_map(|fix| fix.parent_task_id.as_deref()).collect();
    let mut owners = super::query_ensure::query_tasks(conn, &owner_ids)?;
    super::merge_blocking::attach(conn, &mut owners, &mut [], "wait_root");
    for fix in parked {
        let action = owners
            .iter()
            .find(|owner| fix.parent_task_id.as_deref() == Some(owner.id.as_str()))
            .and_then(|owner| {
                let state = owner.merge_blocking_state.as_deref()?;
                action_for_another_card(state, owner.merge_intent.as_ref())
            });
        if let (Some(action), Some(node)) = (action, rows.get_mut(&fix.id)) {
            node.hop.action = Some(action);
        }
    }
    Ok(())
}

/// The blocker's `next_step`, as read from a card waiting for it. An ended
/// merge request whose typed reason names what to look at gets a short phrase
/// in place of the generic "review the pull request" step.
fn action_for_another_card(state: &MergeBlockingState, intent: Option<&MergeIntent>) -> Option<String> {
    let step = state.next_step.as_deref()?;
    if step == REVIEW_AND_MERGE_STEP {
        let short = match intent.and_then(|intent| intent.reason.as_deref()) {
            Some(MERGE_INTENT_REASON_REPAIR_OUTSIDE_SCOPE) => Some("review its extra change and press Merge again."),
            Some(MERGE_INTENT_REASON_REPAIR_REVERSED_OWNER_DECISION) => {
                Some("review the decision change and press Merge again.")
            }
            Some(MERGE_INTENT_REASON_REPAIR_MISSING_MAIN_SNAPSHOT) => {
                Some("review the rebased changes and press Merge again.")
            }
            _ => None,
        };
        if let Some(short) = short {
            return Some(short.to_owned());
        }
    }
    let step = step.strip_prefix("Your action: ").unwrap_or(step);
    // Phrases that only make sense on the blocker's own card.
    let step = step
        .replace("this item", "it")
        .replace("on the card", "on it")
        .replace("the merge status details", "its merge status details");
    let mut chars = step.chars();
    let first = chars.next()?;
    Some(first.to_lowercase().chain(chars).collect())
}

/// Rewrite phrases written from the other card's own point of view so they
/// read clearly when shown on a card waiting for it.
fn other_item_state_label(raw: &str) -> String {
    let trimmed = raw.trim();
    let text = if let Some(rest) = trimmed.strip_prefix("Merge request ended: ") {
        let body = rest
            .strip_suffix(" — review and merge again")
            .or_else(|| rest.strip_suffix(" - review and merge again"))
            .unwrap_or(rest);
        format!("its merge request ended: {body}")
    } else {
        trimmed.to_owned()
    };
    text.replace("this PR’s", "its")
        .replace("this PR's", "its")
        .replace("this PR", "that PR")
        .replace("this item’s", "its")
        .replace("this item's", "its")
        .replace("this item", "that item")
}

/// Walk from one waiting item. No statements when the caller has nothing to
/// walk; [`resolve_among`] is the batched form.
pub(super) fn resolve(conn: &Connection, start_id: &str) -> Result<WaitRoot> {
    let mut found = resolve_among(conn, &[start_id])?;
    Ok(found.remove(start_id).unwrap_or_default())
}

/// Title hops from another product with their product slug and short id: they
/// are not on the reader's board. Only those hops cost a statement.
fn qualify_foreign_hops(conn: &Connection, root: &mut WaitRoot, reader_product_id: &str) -> Result<()> {
    let hops = root
        .roots
        .iter_mut()
        .chain(&mut root.chain)
        .chain(root.cycle.iter_mut().flatten());
    for hop in hops {
        // A missing row has no product to name.
        if hop.product_id.is_empty() || hop.product_id == reader_product_id {
            continue;
        }
        let slug: String = conn.query_row("SELECT slug FROM products WHERE id = ?1", [&hop.product_id], |row| {
            row.get(0)
        })?;
        hop.title = qualified_name(&slug, &hop.kind, hop.short_id, &hop.title);
    }
    Ok(())
}

/// Walk each waiting id to its root blocker(s). Runs no statements when
/// `start_ids` is empty, so a board pass that has no revision-pending or
/// dependency-blocked cards pays nothing.
pub(super) fn resolve_among(conn: &Connection, start_ids: &[&str]) -> Result<HashMap<String, WaitRoot>> {
    if start_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let mut cache = WalkCache::load(conn, start_ids)?;
    let mut out = HashMap::new();
    for start in start_ids {
        let mut root = cache.resolve_one(start);
        if let Some(node) = cache.nodes.get(*start) {
            qualify_foreign_hops(conn, &mut root, &node.hop.product_id)?;
        }
        out.insert((*start).to_owned(), root);
    }
    Ok(out)
}

#[derive(bon::Builder)]
struct NodeRow {
    hop: WaitHop,
    autostart: bool,
    blocked_reason: Option<String>,
    merge_queue_state: Option<String>,
    merge_queue_detail: Option<String>,
    ci_required_state: Option<String>,
    pr_mergeable_state: Option<String>,
    review_required_state: Option<String>,
    deleted: bool,
    wait: Option<super::queued_wait::DispatchWait>,
    merge_blocking: Option<Box<boss_protocol::MergeBlockingState>>,
}

/// A live or pending execution used to classify a hop.
#[derive(Debug, Clone, Default)]
struct LiveExec {
    status: String,
    wait_reason: Option<String>,
    not_before: Option<String>,
    not_before_source: Option<String>,
}

#[derive(Default, bon::Builder)]
struct WalkCache {
    nodes: HashMap<String, NodeRow>,
    live: HashMap<String, LiveExec>,
    gating: HashMap<String, Vec<String>>,
    /// Outstanding todo/active/blocked revisions keyed by PR-family owner.
    outstanding_revisions: HashMap<String, Vec<String>>,
    chain_root: HashMap<String, String>,
    visiting: Vec<String>,
    /// Inner-node (depth > 0) root memos. Start-node results are not stored
    /// here: a start with no successors is empty, while the same id reached
    /// from another walk is a root.
    done_roots: HashMap<String, Vec<String>>,
    cycles: HashMap<String, Vec<String>>,
}

impl WalkCache {
    fn load(conn: &Connection, start_ids: &[&str]) -> Result<Self> {
        let mut cache = Self::default();
        let mut frontier: Vec<String> = start_ids.iter().map(|id| (*id).to_owned()).collect();
        let mut seen: HashSet<String> = frontier.iter().cloned().collect();
        while !frontier.is_empty() {
            cache.ensure_nodes(conn, &frontier)?;
            cache.ensure_live(conn, &frontier)?;
            cache.ensure_gating(conn, &frontier)?;
            cache.ensure_revisions(conn, &frontier)?;
            // Revision ids are known before their task rows; load those rows
            // so `revision_unfinished` can see todo/active/blocked.
            cache.ensure_revision_nodes(conn)?;
            let mut next = Vec::new();
            for id in &frontier {
                for succ in cache.successors(id) {
                    if seen.insert(succ.clone()) {
                        next.push(succ);
                    }
                }
            }
            frontier = next;
        }
        Ok(cache)
    }

    fn ensure_nodes(&mut self, conn: &Connection, ids: &[String]) -> Result<()> {
        let missing: Vec<&str> = ids
            .iter()
            .filter(|id| !self.nodes.contains_key(id.as_str()))
            .map(String::as_str)
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        let loaded = load_nodes(conn, &missing)?;
        self.nodes.extend(loaded);
        Ok(())
    }

    fn ensure_live(&mut self, conn: &Connection, ids: &[String]) -> Result<()> {
        let missing: Vec<&str> = ids
            .iter()
            .filter(|id| !self.live.contains_key(id.as_str()))
            .map(String::as_str)
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        for (id, status) in load_live(conn, &missing)? {
            self.live.insert(id, status);
        }
        for id in missing {
            self.live.entry(id.to_owned()).or_default();
        }
        Ok(())
    }

    fn ensure_gating(&mut self, conn: &Connection, ids: &[String]) -> Result<()> {
        let missing: Vec<_> = ids
            .iter()
            .filter(|id| !self.gating.contains_key(*id))
            .map(String::as_str)
            .collect();
        self.gating.extend(deps::gating_prereqs_many(conn, &missing)?);
        Ok(())
    }

    fn ensure_revisions(&mut self, conn: &Connection, ids: &[String]) -> Result<()> {
        let unknown: Vec<&str> = ids
            .iter()
            .filter(|id| !self.chain_root.contains_key(id.as_str()))
            .map(String::as_str)
            .collect();
        if !unknown.is_empty() {
            let roots = chain_roots(conn, &unknown)?;
            for id in &unknown {
                let owner = roots.get(*id).cloned().unwrap_or_else(|| (*id).to_owned());
                self.chain_root.insert((*id).to_owned(), owner);
            }
        }
        let mut owners: Vec<String> = ids
            .iter()
            .filter_map(|id| self.chain_root.get(id).cloned())
            .filter(|owner| !self.outstanding_revisions.contains_key(owner))
            .collect();
        owners.sort();
        owners.dedup();
        if owners.is_empty() {
            return Ok(());
        }
        let loaded = load_outstanding_revisions(conn, &owners)?;
        for owner in owners {
            self.outstanding_revisions
                .insert(owner.clone(), loaded.get(&owner).cloned().unwrap_or_default());
        }
        Ok(())
    }

    fn ensure_revision_nodes(&mut self, conn: &Connection) -> Result<()> {
        let ids: Vec<String> = self
            .outstanding_revisions
            .values()
            .flat_map(|revs| revs.iter().cloned())
            .collect();
        if ids.is_empty() {
            return Ok(());
        }
        self.ensure_nodes(conn, &ids)
    }

    fn successors(&self, id: &str) -> Vec<String> {
        let mut succ = self.gating.get(id).cloned().unwrap_or_default();
        // Revision edges belong only on the chain owner. Adding them to every
        // family member (an earlier revision R1 with findings F queued behind
        // it) closes owner → F → R1 → F and reports a false wait cycle.
        if self.chain_root.get(id).is_some_and(|owner| owner == id)
            && let Some(revs) = self.outstanding_revisions.get(id)
        {
            for rev in revs {
                if rev != id && self.revision_unfinished(rev) && !succ.contains(rev) {
                    succ.push(rev.clone());
                }
            }
        }
        succ
    }

    fn is_present(&self, id: &str) -> bool {
        self.nodes.get(id).is_some_and(|node| !node.deleted)
    }

    /// Successors that still have a live task or project row. A dangling
    /// `blocks` edge still gates dispatch, but it is not a named root.
    fn walkable_successors(&self, id: &str) -> Vec<String> {
        self.successors(id)
            .into_iter()
            .filter(|succ| self.is_present(succ))
            .collect()
    }

    fn revision_unfinished(&self, id: &str) -> bool {
        self.nodes
            .get(id)
            .is_some_and(|node| !node.deleted && matches!(node.hop.status.as_str(), "todo" | "active" | "blocked"))
    }

    fn resolve_one(&mut self, start: &str) -> WaitRoot {
        match self.dfs(start, 0) {
            WalkOutcome::Cycle(ids) => WaitRoot {
                cycle: Some(ids.into_iter().map(|id| self.hop_for(&id)).collect()),
                ..WaitRoot::default()
            },
            WalkOutcome::Roots(root_ids) => {
                let root_ids: Vec<String> = root_ids.into_iter().filter(|id| self.is_present(id)).collect();
                if root_ids.is_empty() {
                    return WaitRoot::default();
                }
                let chain_ids = self.chain_to_first(start, &root_ids);
                WaitRoot {
                    roots: root_ids.into_iter().map(|id| self.hop_for(&id)).collect(),
                    chain: chain_ids.into_iter().map(|id| self.hop_for(&id)).collect(),
                    cycle: None,
                }
            }
        }
    }

    fn dfs(&mut self, id: &str, depth: usize) -> WalkOutcome {
        if depth > 0 {
            if let Some(cycle) = self.cycles.get(id) {
                return WalkOutcome::Cycle(cycle.clone());
            }
            if let Some(roots) = self.done_roots.get(id) {
                return WalkOutcome::Roots(roots.clone());
            }
        }
        if self.visiting.iter().any(|seen| seen == id) {
            let mut cycle: Vec<String> = self.visiting.iter().skip_while(|seen| *seen != id).cloned().collect();
            cycle.push(id.to_owned());
            return WalkOutcome::Cycle(cycle);
        }
        if depth > 0 && !self.is_present(id) {
            return WalkOutcome::Roots(Vec::new());
        }

        self.visiting.push(id.to_owned());
        let successors = self.walkable_successors(id);
        let outcome = if depth > 0 && self.is_root(id, &successors) {
            WalkOutcome::Roots(vec![id.to_owned()])
        } else if successors.is_empty() {
            if depth == 0 {
                WalkOutcome::Roots(Vec::new())
            } else {
                WalkOutcome::Roots(vec![id.to_owned()])
            }
        } else {
            let mut roots = Vec::new();
            let mut cycle = None;
            for succ in &successors {
                match self.dfs(succ, depth + 1) {
                    WalkOutcome::Cycle(ids) => {
                        cycle = Some(ids);
                        break;
                    }
                    WalkOutcome::Roots(ids) => {
                        for root in ids {
                            if !roots.contains(&root) {
                                roots.push(root);
                            }
                        }
                    }
                }
            }
            match cycle {
                Some(ids) => WalkOutcome::Cycle(ids),
                None => WalkOutcome::Roots(roots),
            }
        };
        self.visiting.pop();
        if depth > 0 {
            match &outcome {
                WalkOutcome::Cycle(ids) => {
                    self.cycles.insert(id.to_owned(), ids.clone());
                }
                WalkOutcome::Roots(ids) => {
                    self.done_roots.insert(id.to_owned(), ids.clone());
                }
            }
        }
        outcome
    }

    fn is_root(&self, id: &str, successors: &[String]) -> bool {
        if self.live.get(id).is_some_and(|live| !live.status.is_empty()) {
            return true;
        }
        if let Some(node) = self.nodes.get(id)
            && node.hop.status == "blocked"
            && is_human_block(node.blocked_reason.as_deref())
        {
            // A merge conflict with a conflict-fix revision still in the
            // family is Boss work; walk to that revision instead of stopping
            // as "your move".
            if !(node.blocked_reason.as_deref() == Some("merge_conflict") && !successors.is_empty()) {
                return true;
            }
        }
        if let Some(node) = self.nodes.get(id)
            && node.hop.status == "in_review"
            && is_external_review_wait(node)
        {
            return true;
        }
        successors.is_empty()
    }

    fn chain_to_first(&self, start: &str, roots: &[String]) -> Vec<String> {
        let Some(target) = roots.first() else {
            return Vec::new();
        };
        let mut path = Vec::new();
        let mut cur = start.to_owned();
        let mut seen = HashSet::new();
        seen.insert(cur.clone());
        loop {
            let succ = self.walkable_successors(&cur);
            if succ.is_empty() {
                break;
            }
            let next = succ
                .iter()
                .find(|id| *id == target || self.reaches(id, target))
                .cloned()
                .unwrap_or_else(|| succ[0].clone());
            path.push(next.clone());
            if next == *target {
                break;
            }
            if !seen.insert(next.clone()) {
                break;
            }
            cur = next;
        }
        path
    }

    fn reaches(&self, from: &str, target: &str) -> bool {
        if from == target {
            return true;
        }
        self.done_roots
            .get(from)
            .is_some_and(|roots| roots.iter().any(|id| id == target))
    }

    fn hop_for(&self, id: &str) -> WaitHop {
        match self.nodes.get(id) {
            Some(node) => classified_hop(node, self.live.get(id).filter(|live| !live.status.is_empty())),
            None => WaitHop {
                id: id.to_owned(),
                product_id: String::new(),
                short_id: None,
                kind: "task".to_owned(),
                title: id.to_owned(),
                status: "unknown".to_owned(),
                pr_url: None,
                pr_label: None,
                state_label: "missing".to_owned(),
                next_actor: None,
                action: None,
            },
        }
    }
}

enum WalkOutcome {
    Roots(Vec<String>),
    Cycle(Vec<String>),
}

fn is_human_block(reason: Option<&str>) -> bool {
    matches!(
        reason,
        Some(
            "human"
                | "awaiting_operator_answer"
                | crate::declared_incomplete::EDITING_BRIEF
                | "awaiting_gatekeeper"
                | "deletion_signoff"
                | "question_dismissed"
                | "review_feedback"
                | "merge_conflict"
                | "worker_failed"
                | "dispatch_failed"
                | "parent_pr_closed"
                | "ci_failure_exhausted"
        )
    )
}

fn is_external_review_wait(node: &NodeRow) -> bool {
    node.merge_queue_state.as_deref() == Some("queued")
        || node.merge_queue_state.as_deref() == Some("auto_merge_enabled")
        || node.ci_required_state.as_deref() == Some("in_progress")
        || node.ci_required_state.as_deref() == Some("pending")
}

fn classified_hop(node: &NodeRow, live: Option<&LiveExec>) -> WaitHop {
    let (state, actor) = classify_state(node, live);
    let mut hop = node.hop.clone();
    hop.state_label = other_item_state_label(&state);
    hop.next_actor = (!actor.is_empty()).then(|| actor.to_owned());
    hop
}

fn classify_state(node: &NodeRow, live: Option<&LiveExec>) -> (String, &'static str) {
    if node.hop.status == "in_review"
        && let Some(state) = &node.merge_blocking
    {
        let actor = match state.next_actor.as_deref() {
            Some(NEXT_ACTOR_BOSS) => NEXT_ACTOR_BOSS,
            Some(NEXT_ACTOR_HUMAN) => NEXT_ACTOR_HUMAN,
            Some(NEXT_ACTOR_EXTERNAL) => NEXT_ACTOR_EXTERNAL,
            _ => "",
        };
        return (state.status_line.clone(), actor);
    }
    if let Some(live) = live {
        return classify_live(live);
    }
    if node.hop.kind == "project" {
        return (node.hop.status.replace('_', " "), NEXT_ACTOR_HUMAN);
    }
    if let Some(wait) = &node.wait {
        let reason = wait.reason.as_deref().unwrap_or_default();
        return (
            wait.label.clone().unwrap_or_else(|| dispatch_wait_phrase(reason)),
            actor_for_wait_reason(reason),
        );
    }
    match node.hop.status.as_str() {
        "in_review" => super::status_reason::review_state(
            node.merge_queue_state.as_deref(),
            node.merge_queue_detail.as_deref(),
            node.pr_mergeable_state.as_deref(),
            node.ci_required_state.as_deref(),
            node.review_required_state.as_deref(),
        ),
        "blocked" => super::status_reason::blocked_state(node.blocked_reason.as_deref()),
        "active" => (
            dispatch_wait_phrase(DISPATCH_WAIT_REASON_AWAITING_REDISPATCH),
            NEXT_ACTOR_BOSS,
        ),
        "todo" if node.autostart => ("queued".to_owned(), NEXT_ACTOR_BOSS),
        "todo" => ("waiting for you to start".to_owned(), NEXT_ACTOR_HUMAN),
        "done" => ("done".to_owned(), NEXT_ACTOR_HUMAN),
        other => (other.replace('_', " "), NEXT_ACTOR_HUMAN),
    }
}

fn classify_live(live: &LiveExec) -> (String, &'static str) {
    match live.status.as_str() {
        "running" => ("running".to_owned(), NEXT_ACTOR_BOSS),
        "waiting_human" => ("waiting for you".to_owned(), NEXT_ACTOR_HUMAN),
        "claimed" => ("starting".to_owned(), NEXT_ACTOR_BOSS),
        "ready" | "queued" => classify_ready_live(live),
        other => (other.replace('_', " "), NEXT_ACTOR_BOSS),
    }
}

/// Ready/queued hold, matching [`super::queued_wait::for_ready`] without
/// re-entering the wait-root walk.
fn classify_ready_live(live: &LiveExec) -> (String, &'static str) {
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let future = live
        .not_before
        .as_deref()
        .and_then(|raw| raw.parse::<i64>().ok())
        .is_some_and(|epoch| epoch > now);
    if future {
        let reason = super::queued_wait::not_before_reason(live.not_before_source.as_deref());
        return (dispatch_wait_phrase(reason), actor_for_wait_reason(reason));
    }
    if let Some(reason) = live.wait_reason.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        return (dispatch_wait_phrase(reason), actor_for_wait_reason(reason));
    }
    ("queued".to_owned(), NEXT_ACTOR_BOSS)
}

fn load_nodes(conn: &Connection, ids: &[&str]) -> Result<HashMap<String, NodeRow>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let mut rows = HashMap::new();
    let mut stmt = conn.prepare(
        "SELECT id, product_id, short_id, name, status, pr_url,
                merge_queue_state, merge_queue_detail, ci_required_state,
                pr_mergeable_state, review_required_state, blocked_reason,
                autostart, deleted_at IS NOT NULL
         FROM tasks
         WHERE id IN (SELECT value FROM json_each(?1))",
    )?;
    let task_rows = stmt.query_map([id_array(ids)], |row| {
        let pr_url: Option<String> = row.get(5)?;
        let pr_url = pr_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let pr_label = pr_url.as_deref().and_then(repo_pr_label);
        let hop = WaitHop {
            id: row.get(0)?,
            product_id: row.get(1)?,
            short_id: row.get(2)?,
            kind: "task".to_owned(),
            title: row.get(3)?,
            status: row.get(4)?,
            pr_url,
            pr_label,
            state_label: String::new(),
            next_actor: None,
            action: None,
        };
        Ok((
            hop.id.clone(),
            NodeRow {
                hop,
                merge_queue_state: row.get(6)?,
                merge_queue_detail: row.get(7)?,
                ci_required_state: row.get(8)?,
                pr_mergeable_state: row.get(9)?,
                review_required_state: row.get(10)?,
                blocked_reason: row.get(11)?,
                autostart: row.get::<_, i64>(12)? != 0,
                deleted: row.get(13)?,
                wait: None,
                merge_blocking: None,
            },
        ))
    })?;
    for row in task_rows {
        let (id, node) = row?;
        rows.insert(id, node);
    }

    let tasks = super::query_ensure::query_tasks(conn, ids)?;
    let mut review_tasks: Vec<_> = tasks
        .iter()
        .filter(|task| task.status == TaskStatus::InReview)
        .cloned()
        .collect();
    if !review_tasks.is_empty() {
        let owners: Vec<_> = review_tasks.iter().map(|task| task.id.as_str()).collect();
        let sql = format!(
            "{} SELECT id FROM family",
            review_family_cte("SELECT value FROM json_each(?1)", ReviewKey::Owner)
        );
        let mut stmt = conn.prepare(&sql)?;
        let family_ids = stmt
            .query_map([id_array(&owners)], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        review_tasks = super::query_ensure::query_tasks(conn, &family_ids)?;
        super::revision_helpers::attach_in_progress_revision_flag(&mut review_tasks, &mut []);
    }
    super::revision_helpers::attach_ai_reviewing_flag(conn, &mut review_tasks, &mut [])?;
    super::revision_helpers::attach_ai_review_state(conn, &mut review_tasks, &mut [])?;
    super::merge_blocking::attach(conn, &mut review_tasks, &mut [], "wait_root");
    for task in review_tasks {
        if let Some(node) = rows.get_mut(&task.id) {
            node.hop.action = task
                .merge_blocking_state
                .as_deref()
                .and_then(|state| action_for_another_card(state, task.merge_intent.as_ref()));
            node.merge_blocking = task.merge_blocking_state;
        }
    }
    attach_parked_fix_actions(conn, &tasks, &mut rows)?;
    // Same latest non-progression selection as the dispatch heartbeat, in one
    // id-driven batch rather than a query for each hop.
    let mut stmt = conn.prepare(
        "SELECT e.work_item_id, e.id, e.status FROM json_each(?1) item
         JOIN work_executions e ON e.id = (SELECT latest.id FROM work_executions latest
                       WHERE latest.work_item_id = item.value AND latest.kind <> 'progression'
                       ORDER BY latest.status = 'abandoned', latest.created_at DESC, latest.id DESC LIMIT 1)",
    )?;
    let latest = stmt
        .query_map([id_array(ids)], |row| {
            let raw: String = row.get(2)?;
            Ok((
                row.get::<_, String>(0)?,
                (row.get::<_, String>(1)?, parse_text_column::<ExecutionStatus>(2, &raw)?),
            ))
        })?
        .collect::<rusqlite::Result<HashMap<_, _>>>()?;
    let idle: Vec<_> = tasks
        .iter()
        .filter(|task| matches!(task.status, TaskStatus::Todo | TaskStatus::Active))
        .collect();
    let candidates: Vec<_> = idle
        .iter()
        .map(|task| super::unscheduled_wait::Candidate {
            task,
            latest: latest.get(&task.id).map(|(_, status)| status),
            execution_id: latest.get(&task.id).map(|(id, _)| id.as_str()),
        })
        .collect();
    let mut waits = super::unscheduled_wait::classify_for_walk(conn, &candidates)?;
    // A todo row can be paused before a pending execution has been minted.
    // Use the scheduler's batched pause evaluator, including its exemptions.
    let queued: Vec<_> = idle
        .iter()
        .copied()
        .filter(|task| task.status == TaskStatus::Todo && task.autostart)
        .collect();
    if !queued.is_empty()
        && let Some(pause) = super::dispatch_admission::PersistedPause::load(conn)?
    {
        for id in pause.held_among(conn, &queued)? {
            let wait = waits.entry(id).or_default();
            if matches!(
                wait.reason.as_deref(),
                None | Some("unclassified" | "awaiting_dispatch")
            ) {
                *wait = super::queued_wait::DispatchWait::named(DISPATCH_WAIT_REASON_DISPATCH_PAUSED);
            }
        }
    }
    for task in idle {
        if let Some(node) = rows.get_mut(&task.id) {
            node.wait = waits.remove(&task.id);
        }
    }
    let missing: Vec<&str> = ids.iter().copied().filter(|id| !rows.contains_key(*id)).collect();
    if missing.is_empty() {
        return Ok(rows);
    }
    let mut proj_stmt = conn.prepare(
        "SELECT id, product_id, short_id, name, status
         FROM projects
         WHERE id IN (SELECT value FROM json_each(?1))",
    )?;
    let proj_rows = proj_stmt.query_map([id_array(&missing)], |row| {
        let hop = WaitHop {
            id: row.get(0)?,
            product_id: row.get(1)?,
            short_id: row.get(2)?,
            kind: "project".to_owned(),
            title: row.get(3)?,
            status: row.get(4)?,
            pr_url: None,
            pr_label: None,
            state_label: String::new(),
            next_actor: None,
            action: None,
        };
        Ok((
            hop.id.clone(),
            NodeRow {
                hop,
                autostart: false,
                blocked_reason: None,
                merge_queue_state: None,
                merge_queue_detail: None,
                ci_required_state: None,
                pr_mergeable_state: None,
                review_required_state: None,
                deleted: false,
                wait: None,
                merge_blocking: None,
            },
        ))
    })?;
    for row in proj_rows {
        let (id, node) = row?;
        rows.insert(id, node);
    }
    Ok(rows)
}

fn load_live(conn: &Connection, ids: &[&str]) -> Result<HashMap<String, LiveExec>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let mut live: HashMap<String, LiveExec> = HashMap::new();
    let mut stmt = conn.prepare(
        "SELECT work_item_id, status, dispatch_wait_reason, dispatch_not_before,
                dispatch_not_before_source
         FROM work_executions
         WHERE work_item_id IN (SELECT value FROM json_each(?1))
           AND status IN ('queued', 'ready', 'claimed', 'running', 'waiting_human')",
    )?;
    let rows = stmt.query_map([id_array(ids)], |row| {
        Ok((
            row.get::<_, String>(0)?,
            LiveExec {
                status: row.get(1)?,
                wait_reason: row.get(2)?,
                not_before: row.get(3)?,
                not_before_source: row.get(4)?,
            },
        ))
    })?;
    for row in rows {
        let (id, exec) = row?;
        let rank = live_rank(&exec.status);
        let replace = live.get(&id).is_none_or(|cur| live_rank(&cur.status) < rank);
        if replace {
            live.insert(id, exec);
        }
    }
    Ok(live)
}

fn load_outstanding_revisions(conn: &Connection, owners: &[String]) -> Result<HashMap<String, Vec<String>>> {
    if owners.is_empty() {
        return Ok(HashMap::new());
    }
    let owner_refs: Vec<&str> = owners.iter().map(String::as_str).collect();
    let sql = format!(
        "{family}
         SELECT f.root, t.id
         FROM family f CROSS JOIN tasks t ON t.id = f.id
         WHERE t.deleted_at IS NULL
           AND t.kind = 'revision'
           AND t.status IN ('todo', 'active', 'blocked')",
        family = review_family_cte("SELECT value FROM json_each(?1)", ReviewKey::Owner),
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([id_array(&owner_refs)], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut by_owner: HashMap<String, Vec<String>> = HashMap::new();
    for row in rows {
        let (owner, revision) = row?;
        let revs = by_owner.entry(owner).or_default();
        if !revs.contains(&revision) {
            revs.push(revision);
        }
    }
    Ok(by_owner)
}

/// Work items among `ids` with a `waiting_dependency` execution. The runtime
/// overlay still checks the selected execution before applying a walked caption.
pub(super) fn waiting_dependency_ids(conn: &Connection, ids: &[&str]) -> Result<Vec<String>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    // Start from the small pending-status set. With a whole board's ids,
    // SQLite otherwise probes every item's execution history through the
    // work-item index, even though almost none are waiting on dependencies.
    let mut stmt = conn.prepare(
        "SELECT DISTINCT work_item_id FROM work_executions INDEXED BY work_executions_ready_idx
         WHERE work_item_id IN (SELECT value FROM json_each(?1))
           AND status = 'waiting_dependency'",
    )?;
    let rows = stmt.query_map([id_array(ids)], |row| row.get::<_, String>(0))?;
    let mut found = Vec::new();
    for row in rows {
        found.push(row?);
    }
    Ok(found)
}

fn live_rank(status: &str) -> u8 {
    match status {
        "running" => 5,
        "waiting_human" => 4,
        "claimed" => 3,
        "ready" => 2,
        "queued" => 1,
        _ => 0,
    }
}
