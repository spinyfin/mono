//! Compact project context shared by guides and implementation briefs.

use std::{collections::BTreeMap, fmt::Write as _};

use crate::{Project, Relation};

/// Render all declared neighbours and an exact status census of the rest.
/// The caller supplies the complete project population, before any control cap.
pub fn render_slim_project(project: &Project) -> String {
    let mut out = String::from("#### Containing project\n\n");
    for (label, value) in [("Project", &project.name), ("Goal", &project.goal)] {
        if !value.trim().is_empty() {
            let _ = writeln!(out, "- {label}: {}", super::context::one_line(value));
        }
    }
    if !project.description.trim().is_empty() {
        out.push_str("- Summary:\n\n");
        out.push_str(&super::context::quote_description(Some(&project.description)));
        out.push('\n');
    }
    if let Some(reference) = &project.design_doc
        && !reference.trim().is_empty()
    {
        let _ = writeln!(out, "- Design document: {reference}");
    }
    let mut counts = BTreeMap::<&str, usize>::new();
    for work in &project.related_work {
        if work.relation == Relation::Related {
            *counts.entry(&work.status).or_default() += 1;
        } else {
            let _ = writeln!(
                out,
                "- {} ({}) — {}",
                super::context::one_line(&work.name),
                work.status,
                work.relation.label()
            );
        }
    }
    let count: usize = counts.values().sum();
    let breakdown = counts
        .iter()
        .map(|(status, count)| format!("{count} {status}"))
        .collect::<Vec<_>>()
        .join(", ");
    let _ = writeln!(
        out,
        "- {count} other items in this project{}. To list them: `\"$BOSS_BIN\" project show {}`.\n",
        if count == 0 {
            String::new()
        } else {
            format!(" ({breakdown})")
        },
        project.id
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{GuideContext, RelatedWork, RootTask, render_guide_context};

    fn project() -> Project {
        Project::builder()
            .id("proj_example")
            .name("Transport")
            .goal("Reliable requests")
            .description("")
            .related_work(
                (0..45)
                    .map(|i| {
                        RelatedWork::builder()
                            .name(format!("Sibling {i}"))
                            .status("done")
                            .relation(Relation::Related)
                            .build()
                    })
                    .collect(),
            )
            .build()
    }

    #[test]
    fn large_project_collapses_to_an_exact_census() {
        let rendered = render_slim_project(&project());
        assert_eq!(
            rendered,
            "#### Containing project\n\n- Project: Transport\n- Goal: Reliable requests\n- 45 other items in this project (45 done). To list them: `\"$BOSS_BIN\" project show proj_example`.\n\n"
        );
        assert!(!rendered.contains("Summary"));
        assert!(!rendered.contains("none recorded"));
    }

    #[test]
    fn dependencies_survive_and_other_statuses_are_counted() {
        let mut project = project();
        project.design_doc = Some("`docs/transport.md` on `main`".into());
        project.related_work[0].relation = Relation::BuildsOn;
        project.related_work[1].relation = Relation::Enables;
        project.related_work[1].status = "todo".into();
        project.related_work[2].status = "doing".into();
        let rendered = render_slim_project(&project);
        assert!(rendered.contains("Sibling 0 (done) — builds on (earlier piece)"));
        assert!(rendered.contains("Sibling 1 (todo) — enabled by this change (later piece)"));
        assert!(rendered.contains("43 other items in this project (1 doing, 42 done)"));
        assert!(rendered.contains("- Design document: `docs/transport.md` on `main`"));
        assert!(!rendered.contains("Sibling 2"));
    }

    #[test]
    fn control_project_block_is_byte_for_byte_unchanged() {
        let mut project = project();
        project.related_work.truncate(1);
        let context = GuideContext::builder()
            .root(RootTask::builder().name("Change").build())
            .project(project)
            .build();
        let control = render_guide_context(&context);
        assert_eq!(
            control.split_once("#### Containing project").unwrap().1,
            "\n\n- Project: Transport\n- Goal: Reliable requests\n- Summary:\n\n> (no description recorded)\n\n- Design document: none recorded for this project.\n- Other project work (status in parentheses):\n  - Sibling 0 (done) — related piece, no declared dependency\n\n"
        );
        let mut treatment = context.clone();
        treatment.slim_project = true;
        assert!(!render_guide_context(&treatment).contains("(no description recorded)"));
    }
}
