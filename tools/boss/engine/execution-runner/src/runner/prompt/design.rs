//! Design-family directive builders: the `kind = 'design'` and
//! `kind = 'design_postmortem'` prompt fragments, and the shared building
//! blocks they compose (markdown structure guidance, the canonical design
//! doc path line, and the attentions question-manifest instruction). Split
//! out of `runner/prompt.rs` to keep that file under the repo's `file/size`
//! check — see the module's call sites in `compose_execution_prompt`.

use crate::work::Project;
use boss_shell_quote::shell_quote;

const VISUAL_PROTOTYPE_RULE: &str = include_str!(env!("VISUAL_PROTOTYPE_RULE"));

fn visual_prototype_block() -> String {
    let rule = VISUAL_PROTOTYPE_RULE
        .strip_suffix('\n')
        .unwrap_or(VISUAL_PROTOTYPE_RULE);
    format!(
        "- **Visual projects — prototype first.** When a visual project has no prototype yet, recommend the prototype as the first entry of the plan (`### ...` with no dependencies, before feature-build entries). When a prototype already exists, read its \"Settled by the owner's feedback\" list and follow it in the design.\n\n  {}\n",
        rule.replace('\n', "\n  ")
    )
}

/// Markdown structure guidance shared by design and investigation docs.
/// Generated docs frequently render their intro as a single wall-of-text
/// paragraph: workers write metadata and framing as consecutive
/// single-newline lines, and a single newline is a soft wrap in Markdown —
/// it folds into one paragraph on render even though the source looks fine
/// line-by-line in an editor. Stated explicitly here because it looks
/// correct in the editor, so workers never self-correct without being told.
pub(super) fn doc_structure_conventions_block() -> String {
    let mut out = String::new();
    out.push_str("- **Markdown structure — avoid wall-of-text rendering.** A single newline is a soft wrap in Markdown: consecutive non-blank lines collapse into one paragraph when rendered, even though they look like separate lines in an editor.\n");
    out.push_str("  - put metadata (Date, Task/provenance, related tasks) in a bullet list or table immediately after the H1 — never as consecutive prose lines.\n");
    out.push_str("  - put a blank line between every logical block (metadata, framing, method, each finding, the verdict). Single newlines between blocks will smoosh them together.\n");
    out.push_str("  - give the verdict/TL;DR its own short section or paragraph — never embed it mid-paragraph.\n");
    out.push_str("  - keep the first paragraph after the title to 2-3 sentences; move framing and method detail into later sections.\n");
    out.push_str("- **Diagrams are optional.** When a diagram helps explain architecture, data flow, a sequence, or a state machine, use a fenced ```mermaid block rather than ASCII art or images. Keep diagrams small and labelled; they render in the app's markdown viewer and on GitHub.\n");
    out
}

/// Design-discipline guidance distilled into lessons general enough to apply
/// to any project. Shared by both design-family directives: an
/// undocumented decision, an invariant pitched at the wrong level, or an
/// unfalsifiable rejection costs the same whether the doc is being
/// authored fresh or reconciled against what shipped.
pub(super) fn design_discipline_block() -> String {
    let mut out = String::new();
    out.push_str("- **Design discipline:**\n");
    out.push_str("  - **Open with the motivation for the feature.** Write a plain-language opening paragraph in this order: who has the problem today, what this design proposes, and what users get when it is fully implemented. Put technical requirements and constraints after that motivation paragraph, not in place of it. Discuss alternatives and tradeoffs in the relevant sections.\n");
    out.push_str("    Example (adapt to the product and feature): \"Users currently have to either switch to GitHub's UI or use the built-in diff viewer (which is primitive) to view changes. This design proposes a richer diff experience built natively into the app as a standalone reusable component. When fully implemented, users will have a seamless and visually attractive experience viewing changes within the app.\"\n");
    out.push_str("  - **Silence is not neutral.** If you can't find a recorded reason for an existing decision, don't assume a reason once existed and was lost — the stronger and more common reading is that the decision was never made at all. Treat that as a finding, not something to paper over.\n");
    out.push_str("  - **State invariants at the level of the property that is load-bearing, not the container that usually carries it.** If an implementation could satisfy the letter of a constraint while breaking everything downstream of it, the constraint is written at the wrong level. When you record two things as equivalent, name the dimension the equivalence holds on — an equivalence noted on one dimension gets read as holding on all of them.\n");
    out.push_str("  - **Every rejection must be checkable, and must survive contact with existing practice.** A pejorative label is not an argument. If you reject an approach that this project (or a comparable one) already relies on, name that precedent and say why the reasoning doesn't apply to it — a rejection that would also disqualify an established approach isn't a rejection. Also check that each requirement used to reject an alternative is a real requirement, not an artifact of the option you'd already picked.\n");
    out.push_str("  - **Decide whether a study is choosing between options or validating one, and say so before you run it.** A study that can only return \"the chosen approach works\" or \"it's broken\" will never surface that a different approach is better, however carefully it's run. Evidence gathered to verify a claim can't later stand in for a comparison it was never asked to make, and a hedge like \"fine, if that option were chosen\" is marking an unmade decision — escalate the decision instead of filing the hedge as a result.\n");
    out.push_str("  - **A gate at the end of a phase has no authority over the phase it belongs to** — it can only block what comes after. And a hand-built reproduction of a real system is structurally unable to find integration bugs, because it's built from the same beliefs that produced the code; only the genuine end-to-end path finds those.\n");
    out.push_str("  - **Don't let documents or tests harden drift into fact.** When a premise changes, make the change and everything downstream of it visible in the same diff — quietly folding an amendment in before anyone sees the contradiction just hides it. A test that pins a since-superseded requirement turns drift into a defended invariant, so sweep the tests that pin a premise in the same change that changes the premise. Separate a doc's durable reasoning from its perishable status/gaps/tasks so the latter can be refreshed without disturbing the former.\n");
    out
}

