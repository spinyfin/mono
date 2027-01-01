//! Validation helpers for plans produced by the planner or design workers.
//!
//! This crate sits between inference and materialization. Every check is
//! **no-op-safe**: nothing is read from or written to the database. Callers
//! map validation failures to their own outcome and attention handling.

pub mod breakdown;
pub mod footprint;
pub mod plan_projection;
pub mod project_plan;

pub use project_plan::{
    ProjectPlanValidationOptions, validate_project_plan, validate_project_plan_with_max_tasks,
    validate_project_plan_with_options,
};

/// Default hard cap on the number of implementation entries in one project
/// plan. Shared by the planner (LLM path) and the worker-submitted project
/// plan contract so the two cannot drift.
pub const DEFAULT_MAX_TASKS: usize = 30;

use std::collections::{HashMap, HashSet};

use boss_protocol::ProposedEdge;

// ---------------------------------------------------------------------------
// Cycle detection (in-memory, handle graph)
// ---------------------------------------------------------------------------

/// Returns `Some(cycle_path)` if the directed graph defined by `edges` over
/// `handles` contains at least one cycle; otherwise returns `None`.
///
/// Edge direction: `dependent → prerequisite` (dependent depends on
/// prerequisite). A cycle exists when following this direction from some
/// handle eventually leads back to itself.
///
/// The returned `cycle_path` is a sequence of handle names where each entry
/// is a prerequisite of the next; the last entry matches an earlier entry,
/// making the cycle explicit (e.g. `["A", "B", "C", "A"]`).
///
/// Uses iterative DFS with three-colour marking (white → gray → black) to
/// avoid call-stack depth limits on large proposals.
fn detect_cycle<'a>(handles: &HashSet<&'a str>, edges: &'a [ProposedEdge]) -> Option<Vec<String>> {
    // Adjacency list: dependent → list of prerequisites it depends on.
    let mut adj: HashMap<&str, Vec<&str>> = HashMap::with_capacity(handles.len());
    for &h in handles {
        adj.entry(h).or_default();
    }
    for edge in edges {
        adj.entry(edge.dependent.as_str())
            .or_default()
            .push(edge.prerequisite.as_str());
    }

    // Three-colour DFS state.
    const WHITE: u8 = 0; // not yet visited
    const GRAY: u8 = 1; // on the current DFS path
    const BLACK: u8 = 2; // fully explored, no cycle through here

    let mut color: HashMap<&str, u8> = handles.iter().map(|&h| (h, WHITE)).collect();
    // `path` mirrors the DFS stack: the sequence of handles on the current
    // path from the DFS root to the node being explored.
    let mut path: Vec<String> = Vec::new();

    for &start in handles {
        if color[start] != WHITE {
            continue;
        }

        // Push the start node and begin iterative DFS.
        color.insert(start, GRAY);
        path.push(start.to_owned());
        // Stack frames: (handle, next-neighbor-index-to-examine).
        let mut stack: Vec<(&str, usize)> = vec![(start, 0)];

        while let Some(frame) = stack.last_mut() {
            let node = frame.0;
            let prereqs: &[&str] = adj.get(node).map(|v| v.as_slice()).unwrap_or(&[]);

            if frame.1 < prereqs.len() {
                let next = prereqs[frame.1];
                frame.1 += 1;

                match color.get(next).copied().unwrap_or(WHITE) {
                    GRAY => {
                        // Back edge — cycle detected.
                        // Find where `next` appears in the current path.
                        let pos = path.iter().position(|s| s.as_str() == next).unwrap_or(0);
                        let mut cycle = path[pos..].to_vec();
                        cycle.push(next.to_owned()); // close the loop
                        return Some(cycle);
                    }
                    WHITE => {
                        color.insert(next, GRAY);
                        path.push(next.to_owned());
                        stack.push((next, 0));
                    }
                    _ => {} // BLACK: already fully explored, no cycle through here
                }
            } else {
                // All neighbors explored for `node`; mark done and retreat.
                color.insert(node, BLACK);
                path.pop();
                stack.pop();
            }
        }
    }

    None
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn handles<'a>(names: &[&'a str]) -> HashSet<&'a str> {
        names.iter().copied().collect()
    }

    fn edge(dep: &str, pre: &str) -> ProposedEdge {
        ProposedEdge {
            dependent: dep.to_owned(),
            prerequisite: pre.to_owned(),
        }
    }

    fn assert_closed_cycle(cycle: &[String]) {
        assert!(cycle.len() >= 2);
        let last = cycle.last().unwrap();
        assert!(cycle[..cycle.len() - 1].contains(last));
    }

    #[test]
    fn cycle_simple_two_node() {
        // A depends on B, B depends on A.
        let nodes = handles(&["a", "b"]);
        let edges = vec![edge("a", "b"), edge("b", "a")];
        let cycle = detect_cycle(&nodes, &edges).expect("two-node ring must contain a cycle");
        assert_closed_cycle(&cycle);
    }

    #[test]
    fn cycle_three_node_ring() {
        // A → B → C → A (each depends on the next).
        let nodes = handles(&["a", "b", "c"]);
        let edges = vec![edge("a", "b"), edge("b", "c"), edge("c", "a")];
        let cycle = detect_cycle(&nodes, &edges).expect("three-node ring must contain a cycle");
        assert_closed_cycle(&cycle);
    }

    #[test]
    fn cycle_self_loop() {
        // A depends on itself.
        let nodes = handles(&["a"]);
        let edges = vec![edge("a", "a")];
        let cycle = detect_cycle(&nodes, &edges).expect("self-loop must contain a cycle");
        assert_closed_cycle(&cycle);
    }

    #[test]
    fn valid_dag_single_task_no_edges() {
        let nodes = handles(&["schema"]);
        assert!(detect_cycle(&nodes, &[]).is_none());
    }

    #[test]
    fn valid_dag_linear_chain() {
        // schema → engine → integration (schema is prerequisite of engine,
        // engine is prerequisite of integration).
        let nodes = handles(&["schema", "engine", "integration"]);
        let edges = vec![edge("engine", "schema"), edge("integration", "engine")];
        assert!(detect_cycle(&nodes, &edges).is_none());
    }

    #[test]
    fn valid_dag_fan_out() {
        // schema is prerequisite for both engine and cli; engine and cli
        // are independent (no edge between them).
        let nodes = handles(&["schema", "engine", "cli"]);
        let edges = vec![edge("engine", "schema"), edge("cli", "schema")];
        assert!(detect_cycle(&nodes, &edges).is_none());
    }
}
