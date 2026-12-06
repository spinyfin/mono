//! Walk a waiting item's dependency and findings-revision edges to the root
//! blocker(s), and say who acts next.
//!
//! Cards must not stop at "waiting for X to finish" when X is itself blocked.
//! The walk follows unmet `blocks` prerequisites and an unfinished findings
//! revision until it reaches a node that is making progress, ready for a
//! person, or waiting on CI / a merge queue. Cycles are reported as an error
//! instead of looping.

use std::collections::HashMap;

use anyhow::Result;
use rusqlite::Connection;

use super::query_ensure::id_array;
use super::review_badge::{ReviewKey, fetch_current_heads};
use super::work_dependencies as deps;
use super::*;
use boss_github::pr_url::repo_pr_label;
use boss_protocol::{DispatchWaitBlocker, NEXT_ACTOR_BOSS, NEXT_ACTOR_EXTERNAL, NEXT_ACTOR_HUMAN, WaitBlockerRef};

/// Bound on walk depth. A longer chain is treated as a root at the last hop
/// rather than looping.
const MAX_DEPTH: usize = 16;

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

    fn display_name(&self) -> String {
        match self.pr_label.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(pr) => format!("{pr} '{}'", self.title),
            None => format!("'{}'", self.title),
        }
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
            let names: Vec<String> = cycle.iter().map(WaitHop::display_name).collect();
            return format!("Wait cycle: {}", names.join(" → "));
        }
        match self.roots.as_slice() {
            [] => String::new(),
            [first] => hop_caption(first),
            [first, rest @ ..] => {
                let mut text = hop_caption(first);
                for hop in rest {
                    text.push_str("; also ");
                    text.push_str(&hop_clause(hop));
                }
                text
            }
        }
    }

    pub(super) fn chain_caption(&self) -> Option<String> {
        if self.chain.len() < 2 {
            return None;
        }
        Some(
            self.chain
                .iter()
                .map(WaitHop::display_name)
                .collect::<Vec<_>>()
                .join(" waits on "),
        )
    }
}

fn hop_caption(hop: &WaitHop) -> String {
    format!("Waiting on {}", hop_clause(hop))
}

fn hop_clause(hop: &WaitHop) -> String {
    let target = hop.display_name();
    match hop.next_actor.as_deref().map(actor_phrase) {
        Some(actor) => format!("{target}: {} ({actor})", hop.state_label),
        None => format!("{target}: {}", hop.state_label),
    }
}

fn actor_phrase(actor: &str) -> &'static str {
    match actor {
        NEXT_ACTOR_HUMAN => "your move",
        NEXT_ACTOR_BOSS => "Boss",
        NEXT_ACTOR_EXTERNAL => "external",
        _ => "unknown",
    }
}

/// Walk from one waiting item. No statements when the caller has nothing to
/// walk; [`resolve_among`] is the batched form.
pub(super) fn resolve(conn: &Connection, start_id: &str) -> Result<WaitRoot> {
    let mut found = resolve_among(conn, &[start_id])?;
    Ok(found.remove(start_id).unwrap_or_default())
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
        out.insert((*start).to_owned(), cache.resolve_one(start));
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
}

#[derive(Default, bon::Builder)]
struct WalkCache {
    nodes: HashMap<String, NodeRow>,
    live: HashMap<String, String>,
    gating: HashMap<String, Vec<String>>,
    findings: HashMap<String, Option<String>>,
    chain_root: HashMap<String, String>,
    visiting: Vec<String>,
    done_roots: HashMap<String, Vec<String>>,
    cycles: HashMap<String, Vec<String>>,
}