/// Render `products.design_guidance` (per-product, design-directive-only
/// prompt text — see [`crate::work::Product::design_guidance`]), wrapped in
/// visible `[product-design-guidance]…[/product-design-guidance]` markers so
/// a human reading a transcript can see exactly what the engine injected —
/// mirrors the `[product-preamble]` convention `worker_spawn.rs` uses for
/// `dispatch_preamble`. `None` / empty → no block, today's behaviour. Shared
/// by [`compose_design_directive`] and [`compose_design_postmortem_directive`]
/// so the guidance text is rendered from exactly one place.
fn design_guidance_block(design_guidance: Option<&str>) -> String {
    let Some(guidance) = design_guidance.filter(|s| !s.is_empty()) else {
        return String::new();
    };
    format!("[product-design-guidance]\n{guidance}\n[/product-design-guidance]\n\n")
}
/// Directive block for the synthetic `kind = 'design'` task that the
/// engine auto-creates with every project. Without this block the
/// `project_design` worker only sees the generic "draft or update a
/// repo-backed design artifact" line and frequently starts
/// implementing — observed against worker O'Brien
/// (exec_18aebf0caa1187e8_b). State up front that the deliverable is
/// a markdown design doc (not code), name the canonical path, and
/// list the section shape the reader expects so the worker doesn't
/// invent its own.
///
/// The breakdown block's split rules used to be one-directional: they named
/// a concrete penalty for under-splitting (an oversize entry the *planner*
/// would re-prompt to force-split — a behaviour since retired because it
/// re-expanded design-reviewed entries) and no cost at all for over-splitting,
/// so a worker unsure about a boundary was correctly reading "split" as the
/// safe move. Counting entries in the merged design docs under `docs/designs/`
/// showed where that lands: 31, 24, 24, 20, 14, 12, 9, 9, 8, 5, 4, 3 — a median
/// near 10 but four of twelve at 20 or more, a tail as heavy as the
/// materialised `project_task` counts, so the over-production originates in
/// the breakdown step rather than in later accretion. The large ones blow up
/// because the rules compound: a design spanning several subsystems, each
/// with a multi-phase shape and a validation sweep, hits several split rules
/// at once and multiplies instead of adding. Hence the calibration added
/// below — a named cost for over-splitting, a named ban on inventing entries
/// to pad a band, anchor bands that include a one-entry outcome, an explicit
/// "the rules add, they do not multiply", and a required `Breakdown size:`
/// line that makes the author defend N from the change (not from a band).
/// The planner now trusts the breakdown one-for-one (entry count in, row
/// count out); design-time honesty is the only control. No cap: a design that
/// genuinely needs twenty entries may still propose twenty.
pub(super) fn compose_design_directive(
    parent_project: Option<&Project>,
    design_guidance: Option<&str>,
    project_plan_unrequested_scope_review: bool,
    design_question_cards: bool,
    open_design_questions: &[boss_protocol::DesignQuestionProposalPayload],
) -> String {
    let mut out = String::new();
    out.push_str(&design_guidance_block(design_guidance));
    out.push_str("Expected outcome for this run:\n");
    out.push_str("- the deliverable is a **design document**, not an implementation. Do not edit code, do not start prototyping, do not open partial implementation PRs.\n");
    out.push_str("- the PR for this run contains **only the design doc** (one new or updated markdown file). If you find yourself touching `.rs`, `.ts`, `.swift`, build files, or anything else, stop — you are out of scope.\n");
    if let Some(path_line) = canonical_design_doc_path_line(parent_project) {
        out.push_str(&path_line);
    }
    out.push_str(&doc_structure_conventions_block());
    out.push_str("- the design must cover, at minimum, these sections (use these as headings unless the parent project's description specifies a different shape):\n");
    if project_plan_unrequested_scope_review {
        out.push_str(SCOPE_VS_ASK_SECTION_REQUIREMENT_WITH_UNREQUESTED_CHECK);
    } else {
        out.push_str(SCOPE_VS_ASK_SECTION_REQUIREMENT);
    }
    out.push_str("  - **Goals** — what this project is trying to achieve, pulled from the parent project's goal/description above.\n");
    out.push_str("  - **Non-goals** — what is explicitly out of scope so reviewers don't have to guess.\n");
    out.push_str("  - **Alternatives considered** — at least two distinct approaches and why they were not chosen.\n");
    out.push_str("  - **Chosen approach** — the design itself, with enough detail that a follow-up implementation task can be filed against it.\n");
    out.push_str("  - **Risks / open questions** — anything the author wants a human reviewer to land on before implementation starts.\n");
    out.push_str("  - **Proposed implementation task breakdown** — this section is **required** and must be the final section of the doc. It is the machine-findable handoff to scheduling (see below).\n");
    out.push_str(&project_plan_submission_block());
    out.push_str(&visual_prototype_block());
    out.push_str(&design_discipline_block());
    out.push_str("- the **Proposed implementation task breakdown** section must:\n");
    out.push_str("  - use exactly that heading (`## Proposed implementation task breakdown`) so a downstream parser can locate it reliably.\n");
    out.push_str("  - **each entry must open with `### <task name>`** — a `###` ATX heading, one per entry, in dependency order. This is the entry boundary a downstream parser keys off of and the only shape guaranteed to be recognised; other shapes (numbered items, bold-prefixed numbers, bold bullets) are best-effort fallbacks only, and an unparseable breakdown is rejected before task creation. Put the task name text directly after `### ` (no bold wrapping needed — the heading itself is the boundary).\n");
    out.push_str("  - list PR-sized tasks in dependency order, where each entry contains:\n");
    out.push_str("    - a short **task name** (one line).\n");
    out.push_str("    - a one-paragraph **scope** description and a **Major deliverables:** field followed by a numbered list (`1. ...`, `2. ...`) that review can check against the PR.\n");
    out.push_str("    - a **Likely changed files:** field followed by one bullet per explicit repository-relative path (including new files), or a path glob with an approximate count for repeated mechanical edits, e.g. `src/handlers/*.rs` (~8 files). Inspect the codebase to ground this list.\n");
    out.push_str("    - an **Estimated size: ~N files / ~M changed lines** line, counting implementation, tests, build files, and docs. Example: `Estimated size: ~8 files / ~600 changed lines`. All three footprint fields are required on every entry, including deferred entries; missing or over-limit fields send the doc back before any tasks are created.\n");
    out.push_str(concat!("    - when an entry deletes whole generated lockfiles (basename `package-lock.json`, `pnpm-lock.yaml`, `yarn.lock`, `Cargo.lock`, `MODULE.bazel.lock`, `go.sum`, `poetry.lock`, `uv.lock`, or `Gemfile.lock`), do not inflate or hide the estimate: list each lockfile under **Likely changed files:** marked `(delete)`, leave its lines out of the `~M changed lines` figure, and add an optional **Generated deletions: ~K lines (<path>, <path>)** line next to the estimate, e.g. `Generated deletions: ~7851 lines (package-lock.json, frontend/package-lock.json)`. The planner then excludes K from the 1,500-line limit, but these files still count toward the ", boss_protocol::pr_file_target!(), "-file limit. Every listed path must be marked `(delete)` and have an allowed lockfile basename, or the entry is rejected; modifying a lockfile never qualifies.\n"));
    out.push_str("    - an **effort hint**: one of `trivial | small | medium | large`.\n");
    out.push_str("    - **explicit dependencies** — which other entries in this list gate this one (use the task names; \"none\" if it can start immediately).\n");
    out.push_str("    - a **scope tag** — exactly one of `Scope: in-scope` or `Scope: deferred (future / not a v1 blocker)`. Use this exact `Scope:` line (own line, this literal wording) on every entry — downstream scheduling keys off it verbatim, so free prose like \"this is a stretch goal\" instead of the tag will not be recognised. Tag an entry `deferred` when it is explicitly out of scope for v1, a stretch goal, or something you are deliberately not proposing for immediate implementation; follow the tag with a short inline reason (e.g. `Scope: deferred (future / not a v1 blocker) — needs the batch API landing in phase 2`).\n");
    out.push_str("  - **size each entry to one reviewable PR by one worker in one session.** This is the granularity scheduling materialises into tasks **one-for-one** — the planner trusts this breakdown and does not re-expand entries, so pre-split only where the work genuinely needs cutting:\n");
    out.push_str("    - **one coherent capability per entry**, checkable by a reviewer against its deliverables as a unit in one PR. Each new subsystem, service, API/protocol, or abstraction gets its own entry; do not bundle it with other major deliverables.\n");
    out.push_str(concat!("    - **split along capability boundaries**, not file or layer lines, if a feature-work entry lists more than 3 distinct major deliverables or its estimate exceeds 1,500 changed lines or ", boss_protocol::pr_file_target!(), " files. A purely mechanical refactor the target repo documents (moving files, a crate extraction, a coordinated rename, with no behaviour change) may exceed the file limit: record `BYPASS_CHANGE_FILE_COUNT=Mechanical refactor: <what moved>` in that entry as the plan for a later implementation worker. Automatic footprint validation accepts a recorded non-empty Mechanical refactor bypass for the file-count limit only; all other footprint limits still apply, and automatic materialization never auto-splits an over-target entry. Content changes beyond the move do not qualify. When the target repo does not document that exception, split as for feature work. Do this before submitting the design. Follow-up shape still reshapes an over-target follow-up estimate into a project, including a mechanical refactor. Do not split a single reviewable change into a dependency chain.\n"));
    out.push_str(concat!("    - **estimate the file count from what a change actually costs in this codebase, not from the number of deliverables**, and split any feature-work entry estimated over ~", boss_protocol::pr_file_target!(), " files. Check the target repo's actual enforced PR limit and documented per-change costs in its `BOSS_COORDINATOR.md` or equivalent guidance; honor any tighter bound and leave margin. Never choose a worse permanent source layout, API, or abstraction to fit the limit. A purely mechanical row the target repo documents may exceed it with the bypass recorded in the entry as above; automatic footprint validation accepts that recorded bypass for the file-count limit only. When the target repo does not document that exception, split. The following are spinyfin/mono examples, not defaults for other repos (mono's enforced PR limit is ", boss_protocol::mono_pr_file_limit!(), "): a new RPC verb or event variant is ~12-15 files, about 8 of them one-line edits in exhaustive matches and allowlists; a new column plus migration is 4 fixed files (migration module, schema init, migration registry, crate root) plus one per module that writes the column; a new crate is 5 fixed files (its `BUILD.bazel` and `Cargo.toml`, the root `Cargo.toml` members, `Cargo.lock`, `MODULE.bazel.lock`) plus 2-3 per consumer and a visibility line per dependency; a minimal persisted-and-exposed field is ~15-20 files, ~25 with a new crate. Natural seams for such work: (a) storage plus migration, (b) protocol type plus engine verb/handler, (c) consumers (CLI, app); a new crate lands on its own first with its build plumbing and a minimal surface.\n"));
    out.push_str("    - keep each entry single-subsystem and single-PR when the seams are real review boundaries. Scope that spans several subsystems (for example, a client, service, shared data model, and user interface) is several entries with dependency edges when each subsystem is its own reviewable unit — but a thin change across layers that belongs in one PR is one entry, not one per layer.\n");
    out.push_str("    - multi-phase scope (\"parse (i)… and (ii)… and emit… and validate…\") is several entries when each phase is a separate reviewable PR — list each phase separately with explicit dependencies; leave adjacent phases that would ship together as one entry.\n");
    out.push_str("    - sweeps and validation campaigns (\"validate/sweep/migrate all N X\", an all-lists reconciliation, a corpus-wide fixture sweep) are separate dependent entries when they are independently reviewable work, listed after the implementation they validate — do not invent a sweep entry solely because the implementer mentions tests.\n");
    out.push_str("    - unknown-format discovery (study / dump / reverse-engineer / reconcile-against-source) is its own investigation entry when discovery is a real gate before implementation.\n");
    out.push_str("    - a multi-clause Scope paragraph, multi-layer naming, or length alone is not automatic grounds to split — if the work is one reviewable PR, keep one entry.\n");
    out.push_str("  - **size the breakdown as a whole to the size of the problem.** The rules above tell you where to cut; this tells you how many cuts the problem is worth. Both directions of miscalibration — and inventing work that is not in the problem — cost something real:\n");
    out.push_str("    - **too few entries** — an oversize entry becomes one large task on the board (the planner will not re-split it for you). Prefer honest pre-splitting at design time when the seams are real.\n");
    out.push_str("    - **too many entries** — each entry becomes its own worker session, PR, and review cycle. Entries carved below one reviewable unit serialise changes that belonged in a single PR, put sibling workers into merge conflicts over the same files, and bury the real critical path in bookkeeping. Splitting a one-seam change into eight entries is exactly as wrong as folding four subsystems into one; when you are unsure about a boundary, neither side is automatically safe.\n");
    out.push_str("    - **fabricated entries** — never invent tasks the requested change does not need in order to reach a band, look thorough, or pad a breakdown. Speculative, future, or \"nice to have\" work that the change does not require must not be added — neither as `Scope: in-scope` entries nor as `Scope: deferred` ones. A deferred entry for work nobody asked for is scope creep with a later timestamp: it still materialises as a row somebody has to triage. Derive every entry from the design's actual seams and callers; if the doc's non-goals or chosen approach already put a topic out of scope, do not reintroduce it as a deferred entry.\n");
    out.push_str("    - **one entry is a valid and expected outcome.** When the change is genuinely one reviewable PR by one worker in one session — a single seam and its only thin callers, a flag-plus-confirmation, a bounded fix with no intermediate contract worth reviewing alone — a single-entry breakdown is the correct answer, not a sign the design under-analysed the problem. Do not split solely so the count lands inside a multi-entry band.\n");
    out.push_str("    - **do not manufacture unreviewable intermediates.** If a seam and its only callers would land as separate entries, and the seam's own PR would ship with no exercised caller, keep them in one entry. A three-link chain where the middle and last links are a handful of lines against a contract nobody has exercised is over-splitting, even when each link looks \"single-subsystem.\" Reaching that conclusion and then splitting anyway is wrong — the conclusion is binding.\n");
    out.push_str("    - **the split rules add, they do not multiply.** A design touching four subsystems, each with a few phases and a validation sweep, must not be expanded to subsystems x phases x sweeps entries. Apply each rule only where the work genuinely needs cutting, and leave the rest whole: if two adjacent phases in the same subsystem would be reviewed as one PR by one worker, they are one entry, not two.\n");
    out.push_str("    - calibrate the total against these anchors. They are reference points for a sanity check, not targets to hit and not a cap — a design that genuinely needs more may propose more, but a count well outside the band for its scope is a signal to re-check the breakdown before shipping it. Never invent or split entries just to land inside a band:\n");
    out.push_str("      - a change that is one reviewable PR (one seam and its thin callers, a single bounded edit): **1 entry** is correct; a change behind one seam in one subsystem that still wants a few natural cuts (e.g. implement + test sweep, or two independent call sites with real review weight): **1-4 entries**.\n");
    out.push_str("      - a feature contained in one subsystem, carrying its own schema/migration or test sweep: **4-8 entries**.\n");
    out.push_str("      - a feature spanning two or three subsystems (e.g. engine + cli + app), or one subsystem plus a discovery step: **8-14 entries**.\n");
    out.push_str("      - a genuinely large build-out — a new integration or subsystem reaching across most of the stack, with its own investigations and acceptance sweeps: **15+ entries**, and the count needs the justification below to earn it.\n");
    out.push_str("    - **state the count and defend it from the change.** Open the section with a single line, before the first entry, of exactly this shape: `Breakdown size: N entries (M in-scope, K deferred) — <one sentence describing what the change actually touches and why that yields N>`. The justification must name the real seams, callers, phases, or sweeps that produce N — not that N sits inside or below a band. Comparing N to an anchor band is optional context after that justification; it must not by itself constitute the defence. If you cannot justify N from the change, the breakdown is miscalibrated — merge entries (or drop fabricated ones) until you can. This line is prose about the section, not an entry: it has no name/scope/effort/dependency shape and is not a task.\n");
    out.push_str("  - note which tasks at the same dependency depth may run in parallel, so the task graph (not just a linear list) is expressible.\n");
    out.push_str("  - when you mark tasks parallel, weigh **file** overlap, not just functional independence: two tasks can be independent in design yet edit the same shared integration surface. If two otherwise-parallel tasks are clearly and substantially likely to co-edit the same files, say so — give them a defined order and note that the later one must forward-port the earlier one's changes preservingly (integrate, never delete). Do not over-serialise: only flag clear, substantial overlap; incidental overlap stays parallel.\n");
    out.push_str("  - when analysis of the requested change surfaces work that is deliberately out of scope for v1, include those items as their own entries (tagged `Scope: deferred (future / not a v1 blocker)`, see above) rather than silently omitting a decision the design already made — silent omissions force a reviewer to guess what was considered and rejected. Do not invent deferred rows for topics the change never needed; do not drop a real deferred decision just because it is deferred — the scope tag is what lets a genuine deferral stay visible without being auto-started.\n");
    out.push_str("  - This section is what the design doc's auto-populate step will consume to materialise dependent tasks with edges, so completeness matters.\n");
    if design_question_cards {
        out.push_str(&design_questions_proposal_block());
        if !open_design_questions.is_empty() {
            out.push_str(&design_revision_questions_block(open_design_questions));
        }
    } else {
        out.push_str(&legacy_design_questions_manifest_block());
    }
    out.push_str("- when the doc is ready for review, push it and open a PR (see the publication context below). Do not start implementation tasks — those come from follow-up tasks the human files after the design is approved.\n");
    out
}

