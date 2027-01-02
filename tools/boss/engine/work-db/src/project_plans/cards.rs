//! Owner decision cards for stored project plans.

use boss_protocol::{
    DEFAULT_MAX_PROJECT_PLAN_REVIEW_ROUNDS, OperatorAnswerType, OperatorQuestion, ProjectPlan,
    ProjectPlanEditorialReview, ProjectPlanMergeDisclosures, ProjectPlanRecord, ProjectPlanReviewVerdict,
};

/// A card to raise, together with the text the card contract is checked against.
#[derive(Clone)]
pub(super) struct PlanOwnerCard {
    pub(super) question: OperatorQuestion,
    /// `question` without the quoted reviewer and plan text. The contract
    /// refuses internal ids and hand-off wording, which a finding may quote and
    /// which must still reach the owner verbatim.
    contract_frame: Option<OperatorQuestion>,
}

impl PlanOwnerCard {
    pub(super) fn validate(&self) -> Result<(), String> {
        boss_protocol::validate_gatekeeper_card(self.contract_frame.as_ref().unwrap_or(&self.question))
    }

    pub(super) fn with_contract_frame(question: OperatorQuestion, contract_frame: OperatorQuestion) -> Self {
        Self {
            question,
            contract_frame: Some(contract_frame),
        }
    }
}

impl PlanOwnerCard {
    /// A card that quotes stored text the contract does not govern: `frame`
    /// is what gets checked, `question` is what the owner reads.
    pub(super) fn framed(question: OperatorQuestion, frame: OperatorQuestion) -> Self {
        Self {
            question,
            contract_frame: Some(frame),
        }
    }
}

impl From<OperatorQuestion> for PlanOwnerCard {
    fn from(question: OperatorQuestion) -> Self {
        Self {
            question,
            contract_frame: None,
        }
    }
}

fn yes_no(text: String, explanation: String) -> OperatorQuestion {
    OperatorQuestion {
        text,
        explanation,
        answer_type: OperatorAnswerType::YesNo,
    }
}

