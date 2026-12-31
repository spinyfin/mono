//! Revisioned hub board state, independent of SQL and worker transport.
//!
//! Producers supply complete affected cards and per-run runtime projections.
//! Old relationships are retained until the batch commits, so removing or
//! reparenting a revision still refreshes the family it left. A missing base or
//! an oversized closure requires an authoritative snapshot, never a partial apply.
use boss_protocol::{Task, TaskKind, TaskRuntime, WorkTree};
use std::collections::{BTreeSet, HashMap};

mod navigator_ring;

pub use navigator_ring::{CatchUpPlan, NavigatorDeltaEntry, NavigatorDeltaRing, NavigatorResetReason};

pub const MAX_AFFECTED: usize = 256;
pub const MAX_CARDS: usize = 16_384;

#[derive(Debug, PartialEq, Eq)]
pub enum Recovery {
    RevisionGap,
    TooManyAffected,
}

pub struct Projection {
    revision: u64,
    tree: WorkTree,
    relatives: HashMap<String, BTreeSet<String>>,
}

/// One atomic replacement, including removals. Runtime values are supplied by
/// the hub's existing execution/run projection; a future spoke consumer uses
/// this same interface after applying its observations to authoritative state.
pub struct Change {
    pub base: u64,
    pub revision: u64,
    pub affected: BTreeSet<String>,
    pub tasks: Vec<Task>,
    pub runtimes: Vec<TaskRuntime>,
}

impl Projection {
    pub fn snapshot(revision: u64, tree: WorkTree) -> Self {
        let mut projection = Self {
            revision,
            tree,
            relatives: HashMap::new(),
        };
        projection.index_relationships();
        projection
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }
    pub fn tree(&self) -> &WorkTree {
        &self.tree
    }

    pub fn set_dependencies(&mut self, dependencies: Vec<boss_protocol::WorkItemDependency>) {
        self.tree.dependencies = dependencies;
    }

    pub fn set_done_sections(&mut self, done_sections: Vec<boss_protocol::DoneSectionSummary>) {
        self.tree.done_sections = done_sections;
    }

    pub fn set_dependency_refs(&mut self, dependency_refs: Vec<boss_protocol::WorkItemReference>) {
        self.tree.dependency_refs = dependency_refs;
    }

    pub fn set_external_dependency_refs(&mut self, refs: Vec<boss_protocol::ExternalDependencyRef>) {
        self.tree.external_dependency_refs = refs;
    }

    pub fn set_projects(&mut self, projects: Vec<boss_protocol::Project>) {
        self.tree.projects = projects;
    }

    pub fn set_ideas(&mut self, ideas: Vec<boss_protocol::Idea>) {
        self.tree.ideas = ideas;
    }

    pub fn set_attention_items(&mut self, items: Vec<boss_protocol::WorkAttentionItem>) {
        self.tree.attention_items = items;
    }

    pub fn set_attentions(
        &mut self,
        groups: Vec<boss_protocol::AttentionGroup>,
        members: Vec<boss_protocol::Attention>,
    ) {
        self.tree.attention_groups = groups;
        self.tree.attention_members = members;
    }

    pub fn set_planner_runs(&mut self, runs: Vec<boss_protocol::PlannerRunSummary>) {
        self.tree.planner_runs = runs;
    }

    /// Expand the OLD graph before reading the new one. Both ends of a link
    /// matter: ancestors read descendant status, descendants read root PRs.
    /// `limit` bounds the ids walked; [`Self::apply`] separately bounds the
    /// cards replaced.
    pub fn affected(
        &self,
        seeds: impl IntoIterator<Item = String>,
        limit: usize,
    ) -> Result<BTreeSet<String>, Recovery> {
        let mut ids = BTreeSet::new();
        let mut pending: Vec<_> = seeds.into_iter().collect();
        while let Some(id) = pending.pop() {
            if !ids.insert(id.clone()) {
                continue;
            }
            if ids.len() > limit {
                return Err(Recovery::TooManyAffected);
            }
            if let Some(related) = self.relatives.get(&id) {
                pending.extend(related.iter().filter(|id| !ids.contains(*id)).cloned());
            }
        }
        Ok(ids)
    }

    /// Reject before mutation. The caller recovers with a snapshot on error.
    pub fn apply(&mut self, change: Change) -> Result<(), Recovery> {
        if change.base != self.revision || change.revision < change.base {
            return Err(Recovery::RevisionGap);
        }
        if change.affected.len() > MAX_AFFECTED {
            return Err(Recovery::TooManyAffected);
        }
        if change.affected.is_empty() && change.tasks.is_empty() && change.runtimes.is_empty() {
            self.revision = change.revision;
            return Ok(());
        }
        self.tree.tasks.retain(|t| !change.affected.contains(&t.id));
        self.tree.chores.retain(|t| !change.affected.contains(&t.id));
        for task in change.tasks {
            if is_chore(&task) {
                self.tree.chores.push(task);
            } else {
                self.tree.tasks.push(task);
            }
        }
        self.tree.tasks.sort_by(task_order);
        self.tree.chores.sort_by(chore_order);
        let mut runtimes: HashMap<_, _> = std::mem::take(&mut self.tree.task_runtimes)
            .into_iter()
            .filter(|r| !change.affected.contains(&r.work_item_id))
            .chain(change.runtimes)
            .map(|r| (r.work_item_id.clone(), r))
            .collect();
        self.tree.task_runtimes = self
            .tree
            .tasks
            .iter()
            .chain(&self.tree.chores)
            .filter_map(|task| runtimes.remove(&task.id))
            .collect();
        self.revision = change.revision;
        self.index_relationships();
        Ok(())
    }