/// Directive block for a `kind = 'design_postmortem'` task, auto-scheduled
/// by `project_postmortem_sweep` once a project's implementation work
/// drains to zero. Deliberately the mirror image of
/// [`compose_design_directive`]: that one says "author a new doc"; this one
/// says "reconcile the existing doc against what actually shipped." The
/// task's own `description` (rendered in the `- details:` block at the end of the prompt via
/// `work_item_details`) already carries the remit brief — the project's
/// design-doc path/branch and the enumerated merged PRs to review — so this
/// block only needs to state the doc-only scope constraint and the update
/// method.
pub(super) fn compose_design_postmortem_directive(
    parent_project: Option<&Project>,
    structured_output_path: &str,
    design_guidance: Option<&str>,
) -> String {
    let mut out = String::new();
    out.push_str(&design_guidance_block(design_guidance));
    out.push_str("Expected outcome for this run:\n");
    out.push_str(
        "- the deliverable is an **update to the project's existing design document**, not a new document and not an implementation. Do not edit code, do not start prototyping, do not open partial implementation PRs.\n",
    );
    out.push_str(
        "- the PR for this run contains **only the design doc update** (edits to the existing markdown file). If you find yourself touching `.rs`, `.ts`, `.swift`, build files, or anything else, stop — you are out of scope.\n",
    );
    if let Some(path_line) = canonical_design_doc_path_line(parent_project) {
        out.push_str(&path_line);
    }
    out.push_str(&doc_structure_conventions_block());
    out.push_str(&design_discipline_block());
    out.push_str("- review each merged PR listed in the `- details:` task description at the end of this prompt (`gh pr view`/`gh pr diff`) alongside the current doc, and update the doc to reflect **as-built reality**:\n");
    out.push_str("  - decisions that diverged from what the doc originally said, and why (as best you can tell from the PR/commit history).\n");
    out.push_str("  - scope that was added or dropped relative to the doc's plan.\n");
    out.push_str("  - contracts, interfaces, or data models that evolved during implementation.\n");
    out.push_str(
        "- edit the doc in place — do not append a separate \"postmortem\" or \"changelog\" section unless the doc already uses that structure. The goal is a design doc that reads as if it were written *after* the work, not a diff log bolted onto the original.\n",
    );
    out.push_str(
        "- if the merged PRs matched the doc's plan closely, the update may be small (e.g. a note confirming what shipped matches the design) — that's fine, but still open a PR with that update rather than stopping with no PR at all.\n",
    );
    out.push_str("- open a PR with the update regardless of which repo the doc lands in — the PR is the review window, same as any design change.\n");
    out.push_str(&super::postmortem_followups_emission_block(structured_output_path));
    out
}