impl WalkCache {
    fn load(conn: &Connection, start_ids: &[&str]) -> Result<Self> {
        let mut cache = Self {
            nodes: HashMap::new(),
            live: HashMap::new(),
            gating: HashMap::new(),
            findings: HashMap::new(),
            chain_root: HashMap::new(),
            visiting: Vec::new(),
            done_roots: HashMap::new(),
            cycles: HashMap::new(),
        };
        let mut frontier: Vec<String> = start_ids.iter().map(|id| (*id).to_owned()).collect();
        let mut seen: HashMap<String, ()> = HashMap::new();
        for id in &frontier {
            seen.insert(id.clone(), ());
        }
        for _ in 0..MAX_DEPTH {
            if frontier.is_empty() {
                break;
            }
            cache.ensure_nodes(conn, &frontier)?;
            cache.ensure_live(conn, &frontier)?;
            cache.ensure_gating(conn, &frontier)?;
            cache.ensure_findings(conn, &frontier)?;
            // Findings ids are known before their task rows; load those rows
            // so `findings_unfinished` can see todo/active/blocked.
            cache.ensure_findings_nodes(conn)?;
            let mut next = Vec::new();
            for id in &frontier {
                for succ in cache.successors(id) {
                    if seen.insert(succ.clone(), ()).is_none() {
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
        for id in ids {
            if self.gating.contains_key(id) {
                continue;
            }
            let gating = deps::gating_prereqs_for(conn, id)?;
            self.gating.insert(id.clone(), gating);
        }
        Ok(())
    }

    fn ensure_findings(&mut self, conn: &Connection, ids: &[String]) -> Result<()> {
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
            .filter(|owner| !self.findings.contains_key(owner))
            .collect();
        owners.sort();
        owners.dedup();
        if owners.is_empty() {
            return Ok(());
        }
        let heads = fetch_current_heads(conn, &owners, ReviewKey::Owner)?;
        for owner in owners {
            self.findings.insert(
                owner.clone(),
                heads.get(&owner).and_then(|h| h.findings_revision_id.clone()),
            );
        }
        Ok(())
    }

    fn ensure_findings_nodes(&mut self, conn: &Connection) -> Result<()> {
        let ids: Vec<String> = self.findings.values().filter_map(|id| id.clone()).collect();
        if ids.is_empty() {
            return Ok(());
        }
        self.ensure_nodes(conn, &ids)
    }

    fn successors(&self, id: &str) -> Vec<String> {
        let mut succ = self.gating.get(id).cloned().unwrap_or_default();
        if let Some(owner) = self.chain_root.get(id)
            && let Some(Some(findings)) = self.findings.get(owner)
            && findings != id
            && self.findings_unfinished(findings)
            && !succ.contains(findings)
        {
            succ.push(findings.clone());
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

    fn findings_unfinished(&self, id: &str) -> bool {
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
        if let Some(cycle) = self.cycles.get(id) {
            return WalkOutcome::Cycle(cycle.clone());
        }
        if let Some(roots) = self.done_roots.get(id) {
            return WalkOutcome::Roots(roots.clone());
        }
        if self.visiting.iter().any(|seen| seen == id) {
            let mut cycle: Vec<String> = self.visiting.iter().skip_while(|seen| *seen != id).cloned().collect();
            cycle.push(id.to_owned());
            return WalkOutcome::Cycle(cycle);
        }
        if depth >= MAX_DEPTH {
            return WalkOutcome::Roots(vec![id.to_owned()]);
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
        match &outcome {
            WalkOutcome::Cycle(ids) => {
                self.cycles.insert(id.to_owned(), ids.clone());
            }
            WalkOutcome::Roots(ids) => {
                self.done_roots.insert(id.to_owned(), ids.clone());
            }
        }
        outcome
    }

    fn is_root(&self, id: &str, successors: &[String]) -> bool {
        if self.live.get(id).is_some_and(|status| !status.is_empty()) {
            return true;
        }
        if let Some(node) = self.nodes.get(id)
            && node.hop.status == "blocked"
            && is_human_block(node.blocked_reason.as_deref())
        {
            return true;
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
        let mut guard = 0;
        while guard < MAX_DEPTH {
            guard += 1;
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
            Some(node) => classified_hop(node, self.live.get(id).filter(|s| !s.is_empty()).map(String::as_str)),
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

fn classified_hop(node: &NodeRow, live: Option<&str>) -> WaitHop {
    let (state, actor) = classify_state(node, live);
    let mut hop = node.hop.clone();
    hop.state_label = state;
    hop.next_actor = Some(actor.to_owned());
    hop
}

fn classify_state(node: &NodeRow, live: Option<&str>) -> (String, &'static str) {
    if let Some(status) = live {
        return match status {
            "running" => ("running".to_owned(), NEXT_ACTOR_BOSS),
            "waiting_human" => ("waiting for you".to_owned(), NEXT_ACTOR_HUMAN),
            "claimed" => ("starting".to_owned(), NEXT_ACTOR_BOSS),
            "ready" | "queued" => ("queued".to_owned(), NEXT_ACTOR_BOSS),
            other => (other.replace('_', " "), NEXT_ACTOR_BOSS),
        };
    }
    match node.hop.status.as_str() {
        "in_review" => in_review_state(node),
        "blocked" => blocked_state(node),
        "active" => ("in progress".to_owned(), NEXT_ACTOR_BOSS),
        "todo" if node.autostart => ("queued".to_owned(), NEXT_ACTOR_BOSS),
        "todo" => ("waiting for you to start".to_owned(), NEXT_ACTOR_HUMAN),
        "done" => ("done".to_owned(), NEXT_ACTOR_HUMAN),
        other => (other.replace('_', " "), NEXT_ACTOR_HUMAN),
    }
}

fn in_review_state(node: &NodeRow) -> (String, &'static str) {
    if node.merge_queue_state.as_deref() == Some("queued") {
        if let Some(pos) = node
            .merge_queue_detail
            .as_deref()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
            .and_then(|val| val.get("position").and_then(|p| p.as_i64()))
        {
            return (format!("in merge queue, position {pos}"), NEXT_ACTOR_EXTERNAL);
        }
        return ("in merge queue".to_owned(), NEXT_ACTOR_EXTERNAL);
    }
    if node.merge_queue_state.as_deref() == Some("auto_merge_enabled") {
        return ("merge requested".to_owned(), NEXT_ACTOR_EXTERNAL);
    }
    if node.pr_mergeable_state.as_deref() == Some("conflicting") {
        return ("merge conflict".to_owned(), NEXT_ACTOR_HUMAN);
    }
    if node.ci_required_state.as_deref() == Some("fail") {
        return ("CI failed".to_owned(), NEXT_ACTOR_HUMAN);
    }
    if matches!(node.ci_required_state.as_deref(), Some("in_progress" | "pending")) {
        return ("CI running".to_owned(), NEXT_ACTOR_EXTERNAL);
    }
    if node.review_required_state.as_deref() == Some("changes_requested") {
        return ("changes requested".to_owned(), NEXT_ACTOR_HUMAN);
    }
    let mergeable = node.pr_mergeable_state.as_deref() == Some("mergeable");
    let ci_ok = matches!(node.ci_required_state.as_deref(), None | Some("success"));
    if mergeable && ci_ok {
        return ("ready to merge".to_owned(), NEXT_ACTOR_HUMAN);
    }
    ("in review".to_owned(), NEXT_ACTOR_HUMAN)
}

fn blocked_state(node: &NodeRow) -> (String, &'static str) {
    match node.blocked_reason.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some("awaiting_operator_answer") => ("awaiting your answer".to_owned(), NEXT_ACTOR_HUMAN),
        Some("awaiting_gatekeeper") => ("awaiting gatekeeper decision".to_owned(), NEXT_ACTOR_HUMAN),
        Some("human") => ("needs human action".to_owned(), NEXT_ACTOR_HUMAN),
        Some("review_feedback") => ("reviewer requested changes".to_owned(), NEXT_ACTOR_HUMAN),
        Some("merge_conflict") => ("merge conflict".to_owned(), NEXT_ACTOR_HUMAN),
        Some("worker_failed") => ("worker failed".to_owned(), NEXT_ACTOR_HUMAN),
        Some("dispatch_failed") => ("dispatch failed".to_owned(), NEXT_ACTOR_HUMAN),
        Some("deletion_signoff") => ("awaiting deletion sign-off".to_owned(), NEXT_ACTOR_HUMAN),
        Some("dependency") => ("waiting on dependency".to_owned(), NEXT_ACTOR_HUMAN),
        Some(reason) => (format!("blocked: {reason}"), NEXT_ACTOR_HUMAN),
        None => ("blocked: reason unknown".to_owned(), NEXT_ACTOR_HUMAN),
    }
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
            },
        ))
    })?;
    for row in task_rows {
        let (id, node) = row?;
        rows.insert(id, node);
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
            },
        ))
    })?;
    for row in proj_rows {
        let (id, node) = row?;
        rows.insert(id, node);
    }
    Ok(rows)
}

fn load_live(conn: &Connection, ids: &[&str]) -> Result<HashMap<String, String>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let mut live: HashMap<String, String> = HashMap::new();
    let mut stmt = conn.prepare(
        "SELECT work_item_id, status FROM work_executions
         WHERE work_item_id IN (SELECT value FROM json_each(?1))
           AND status IN ('queued', 'ready', 'claimed', 'running', 'waiting_human')",
    )?;
    let rows = stmt.query_map([id_array(ids)], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    for row in rows {
        let (id, status) = row?;
        let rank = live_rank(&status);
        let replace = live.get(&id).is_none_or(|cur| live_rank(cur) < rank);
        if replace {
            live.insert(id, status);
        }
    }
    Ok(live)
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