    fn index_relationships(&mut self) {
        self.relatives.clear();
        for task in self.tree.tasks.iter().chain(&self.tree.chores) {
            if let Some(parent) = &task.parent_task_id {
                self.relatives
                    .entry(task.id.clone())
                    .or_default()
                    .insert(parent.clone());
                self.relatives
                    .entry(parent.clone())
                    .or_default()
                    .insert(task.id.clone());
            }
        }
    }
}

pub fn is_chore(task: &Task) -> bool {
    matches!(task.kind, TaskKind::Chore | TaskKind::Followup) && task.project_id.is_none()
}

/// The order of the board's tasks lane: by ordinal (a card without one sorts
/// as 0, which puts a project's design task first), then by creation time,
/// then by id. Ids are unique, so this is a total order.
///
/// This and [`chore_order`] are the only definitions of board order. A
/// complete read and an incremental change both order their cards with them,
/// so the two cannot disagree.
pub fn task_order(a: &Task, b: &Task) -> std::cmp::Ordering {
    (a.ordinal.unwrap_or(0), &a.created_at, &a.id).cmp(&(b.ordinal.unwrap_or(0), &b.created_at, &b.id))
}

/// The order of the board's chores lane: by creation time, then by id.
pub fn chore_order(a: &Task, b: &Task) -> std::cmp::Ordering {
    (&a.created_at, &a.id).cmp(&(&b.created_at, &b.id))
}

#[cfg(test)]
mod board_projection_tests {
    use super::*;
    use boss_protocol::{Product, TaskStatus};

    fn model() -> Projection {
        let task = |id: &str, parent: Option<&str>| {
            Task::builder()
                .id(id)
                .product_id("p")
                .name(id)
                .description("")
                .created_at("1")
                .updated_at("1")
                .kind(TaskKind::Revision)
                .status(TaskStatus::Todo)
                .maybe_parent_task_id(parent)
                .build()
        };
        Projection::snapshot(
            4,
            WorkTree::builder()
                .product(
                    Product::builder()
                        .id("p")
                        .name("p")
                        .slug("p")
                        .description("")
                        .status("active")
                        .created_at("1")
                        .updated_at("1")
                        .build(),
                )
                .projects(vec![])
                .tasks(vec![task("root", None), task("child", Some("root"))])
                .chores(vec![])
                .dependencies(vec![])
                .task_runtimes(vec![])
                .ideas(vec![])
                .build(),
        )
    }

    #[test]
    fn lane_orders_break_ties_by_creation_time_then_id() {
        let card = |id: &str, ordinal: Option<i64>, created_at: &str| {
            Task::builder()
                .id(id)
                .product_id("p")
                .name(id)
                .description("")
                .created_at(created_at)
                .updated_at("1")
                .kind(TaskKind::Investigation)
                .status(TaskStatus::Todo)
                .maybe_ordinal(ordinal)
                .build()
        };
        let mut cards = vec![
            card("late", Some(1), "9"),
            card("b", Some(1), "5"),
            card("a", Some(1), "5"),
            card("unordered", None, "7"),
            card("negative", Some(-1), "8"),
        ];
        let ids = |cards: &[Task]| cards.iter().map(|card| card.id.clone()).collect::<Vec<_>>();

        // A card with no ordinal sorts as ordinal 0.
        cards.sort_by(task_order);
        assert_eq!(ids(&cards), ["negative", "unordered", "a", "b", "late"]);
        // Chores have no ordinal to sort by.
        cards.sort_by(chore_order);
        assert_eq!(ids(&cards), ["a", "b", "unordered", "negative", "late"]);
    }

    #[test]
    fn gap_and_oversized_batches_leave_the_snapshot_untouched() {
        let mut model = model();
        assert_eq!(
            model.apply(Change {
                base: 3,
                revision: 5,
                affected: BTreeSet::from(["root".into()]),
                tasks: vec![],
                runtimes: vec![]
            }),
            Err(Recovery::RevisionGap)
        );
        assert_eq!(
            model.apply(Change {
                base: 4,
                revision: 5,
                affected: (0..=MAX_AFFECTED).map(|i| i.to_string()).collect(),
                tasks: vec![],
                runtimes: vec![]
            }),
            Err(Recovery::TooManyAffected)
        );
        assert_eq!(model.revision(), 4);
        assert_eq!(model.tree().tasks.len(), 2);
    }

    #[test]
    fn removed_child_retains_its_old_parent_until_atomic_apply() {
        let mut model = model();
        assert_eq!(
            model.affected(["child".into()], MAX_AFFECTED).unwrap(),
            BTreeSet::from(["child".into(), "root".into()])
        );
        model
            .apply(Change {
                base: 4,
                revision: 5,
                affected: BTreeSet::from(["child".into()]),
                tasks: vec![],
                runtimes: vec![],
            })
            .unwrap();
        assert_eq!(model.tree().tasks.len(), 1);
        assert_eq!(
            model.affected(["root".into()], MAX_AFFECTED).unwrap(),
            BTreeSet::from(["root".into()])
        );
    }
}