/// Open-question instruction for a design worker (design:
/// `tools/boss/docs/designs/attentions.md`, "Creation pipeline"). Appended
/// to the `project_design` directive while `design_question_cards` is on:
/// a design worker sends questions with `"$BOSS_BIN" propose design-question`.
/// The engine collects them into the design's attention group; answers collect
/// into one revision while the design stays in review.
fn design_questions_proposal_block() -> String {
    let boss = boss_engine_worker_bin::WORKER_BOSS_INVOCATION;
    let mut out = String::new();
    out.push_str(&format!("- OPTIONAL — open questions for the human: if, while writing the doc, you have specific decisions you want a human to make (yes/no calls, multiple-choice forks, or free-text prompts), send each one with `{boss} propose design-question`.\n"));
    out.push_str("  - Required flags: `--type yes-no|multiple-choice|prompt`, `--question` (the question shown in the design's attention group), `--heading` (the document heading the question is about), `--recommendation` (your recommended answer).\n");
    out.push_str("  - For `--type multiple-choice`, repeat `--choices` once per option (at least two).\n");
    out.push_str("  - Examples:\n");
    out.push_str(&format!("    `{boss} propose design-question --type yes-no --question \"Gate extraction behind a flag?\" --heading rollout --recommendation \"Yes, so the change can be turned off.\"`\n"));
    out.push_str(&format!("    `{boss} propose design-question --type multiple-choice --question \"One table or two?\" --choices one --choices two --heading data-model --recommendation \"One table.\"`\n"));
    out.push_str(&format!("    `{boss} propose design-question --type prompt --question \"What timeout should we use?\" --heading timeouts --recommendation \"30s.\"`\n"));
    out.push_str("  - Also write each question in the document itself, with the same recommendation. The command is the machine-actionable copy; the document is what a reviewer reads.\n");
    out.push_str("  - Only send these when you genuinely need the human to decide something. Do NOT restate the doc's \"Risks / open questions\" prose as commands. The engine keeps the design in review and batches answers into one revision. A later revision or redispatched design run that sends any questions and omits an open one withdraws it.\n");
    out
}

