//! The parts of a retained board that are not cards. Each is one indexed
//! query per product, so a write to its table reads it again in place.
use super::scope::Journal;
use super::*;
use boss_protocol::PlannerRunSummary;

/// The replaced collections; `None` keeps the retained one.
#[derive(Default)]
pub(super) struct Collections {
    projects: Option<Vec<Project>>,
    ideas: Option<Vec<Idea>>,
    attention_items: Option<Vec<WorkAttentionItem>>,
    attentions: Option<(Vec<AttentionGroup>, Vec<Attention>)>,
    planner_runs: Option<Vec<PlannerRunSummary>>,
}

impl Collections {
    /// Reads again the collections whose tables `journal` names.
    pub(super) fn changed(conn: &Connection, product: &str, journal: &Journal) -> Result<Self> {
        let mut changed = Self::default();
        if journal.touches(&["projects"]) {
            changed.projects = Some(crate::workitems::read_board_projects(conn, product)?);
        }
        if journal.touches(&["ideas"]) {
            changed.ideas = Some(list_ideas_in_tx(conn, product, None)?);
        }
        // Candidate notices are listed while their origin card is live.
        if journal.touches(&["work_attention_items", "tasks"]) {
            changed.attention_items = Some(crate::attentions::reads::list_items(conn, product)?);
        }
        if journal.touches(&["attention_groups", "attentions"]) {
            changed.attentions = Some(crate::attentions::reads::list_groups_with_members(
                conn, product, None, None, None, None,
            )?);
        }
        if journal.touches(&["planner_runs"]) {
            changed.planner_runs = Some(crate::planner_runs::latest_settled_planner_run_summaries(
                conn, product,
            )?);
        }
        Ok(changed)
    }

    pub(super) fn projects(&self) -> Option<&[Project]> {
        self.projects.as_deref()
    }

    /// Encoded sizes of the retained collections that go and of those that
    /// replace them.
    pub(super) fn bytes(&self, tree: &WorkTree) -> Result<(usize, usize)> {
        let mut removed = 0;
        let mut added = 0;
        let mut replace = |old: serde_json::Result<Vec<u8>>, new: serde_json::Result<Vec<u8>>| -> Result<()> {
            removed += old?.len();
            added += new?.len();
            Ok(())
        };
        if let Some(projects) = &self.projects {
            replace(serde_json::to_vec(&tree.projects), serde_json::to_vec(projects))?;
        }
        if let Some(ideas) = &self.ideas {
            replace(serde_json::to_vec(&tree.ideas), serde_json::to_vec(ideas))?;
        }
        if let Some(items) = &self.attention_items {
            replace(serde_json::to_vec(&tree.attention_items), serde_json::to_vec(items))?;
        }
        if let Some((groups, members)) = &self.attentions {
            replace(serde_json::to_vec(&tree.attention_groups), serde_json::to_vec(groups))?;
            replace(serde_json::to_vec(&tree.attention_members), serde_json::to_vec(members))?;
        }
        if let Some(runs) = &self.planner_runs {
            replace(serde_json::to_vec(&tree.planner_runs), serde_json::to_vec(runs))?;
        }
        Ok((removed, added))
    }

    pub(super) fn store(self, model: &mut Projection) {
        if let Some(projects) = self.projects {
            model.set_projects(projects);
        }
        if let Some(ideas) = self.ideas {
            model.set_ideas(ideas);
        }
        if let Some(items) = self.attention_items {
            model.set_attention_items(items);
        }
        if let Some((groups, members)) = self.attentions {
            model.set_attentions(groups, members);
        }
        if let Some(runs) = self.planner_runs {
            model.set_planner_runs(runs);
        }
    }
}