fn sanitize_card_text(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn clean_design_name(design_name: &str) -> String {
    let clean_name = sanitize_card_text(design_name);
    if clean_name.is_empty() {
        "this design".to_owned()
    } else {
        clean_name
    }
}

/// Human-readable bullet list of owner-assigned human steps, or empty when
/// the plan has none.
fn format_human_steps(plan: &ProjectPlan) -> String {
    let items: Vec<String> = plan
        .entries
        .iter()
        .filter(|entry| !entry.deferred)
        .filter_map(|entry| {
            let step = entry.human_step.as_ref()?;
            Some(format!(
                "- [Owner action — human task] {}: {}",
                sanitize_card_text(&entry.title),
                sanitize_card_text(&step.action),
            ))
        })
        .collect();
    if items.is_empty() {
        String::new()
    } else {
        format!(
            "\n\nOwner actions (human tasks — no worker will be started; remove any you do not want before approving):\n{}",
            items.join("\n")
        )
    }
}

fn format_plan_task_list(task_titles: &[&str], human_step_titles: &[&str]) -> String {
    task_titles
        .iter()
        .map(|title| {
            if human_step_titles.contains(title) {
                format!("- [Owner action — human task] {}", sanitize_card_text(title))
            } else {
                format!("- {}", sanitize_card_text(title))
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn build_merged_design_plan_question(design_name: &str, plan: Option<&ProjectPlan>) -> PlanOwnerCard {
    let human_steps = plan.map(format_human_steps).unwrap_or_default();
    let render = |name: &str, steps: &str| {
        let clean_name = clean_design_name(name);
        let mut text = format!("Approve the implementation plan for {clean_name} now that the design PR has merged?");
        if text.chars().count() > 500 {
            text = "Approve the submitted implementation plan now that the design PR has merged?".to_owned();
        }
        let explanation = format!(
            "Context:\n\
             The design PR for {clean_name} merged while its submitted implementation plan was still unapproved by editorial review. No design worker remains to revise it.{steps}\n\
             Yes:\n\
             Approve the stored plan as-is so the engine can materialise the implementation tasks from the merged design.\n\
             No:\n\
             Leave the merged design complete with the plan unapproved; no implementation tasks will be materialised from it.\n\
             Recommendation:\n\
             I recommend Yes when the stored plan is acceptable, because the design PR has already merged."
        );
        yes_no(text, explanation)
    };
    if human_steps.is_empty() {
        render(design_name, "").into()
    } else {
        PlanOwnerCard {
            question: render(design_name, &human_steps),
            contract_frame: Some(render("this design", "")),
        }
    }
}

pub(super) fn build_recovered_escalation_question(design_name: &str, plan: Option<&ProjectPlan>) -> PlanOwnerCard {
    let human_steps = plan.map(format_human_steps).unwrap_or_default();
    let render = |name: &str, steps: &str| {
        let clean_name = clean_design_name(name);
        let mut text =
            format!("Approve the implementation plan for {clean_name}? The previous owner decision is no longer open.");
        if text.chars().count() > 500 {
            text =
                "Approve the submitted implementation plan? The previous owner decision is no longer open.".to_owned();
        }
        let explanation = format!(
            "Context:\n\
             The owner decision card for the implementation plan of {clean_name} was withdrawn without an answer, so the plan is still waiting for that decision.{steps}\n\
             Yes:\n\
             Approve the stored plan as-is so the engine can materialise the implementation tasks.\n\
             No:\n\
             Return the stored plan for revision. A design worker is re-dispatched when one is not already running.\n\
             Recommendation:\n\
             I recommend Yes when the stored plan is acceptable."
        );
        yes_no(text, explanation)
    };
    if human_steps.is_empty() {
        render(design_name, "").into()
    } else {
        PlanOwnerCard {
            question: render(design_name, &human_steps),
            contract_frame: Some(render("this design", "")),
        }
    }
}

pub(super) fn build_stalled_review_question(
    design_name: &str,
    attempts: i64,
    design_is_closed: bool,
) -> OperatorQuestion {
    let clean_name = clean_design_name(design_name);
    let mut text =
        format!("Approve the implementation plan for {clean_name} after repeated editorial review timeouts?");
    if text.chars().count() > 500 {
        text = "Approve the submitted implementation plan after repeated editorial review timeouts?".to_owned();
    }
    let no_outcome = if design_is_closed {
        "Leave the merged design complete with the plan unapproved; no implementation tasks will be materialised from it."
    } else {
        "Return the stored plan for revision. A design worker is re-dispatched when one is not already running."
    };
    let explanation = format!(
        "Context:\n\
         The background coordinator could not finish editorial review of the implementation plan for {clean_name} after {attempts} attempts. Automatic retries have stopped.\n\
         Yes:\n\
         Approve the stored plan as-is so the design can finish and materialise those tasks deterministically.\n\
         No:\n\
         {no_outcome}\n\
         Recommendation:\n\
         I recommend No unless the stored plan is acceptable as written."
    );
    yes_no(text, explanation)
}

/// Whether the stored review stopped because findings remained at the round
/// limit, as opposed to an explicit escalation or a review that never finished.
pub(super) fn stopped_at_round_limit(review: &ProjectPlanEditorialReview) -> bool {
    review.verdict == Some(ProjectPlanReviewVerdict::RequestChanges)
        && review.round >= DEFAULT_MAX_PROJECT_PLAN_REVIEW_ROUNDS
        && !review.findings.is_empty()
}

/// What the round-limit card says: every open finding, and what each answer does.
#[derive(bon::Builder)]
pub(super) struct RoundLimit<'a> {
    design_name: &'a str,
    round: u32,
    max_rounds: u32,
    findings: &'a [String],
    summary: &'a str,
    /// Titles of the plan entries that approval turns into tasks.
    task_titles: Vec<&'a str>,
    /// Titles of entries in `task_titles` that are owner-assigned human steps.
    #[builder(default)]
    human_step_titles: Vec<&'a str>,
    design_is_closed: bool,
}

impl<'a> RoundLimit<'a> {
    /// The card for a stored plan that [`stopped_at_round_limit`].
    pub(super) fn from_stored(design_name: &'a str, stored: &'a ProjectPlanRecord, design_is_closed: bool) -> Self {
        Self::builder()
            .design_name(design_name)
            .round(stored.review.round)
            .max_rounds(DEFAULT_MAX_PROJECT_PLAN_REVIEW_ROUNDS)
            .findings(&stored.review.findings)
            .summary(stored.review.summary.as_deref().unwrap_or_default())
            .task_titles(stored.plan.entries.iter().map(|entry| entry.title.as_str()).collect())
            .human_step_titles(
                stored
                    .plan
                    .entries
                    .iter()
                    .filter(|entry| !entry.deferred && entry.human_step.is_some())
                    .map(|entry| entry.title.as_str())
                    .collect(),
            )
            .design_is_closed(design_is_closed)
            .build()
    }

    pub(super) fn card(&self) -> PlanOwnerCard {
        let findings = numbered(self.findings);
        let tasks = format_plan_task_list(&self.task_titles, &self.human_step_titles);
        PlanOwnerCard {
            question: self.render(
                &clean_design_name(self.design_name),
                &findings,
                &tasks,
                self.summary.trim(),
            ),
            contract_frame: Some(self.render("this design", "(findings)", "(tasks)", "(summary)")),
        }
    }

    fn render(&self, design_name: &str, findings: &str, tasks: &str, summary: &str) -> OperatorQuestion {
        let count = self.findings.len();
        let noun = if count == 1 { "finding" } else { "findings" };
        let task_count = self.task_titles.len();
        let task_noun = if task_count == 1 { "task" } else { "tasks" };
        let no_label = if self.design_is_closed {
            "leave it unapproved"
        } else {
            "send back"
        };
        let text = format!(
            "Plan review reached its round limit with {count} open {noun}. Approve as-is (Yes), or {no_label} (No)?"
        );
        let (when, no_outcome) = if self.design_is_closed {
            (
                "now, because the design PR has already merged",
                "Creates no implementation tasks. The design stays finished with its plan unapproved, the open \
                 findings are added to its description, and this decision is not raised again.",
            )
        } else {
            (
                "once the design PR merges",
                "Creates no tasks. The open findings are added to the design task, the review round count starts \
                 again at zero, and a design worker (the one still running, or a new one) must revise the plan \
                 and submit it for a new review.",
            )
        };
        let explanation = format!(
            "Context:\n\
             The implementation plan for {design_name} has been reviewed {round} of {max_rounds} times. Still open:\n\
             \n\
             {findings}\n\
             Yes:\n\
             Approves the stored plan as written. Every open finding stays unfixed and no further revision is \
             requested. {task_count} implementation {task_noun} will be created {when}:\n\
             \n\
             {tasks}\n\
             No:\n\
             {no_outcome}\n\
             Recommendation:\n\
             I recommend No unless you have read every open finding and accept the plan with it unfixed.\n\
             Details:\n\
             Latest review summary: {summary}",
            round = self.round,
            max_rounds = self.max_rounds,
        );
        yes_no(text, explanation)
    }
}

/// Owner decision card for a plan carrying structured size and/or verbatim
/// `## Scope vs. the ask` disclosures when Merge signoff cannot be used
/// (closed/unsigned external merge, or `project_plan_merge_approval` turned off).
pub(super) struct DisclosuresCard<'a> {
    design_name: &'a str,
    disclosures: &'a ProjectPlanMergeDisclosures,
    task_titles: Vec<&'a str>,
    human_step_titles: Vec<&'a str>,
    design_is_closed: bool,
}

impl<'a> DisclosuresCard<'a> {
    pub(super) fn from_stored(
        design_name: &'a str,
        stored: &'a ProjectPlanRecord,
        disclosures: &'a ProjectPlanMergeDisclosures,
        design_is_closed: bool,
    ) -> Self {
        Self {
            design_name,
            disclosures,
            task_titles: stored.plan.entries.iter().map(|e| e.title.as_str()).collect(),
            human_step_titles: stored
                .plan
                .entries
                .iter()
                .filter(|e| !e.deferred && e.human_step.is_some())
                .map(|e| e.title.as_str())
                .collect(),
            design_is_closed,
        }
    }

    pub(super) fn card(&self) -> PlanOwnerCard {
        let size_line = super::merge_signoff::format_size_summary(self.disclosures);
        let scope_block = if self.disclosures.scope_decisions.is_empty() {
            "None.".to_owned()
        } else {
            numbered(&self.disclosures.scope_decisions)
        };
        let tasks = format_plan_task_list(&self.task_titles, &self.human_step_titles);
        let size_note = self.disclosures.size_note.as_deref().unwrap_or_default().trim();
        PlanOwnerCard {
            question: self.render(
                &clean_design_name(self.design_name),
                &size_line,
                size_note,
                &scope_block,
                &tasks,
            ),
            contract_frame: Some(self.render("this design", "(plan size)", "", "(scope decisions)", "(tasks)")),
        }
    }

    fn render(
        &self,
        design_name: &str,
        size_line: &str,
        size_note: &str,
        scope_block: &str,
        tasks: &str,
    ) -> OperatorQuestion {
        let clean = clean_design_name(design_name);
        let mut text = if self.design_is_closed {
            format!(
                "Approve the implementation plan size and scope disclosures for {clean} now that the design PR has merged?"
            )
        } else {
            format!("Approve the implementation plan size and scope disclosures for {clean}?")
        };
        if text.chars().count() > 500 {
            text = if self.design_is_closed {
                "Approve the implementation plan size and scope disclosures now that the design PR has merged?"
                    .to_owned()
            } else {
                "Approve the implementation plan size and scope disclosures?".to_owned()
            };
        }
        let why = if self.design_is_closed {
            format!(
                "The design PR for {clean} merged without recorded Merge approval in Boss for its plan disclosures. No tasks are created unless you approve them here."
            )
        } else {
            format!(
                "Editorial review cleared the implementation plan for {clean}, with plan size and/or scope disclosures requiring owner signoff before task creation."
            )
        };
        let note_line = if size_note.is_empty() {
            String::new()
        } else {
            format!("\nSize note: {}", sanitize_card_text(size_note))
        };
        let (when, no_outcome) = if self.design_is_closed {
            (
                "now, because the design PR has already merged",
                "Creates no implementation tasks and leaves the merged design complete with its plan unapproved.",
            )
        } else {
            (
                "once the design PR merges",
                "Returns the stored plan to a design worker for revision with a reset review round count.",
            )
        };
        let task_count = self.task_titles.len();
        let task_noun = if task_count == 1 { "task" } else { "tasks" };
        let explanation = format!(
            "Context:\n\
             {why}\n\
             Plan size: {size_line}{note_line}\n\
             Scope decisions:\n\
             {scope_block}\n\
             Yes:\n\
             Approves the stored plan at this size and scope. {task_count} implementation {task_noun} will be created {when}:\n\
             \n\
             {tasks}\n\
             No:\n\
             {no_outcome}\n\
             Recommendation:\n\
             I recommend Yes only if you accept the plan footprint and every scope decision above."
        );
        yes_no(text, explanation)
    }
}

/// Findings as a numbered Markdown list, each one's text intact.
fn numbered(findings: &[String]) -> String {
    findings
        .iter()
        .enumerate()
        .map(|(index, finding)| {
            let mut lines = finding.trim().lines();
            let mut item = format!("{}. {}", index + 1, lines.next().unwrap_or_default());
            for line in lines {
                // A line reading like a card section heading would split the
                // card there; quoting it keeps the words and the structure.
                let quote = if matches!(
                    line.trim(),
                    "Context:" | "Yes:" | "No:" | "Recommendation:" | "Details:"
                ) {
                    "> "
                } else {
                    ""
                };
                item.push_str(&format!("\n   {quote}{line}"));
            }
            item
        })
        .collect::<Vec<_>>()
        .join("\n")
}