/// Legacy attentions question-manifest instruction emitted while
/// `design_question_cards` is off.
fn legacy_design_questions_manifest_block() -> String {
    let mut out = String::new();
    out.push_str("- OPTIONAL — open questions for the human: if, while writing the doc, you have specific decisions you want a human to make (yes/no calls, multiple-choice forks, or free-text prompts), emit a **questions manifest** as a sibling file next to the design doc — the same path with the `.md` extension replaced by `.attentions.json` (e.g. `…/designs/<slug>.attentions.json`).\n");
    out.push_str("  - The file is a JSON array. Each entry is an object:\n");
    out.push_str("    - `question_type` (required): one of `yes_no` | `multiple_choice` | `prompt` (free text).\n");
    out.push_str("    - `prompt` (required): the question shown to the human.\n");
    out.push_str("    - `choices` (required only for `multiple_choice`): a JSON array of option strings.\n");
    out.push_str("    - `anchor` (optional but encouraged): the heading slug the question is about, so it renders next to the relevant section.\n");
    out.push_str("  - Example: `[{\"question_type\":\"yes_no\",\"prompt\":\"Gate extraction behind a flag?\",\"anchor\":\"rollout\"},{\"question_type\":\"multiple_choice\",\"prompt\":\"One table or two?\",\"choices\":[\"one\",\"two\"],\"anchor\":\"data-model\"}]`\n");
    out.push_str("  - Only emit this when you genuinely need the human to decide something; omit the file entirely otherwise. Do NOT restate the doc's \"Risks / open questions\" prose here — the manifest is just the machine-actionable subset you want answered. The engine batches all entries into one group, so answering them yields a single doc revision.\n");
    out
}

/// Reminder emitted on design revisions (and redispatched design runs with
/// open questions) while `design_question_cards` is on: any execution that
/// submits `propose design-question` is treated as the full snapshot of open
/// questions for the design, so open proposal-backed questions are listed
/// verbatim for resending.
pub(super) fn design_revision_questions_block(
    open_questions: &[boss_protocol::DesignQuestionProposalPayload],
) -> String {
    let boss = boss_engine_worker_bin::WORKER_BOSS_INVOCATION;
    let mut out = format!(
        "- **Open design questions — send the full open set if you send any.** If this run sends any `{boss} propose design-question`, resend every question that is still open as well as any new one (resends of already-open questions do not count against the per-execution cap). Any open proposal-backed question omitted from this run's proposals is withdrawn when the run finishes. If you have no changes to the open questions, do not send any `propose design-question`.\n"
    );
    if !open_questions.is_empty() {
        out.push_str(
            "  Currently open proposal-backed questions. To keep them open, run each command below verbatim:\n",
        );
        for question in open_questions {
            out.push_str(&design_question_resend_block(question));
        }
    }
    out
}

/// One resend command in its own fenced block. Values are POSIX-quoted so the
/// shell passes them through unchanged, and the content is not indented because
/// indentation would become part of a multi-line value.
fn design_question_resend_block(question: &boss_protocol::DesignQuestionProposalPayload) -> String {
    let boss = boss_engine_worker_bin::WORKER_BOSS_INVOCATION;
    let mut command = format!(
        "{boss} propose design-question --type {} --question {}",
        question.question_type.replace('_', "-"),
        shell_quote(&question.prompt),
    );
    for choice in &question.choices {
        command.push_str(&format!(" --choices {}", shell_quote(choice)));
    }
    command.push_str(&format!(
        " --heading {} --recommendation {}",
        shell_quote(&question.heading),
        shell_quote(&question.recommendation),
    ));
    // The fence must be longer than any backtick run in the question text.
    let longest_run = command.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest_run.max(2) + 1);
    format!("{fence}sh\n{command}\n{fence}\n")
}

/// If the parent project has an explicit `design_doc_path` pointer
/// (set via `boss project design-doc`), emit that as the canonical
/// path. Otherwise fall back to the `<repo>/docs/designs/<slug>.md`
/// convention, anchored on the project's slug so two design tasks
/// don't collide. Returns `None` only when we have no project at
/// all — in practice the dispatcher always has one for
/// `kind = 'design'` rows, but the runner stays defensive.
fn canonical_design_doc_path_line(parent_project: Option<&Project>) -> Option<String> {
    let project = parent_project?;
    if let Some(path) = project
        .design_doc_path
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
    {
        return Some(format!(
            "- the canonical path for this design doc is `{path}` (set on the project's `design_doc_path` pointer). Write the doc there.\n",
        ));
    }
    let slug = if project.slug.trim().is_empty() {
        "design"
    } else {
        project.slug.trim()
    };
    let boss = boss_engine_worker_bin::WORKER_BOSS_INVOCATION;
    Some(format!(
        "- the project's `design_doc_path` pointer is not yet set. Place the doc at `docs/designs/{slug}.md`; if the repository already has an established design-doc layout, use that layout instead. After you create the file, set the pointer with `{boss} project set-design-doc --project <id> --path <path>` so the next run resolves it directly.\n",
    ))
}

/// Shared end-turn instruction for a worker waiting on a project-plan decision.
/// Both [`project_plan_submission_block`] and
/// [`project_plan_revision_unchanged_entries`] are built from this constant.
pub(super) const PROJECT_PLAN_END_TURN_INSTRUCTION: &str = "do not sleep or poll, and do not declare yourself blocked; end your turn now, and the decision will be sent to you.";

/// The JSON submitted to storage is also the source of the doc's breakdown.
pub(super) fn project_plan_submission_block() -> String {
    let boss = boss_engine_worker_bin::WORKER_BOSS_INVOCATION;
    let end_turn = PROJECT_PLAN_END_TURN_INSTRUCTION;
    format!(
        r#"
- **Store and render the implementation plan before completing a design.** This also applies when revising a design PR; it does not apply to design postmortems or implementation PRs. Successful design completion requires a validated plan stored for the design task.
  1. Write a temporary JSON plan (do not commit it) with `entries`, `edges`, `merge_order_hints`, `confidence`, and `notes`. Each entry requires `title`, `kind` (`project_task` or `investigation`), `deliverables` (strings), `likely_changed_files` (strings), `estimated_changed_files`, `estimated_changed_lines`, `effort`, `reasoning`, and `description`. Optional fields are `id` (stable identity kept across later corrections; give every entry a unique id on new plans), `target_repo_remote_url` (explicit repository slug or remote URL; omit to inherit the design repository), `handle`, `ordinal`, `deferred` (default false), and `generated_deletions` (`lines` and `paths`). When this submission corrects a stored plan whose entries have no `id`, include `continues` on the JSON (an array of `{{"new": "...", "previous": "..."}}`) stating which old handle or exact title each new entry continues; the engine does not guess from similar titles. Declare a different repository in `target_repo_remote_url`, never only in the title or description. It must have exactly one active product owner; cross-repository entries are held with a visible repository mismatch; the owner resolves a hold by filing the work in that product, re-creating the held task's blocking edges (both its prerequisites and its dependents) on the replacement, and only then archiving the held task (moving the board card does not change its product). Use `notes` to explain the breakdown size. Edges contain `dependent` and `prerequisite` entry titles or handles (or existing project task ids); merge-order hints contain `task_a`, `task_b`, and `reason`. Confidence is `high`, `medium`, or `low`.
  2. Render the **same JSON** with `{boss} propose project-plan --file <plan.json> --render-markdown <breakdown.md>`. Rendering alone does not submit or validate the plan. Use the generated Markdown verbatim as the document's final `## Proposed implementation task breakdown` section; do not maintain a second handwritten breakdown.
  3. Publish the complete document in its PR and report that PR with `{boss} propose pr-created` before submitting the plan. The plan review reads the whole document at the PR's current head, so a plan submitted before the design task has a readable PR is rejected, and so is one that changes neither the plan nor the document after a review returned findings. Neither rejection uses a review round.
  4. Submit with `{boss} propose project-plan --file <plan.json>`. Wait for acceptance and fix every validation error before proceeding. Submission stores a plan; it does not create implementation tasks. Re-submitting replaces the design task's previous plan, including from a revision.
  5. If the plan changes, whether to fix a validation error or during review, edit the JSON, regenerate the section, push the updated document, and submit the JSON again. Then declare completion normally. A missing stored plan rejects both `delivered` and `no-changes-needed`; blocked and prerequisite-wait outcomes remain available.
  6. If `{boss} propose done --outcome delivered` is refused because the submitted plan is awaiting editorial review or an owner decision, {end_turn}
"#
    )
}

/// What the plan review's value checks require of a plan. Appended after
/// [`project_plan_submission_block`].
pub(super) const PROJECT_PLAN_VALUE_REQUIREMENTS: &str = "- **The plan review also judges value.** In each entry's `description` or `reasoning`, quote the part of the project goal it delivers. State in the design doc or the plan `notes` how success is measured against that goal, using a measure that is not already met today. A plan with more than about 10 in-scope entries needs the owner's approval before any task is created. Use a `deferred` entry only for a real deferred decision, never to keep polish in the plan.\n";

/// Follow-ups and non-design revisions must submit an updated plan when they
/// change the implementation breakdown of a design whose plan is already
/// approved. Appended while `project_plan_correction` is on.
pub(super) fn project_plan_correction_followup_block() -> String {
    let boss = boss_engine_worker_bin::WORKER_BOSS_INVOCATION;
    format!(
        r#"
- **If this change updates the implementation breakdown of a design whose plan is already approved, submit the updated plan.** This includes a follow-up from a review after the design merged. Write the JSON, render it, put the generated Markdown in the document's `## Proposed implementation task breakdown`, and submit with `{boss} propose project-plan --file <plan.json>` (the same rules as the first plan). Keep each entry's `id` from the stored plan; for a stored plan without ids, include `continues` mapping each new entry onto the old handle or exact title. The engine does not guess from similar titles. A breakdown change without an updated plan is refused.
"#
    )
}

/// How a revision of a design treats an unchanged plan. Appended after
/// [`project_plan_submission_block`] on design revisions only.
pub(super) fn project_plan_revision_unchanged_entries() -> String {
    format!(
        "- **On this revision, skip resubmission only for an approved, unchanged plan.** If the stored plan is approved and your revision leaves its entries, edges and merge-order hints unchanged (for example it only edits the document's prose), do not run `propose project-plan` again: that approval stays approved. If the plan is pending, changes-requested or missing, publish the revised document and submit the plan as above even when its entries are unchanged, so it can be reviewed. If the plan is escalated, wait for the owner's decision before resubmitting; the engine rejects replacements during escalation. When you submitted that escalated plan and have nothing else left to do, {end_turn} If you change any entry, edge or merge-order hint after the plan is no longer escalated, regenerate the breakdown and resubmit as above; the changed plan is reviewed again.\n",
        end_turn = PROJECT_PLAN_END_TURN_INSTRUCTION,
    )
}

/// Mandatory first section after the title in `kind = 'design'` docs while
/// `project_plan_unrequested_scope_review` is off.
pub(super) const SCOPE_VS_ASK_SECTION_REQUIREMENT: &str = r#"  - **Scope vs. the ask** (`## Scope vs. the ask`) — **mandatory, placed first after the title** (even if the parent project's description specifies a different shape). Use this structure (if there are no scope changes, the section says so explicitly):
    ```markdown
    ## Scope vs. the ask
    1. What was asked — the project goal or task description, quoted verbatim.
    2. What this design solves — one or two sentences.
    3. Scope changes — a numbered list of every way the design narrows, widens or reframes the ask, each phrased as a decision for the owner to approve or reject ("Decision S1: ..."). Non-goals that exclude part of the original ask belong here, not only in a non-goals list.
    4. Not delivered — the parts of the original ask this design will not deliver, and why.
    ```
"#;

/// Mandatory first section after the title in `kind = 'design'` docs while
/// `project_plan_unrequested_scope_review` is on.
pub(super) const SCOPE_VS_ASK_SECTION_REQUIREMENT_WITH_UNREQUESTED_CHECK: &str = r#"  - **Scope vs. the ask** (`## Scope vs. the ask`) — **mandatory, placed first after the title** (even if the parent project's description specifies a different shape). Measure scope against the original ask, never against an earlier draft. A question in the original ask ("whether X", "should we X") is not a request for X: leave out any new feature, screen, command or setting that nobody asked for (you may mention it in one line as an option not taken). Do not ask the user whether to add it, either in the questions manifest or under Risks / open questions. Something the user asked for later (quoted in the doc with where they asked) is not unrequested and is not removed by this rule; list it as a scope decision for owner signoff. That later ask is not itself approval. If the requested outcome cannot work without such an addition, you may include it, but you must list it as an addition to scope and say why — "Scope changes: None" is wrong in that case. Removing something the user never asked for from an earlier draft is not a scope change, needs no approval, and is not listed as a decision; removing something the user did ask for still is. Use this structure (if there are no scope changes, the section says so explicitly):
    ```markdown
    ## Scope vs. the ask
    1. What was asked — the project goal or task description, quoted verbatim.
    2. What this design solves — one or two sentences.
    3. Scope changes — a numbered list of every way the design narrows, widens or reframes the original ask (including any unrequested addition required for the outcome to work, with why it is required), each phrased as a decision for the owner to approve or reject ("Decision S1: ..."). Non-goals that exclude part of the original ask belong here, not only in a non-goals list. Do not list removing an unrequested addition from an earlier draft as a decision.
    4. Not delivered — the parts of the original ask this design will not deliver, and why.
    ```
"#;

/// What the plan review's scope-vs-ask checks require on a design revision
/// while `project_plan_unrequested_scope_review` is off.
pub(super) const PROJECT_PLAN_SCOPE_REQUIREMENTS: &str = "- **The plan review also enforces `## Scope vs. the ask`.** Ensure `## Scope vs. the ask` appears first after the title with all four items (What was asked quoted verbatim from the project goal or task description, What this design solves, Scope changes phrased as `Decision S1: ...` or an explicit statement that there are none, and Not delivered), and keep every plan row within the stated scope.\n";

/// What the plan review's scope-vs-ask checks require on a design revision
/// while `project_plan_unrequested_scope_review` is on.
pub(super) const PROJECT_PLAN_SCOPE_REQUIREMENTS_WITH_UNREQUESTED_CHECK: &str = "- **The plan review also enforces `## Scope vs. the ask`.** Ensure `## Scope vs. the ask` appears first after the title with all four items (What was asked quoted verbatim from the project goal or task description, What this design solves, Scope changes phrased as `Decision S1: ...` or an explicit statement that there are none, and Not delivered), and keep every plan row within the stated scope. Measure scope against the original ask, not an earlier draft. A question in the original ask (\"whether X\", \"should we X\") is not a request for X: leave out any new feature, screen, command or setting nobody asked for (at most one line noting it as an option not taken); include one only if the requested outcome cannot work without it, listing it as an addition to scope and saying why (\"Scope changes: None\" is wrong in that case). Do not ask the user whether to add it, either in the questions manifest or under Risks / open questions. Something the user asked for later (quoted in the doc with where they asked) is not unrequested and is not removed by this rule; list it as a scope decision for owner signoff. That later ask is not itself approval. Removing something the user never asked for from an earlier draft is not a scope change, needs no approval, and must not be listed as a decision; removing something the user did ask for still is.\n";

#[cfg(test)]
mod plan_prompt_tests {
    use super::*;

    #[test]
    fn design_questions_use_the_command_when_enabled_and_manifest_when_disabled() {
        let directive = compose_design_directive(None, None, true, true, &[]);
        assert!(directive.contains("propose design-question"));
        assert!(!directive.contains(".attentions.json"));
        assert!(directive.contains("attention group"));
        assert!(!directive.contains("design's card"));

        let legacy = compose_design_directive(None, None, true, false, &[]);
        assert!(legacy.contains(".attentions.json"));
        assert!(!legacy.contains("propose design-question"));

        let open = vec![boss_protocol::DesignQuestionProposalPayload {
            question_type: "multiple_choice".into(),
            prompt: "One table or two?".into(),
            heading: "data-model".into(),
            recommendation: "One table.".into(),
            choices: vec!["one".into(), "two".into()],
        }];
        let revision_reminder = design_revision_questions_block(&open);
        assert!(revision_reminder.contains("propose design-question"));
        assert!(revision_reminder.contains("resend every question that is still open"));
        assert!(revision_reminder.contains("--type multiple-choice"));
        assert!(revision_reminder.contains("--question 'One table or two?'"));
        assert!(revision_reminder.contains("--choices 'one' --choices 'two'"));
        assert!(revision_reminder.contains("--heading 'data-model'"));
        assert!(revision_reminder.contains("--recommendation 'One table.'"));

        let resumed = compose_design_directive(None, None, true, true, &open);
        assert!(resumed.contains("Currently open proposal-backed questions"));
        assert!(resumed.contains("One table or two?"));
    }

    #[test]
    fn design_question_resend_command_preserves_shell_metacharacters() {
        let question = boss_protocol::DesignQuestionProposalPayload {
            question_type: "multiple_choice".into(),
            prompt: "Should `design_question_cards` default on?\nCosts $HOME or $(whoami); \"yes\" or 'no'?".into(),
            heading: "roll`out` $1".into(),
            recommendation: "```\n'Yes' \\n \"really\"".into(),
            choices: vec!["`on`".into(), "$(off)\n'later'".into()],
        };

        let block = design_question_resend_block(&question);
        let (opening, rest) = block.split_once('\n').unwrap();
        let fence = opening.strip_suffix("sh").unwrap();
        let command = rest.strip_suffix(&format!("\n{fence}\n")).unwrap();
        assert!(!command.contains(fence));

        let words = shlex::split(command).unwrap();
        let boss = shlex::split(boss_engine_worker_bin::WORKER_BOSS_INVOCATION).unwrap();
        assert_eq!(
            words[boss.len()..],
            [
                "propose",
                "design-question",
                "--type",
                "multiple-choice",
                "--question",
                &question.prompt,
                "--choices",
                &question.choices[0],
                "--choices",
                &question.choices[1],
                "--heading",
                &question.heading,
                "--recommendation",
                &question.recommendation,
            ]
        );
    }

    #[test]
    fn design_requires_submission_and_rendering_but_postmortem_does_not() {
        let directive = compose_design_directive(None, None, true, true, &[]);
        let boss = boss_engine_worker_bin::WORKER_BOSS_INVOCATION;
        assert!(directive.contains(&format!("{boss} propose project-plan --file <plan.json>")));
        assert!(directive.contains("--render-markdown <breakdown.md>"));
        assert!(directive.contains("same JSON"));
        assert!(directive.contains(PROJECT_PLAN_END_TURN_INSTRUCTION));
        assert!(project_plan_revision_unchanged_entries().contains(PROJECT_PLAN_END_TURN_INSTRUCTION));
        assert!(directive.contains(SCOPE_VS_ASK_SECTION_REQUIREMENT_WITH_UNREQUESTED_CHECK));
        assert!(directive.contains(
            "Do not ask the user whether to add it, either in the questions manifest or under Risks / open questions"
        ));
        assert!(directive.contains(
            "Something the user asked for later (quoted in the doc with where they asked) is not unrequested and is not removed by this rule"
        ));
        assert!(directive.contains("That later ask is not itself approval"));
        assert!(!directive.contains(SCOPE_VS_ASK_SECTION_REQUIREMENT));

        let legacy_directive = compose_design_directive(None, None, false, true, &[]);
        assert!(legacy_directive.contains(SCOPE_VS_ASK_SECTION_REQUIREMENT));
        assert!(!legacy_directive.contains(SCOPE_VS_ASK_SECTION_REQUIREMENT_WITH_UNREQUESTED_CHECK));
        assert!(!legacy_directive.contains("Do not ask the user whether to add it"));
        assert!(!legacy_directive.contains("Something the user asked for later"));

        assert!(
            !compose_design_postmortem_directive(None, "/tmp/followups.json", None).contains("propose project-plan")
        );
        assert!(directive.contains("Visual projects — prototype first."));
        assert!(directive.contains("Settled by the owner's feedback"));
        assert!(
            !compose_design_postmortem_directive(None, "/tmp/followups.json", None)
                .contains("Visual projects — prototype first.")
        );
    }
}
