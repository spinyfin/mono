//! Terminal run-done declarations for Standard and specialized workers.

use crate::prompt_fragments::{
    execution_kind_has_bound_pr, execution_kind_has_build_gate, execution_kind_supports_file_count_protocol,
    execution_kind_supports_multiple_choice_questions, execution_kind_supports_no_op_outcome,
    execution_kind_supports_prerequisite_questions, execution_kind_supports_prerequisite_wait,
};
use boss_protocol::ExecutionKind;

#[derive(bon::Builder)]
pub(super) struct RunDoneParams<'a> {
    pub conflict_resolution: bool,
    pub standard_worker: bool,
    pub execution_kind: &'a ExecutionKind,
    pub existing_pr_url: bool,
    pub bazel_workspace: Option<bool>,
}

/// Standard workers use kind-gated declarations; specialized workers retain their completion text.
pub(super) fn render(params: RunDoneParams<'_>) -> String {
    if params.standard_worker {
        run_done_directive_slim(&params)
    } else {
        run_done_directive(&params)
    }
}

/// Validation-failure / gate-exception paragraph for [`run_done_directive`].
/// Built from named pieces chosen by the resolved build system so a Bazel
/// rewording cannot silently leave Bazel commands in a non-Bazel prompt,
/// and an unresolved probe is not collapsed to non-Bazel.
fn run_done_gate_exception(conflict_resolution: bool, bazel_workspace: Option<bool>) -> &'static str {
    match (conflict_resolution, bazel_workspace) {
        (true, Some(true)) => {
            "The merge-correctness pre-push gate is not covered by any unattributable-failure exception. \
             If `bazel build` fails or times out, do NOT push: the merged code MUST COMPILE. \
             A still-red compile is a reason to stop without delivery, not a reason to push, even if the \
             failure looks pre-existing or environmental. Only the full test suite is deferred to CI; \
             a successful `bazel build` and a passing run of the tests affected by the conflicted files are preconditions for this push. Bazel \
             remains the source of truth: do not bypass or weaken checks, except a mechanical file-count refactor the target repo documents, and still stop for required \
             approval to relax a check, missing credentials or authorization, genuine instruction \
             conflicts or contradictory requirements."
        }
        (true, Some(false)) => {
            "The merge-correctness pre-push gate is not covered by any unattributable-failure exception. \
             If the repo's documented compile, type-check or test command fails or times out, do NOT push: \
             the merged code MUST compile, type-check, and pass those tests. \
             A still-red command is a reason to stop without delivery, not a reason to push, even if the \
             failure looks pre-existing or environmental. A successful run of those documented commands is \
             a precondition for this push. The repo's own checks remain the source of truth: do not \
             bypass or weaken checks, except a mechanical file-count refactor the target repo documents, and still stop for required approval to relax a check, missing \
             credentials or authorization, genuine instruction conflicts or contradictory requirements."
        }
        (true, None) => {
            "The merge-correctness pre-push gate is not covered by any unattributable-failure exception. \
             If the discovered compile, type-check or test command fails or times out, do NOT push: \
             discover the build system on this execution host first, then apply the matching merge-correctness policy. \
             A still-red command is a reason to stop without delivery, not a reason to push, even if the \
             failure looks pre-existing or environmental. A successful run of the matching commands is \
             a precondition for this push. Those checks remain the source of truth: do not \
             bypass or weaken checks, except a mechanical file-count refactor the target repo documents, and still stop for required approval to relax a check, missing \
             credentials or authorization, genuine instruction conflicts or contradictory requirements."
        }
        (false, Some(true)) => {
            "For validation failures, this is a narrow exception to the earlier gate/stop rules, including \
             the pre-push Bazel gate: a failing gate warrants stopping without delivery only when it is \
             reproducible AND attributable to your change — fix it; if attribution remains unresolved, \
             the failure still stands. A Bazel test TIMEOUT result, a full-suite failure that passes in \
             isolation, or a failure in untouched code is not by itself a reason to stop or to refuse the push: retry the \
             specific Bazel target (two or three attempts maximum), and if it keeps failing, check whether \
             it reproduces on an unmodified base revision. Separately, a shell-timeout of `bazel` or `checkleft run` is \
             not a reason to rerun the same command under the same cap — wait for a still-running \
             command behind `propose wait`, and do not wrap those commands in `timeout`. You MAY push despite a still-red target, and \
             declare `delivered`, only with evidence that the failure is pre-existing or environmental (a \
             base reproduction, a passing rerun/isolation run, or a concrete code-path argument showing why \
             your change cannot cause it), recording the target, failure, attempts and evidence in the \
             PR body; merely calling it flaky is not evidence. Bazel remains the source of truth: do not \
             bypass or weaken checks, except a mechanical file-count refactor the target repo documents, and still stop for required approval to relax a check, missing \
             credentials or authorization, genuine instruction conflicts or contradictory requirements."
        }
        (false, Some(false)) => {
            "For validation failures, this is a narrow exception to the earlier gate/stop rules, including \
             the pre-push build gate: a failing gate warrants stopping without delivery only when it is \
             reproducible AND attributable to your change — fix it; if attribution remains unresolved, \
             the failure still stands. A test TIMEOUT result, a full-suite failure that passes in \
             isolation, or a failure in untouched code is not by itself a reason to stop or to refuse the push: retry the \
             specific failing command (two or three attempts maximum), and if it keeps failing, check whether \
             it reproduces on an unmodified base revision. Separately, a shell-timeout of a build, test or `checkleft run` command is \
             not a reason to rerun the same command under the same cap — wait for a still-running \
             command behind `propose wait`, and do not wrap those commands in `timeout`. You MAY push despite a still-red target, and \
             declare `delivered`, only with evidence that the failure is pre-existing or environmental (a \
             base reproduction, a passing rerun/isolation run, or a concrete code-path argument showing why \
             your change cannot cause it), recording the target, failure, attempts and evidence in the \
             PR body; merely calling it flaky is not evidence. The repo's own checks remain the source of truth: do not \
             bypass or weaken checks, except a mechanical file-count refactor the target repo documents, and still stop for required approval to relax a check, missing \
             credentials or authorization, genuine instruction conflicts or contradictory requirements."
        }
        (false, None) => {
            "For validation failures, this is a narrow exception to the earlier gate/stop rules, including \
             the pre-push build gate: a failing gate warrants stopping without delivery only when it is \
             reproducible AND attributable to your change — fix it; if attribution remains unresolved, \
             the failure still stands. A test TIMEOUT result, a full-suite failure that passes in \
             isolation, or a failure in untouched code is not by itself a reason to stop or to refuse the push: retry the \
             specific failing command (two or three attempts maximum), and if it keeps failing, check whether \
             it reproduces on an unmodified base revision. Separately, a shell-timeout of a build, test or `checkleft run` command is \
             not a reason to rerun the same command under the same cap — wait for a still-running \
             command behind `propose wait`, and do not wrap those commands in `timeout`. You MAY push despite a still-red target, and \
             declare `delivered`, only with evidence that the failure is pre-existing or environmental (a \
             base reproduction, a passing rerun/isolation run, or a concrete code-path argument showing why \
             your change cannot cause it), recording the target, failure, attempts and evidence in the \
             PR body; merely calling it flaky is not evidence. The checks you discovered on this execution host remain the source of truth: do not \
             bypass or weaken checks, except a mechanical file-count refactor the target repo documents, and still stop for required approval to relax a check, missing \
             credentials or authorization, genuine instruction conflicts or contradictory requirements."
        }
    }
}

/// Slim validation-failure / gate-exception paragraph for treated build-gate
/// runs: keeps every attribution, retry, base-reproduction, and evidence rule
/// without repeating the no-`timeout` or check-bypass clauses that already live
/// in the worker rules.
fn run_done_gate_exception_slim(conflict_resolution: bool, bazel_workspace: Option<bool>) -> &'static str {
    match (conflict_resolution, bazel_workspace) {
        (true, Some(true)) => {
            "The merge-correctness pre-push gate has no unattributable-failure exception. \
             If `bazel build` fails or times out, do NOT push: the merged code MUST COMPILE, \
             even if the failure looks pre-existing or environmental. Only the full test suite \
             is deferred to CI; a successful `bazel build` and a passing run of the tests affected \
             by the conflicted files are preconditions for this push. Still stop for missing \
             credentials or authorization, genuine instruction conflicts, or contradictory requirements."
        }
        (true, Some(false)) => {
            "The merge-correctness pre-push gate has no unattributable-failure exception. \
             If the repo's documented compile, type-check or test command fails or times out, do NOT push: \
             the merged code MUST compile, type-check, and pass those tests, even if the failure looks \
             pre-existing or environmental. Still stop for missing credentials or authorization, \
             genuine instruction conflicts, or contradictory requirements."
        }
        (true, None) => {
            "The merge-correctness pre-push gate has no unattributable-failure exception. \
             Discover the build system on this execution host first, then apply the matching \
             merge-correctness policy: if the compile, type-check or test command fails or times out, \
             do NOT push, even if the failure looks pre-existing or environmental. Still stop for \
             missing credentials or authorization, genuine instruction conflicts, or contradictory requirements."
        }
        (false, Some(true)) => {
            "For validation failures, this is a narrow exception to the earlier gate/stop rules, including \
             the pre-push Bazel gate: a failing gate warrants stopping without delivery only when it is \
             reproducible AND attributable to your change — fix it; if attribution remains unresolved, \
             the failure still stands. A Bazel test TIMEOUT result, a full-suite failure that passes in \
             isolation, or a failure in untouched code is not by itself a reason to stop or to refuse the push: \
             retry the specific Bazel target (two or three attempts maximum), and if it keeps failing, check \
             whether it reproduces on an unmodified base revision. You MAY push despite a still-red target, and \
             declare `delivered`, only with evidence that the failure is pre-existing or environmental (a \
             base reproduction, a passing rerun/isolation run, or a concrete code-path argument showing why \
             your change cannot cause it), recording the target, failure, attempts and evidence in the \
             PR body; merely calling it flaky is not evidence. Bazel remains the source of truth; still stop \
             for missing credentials or authorization, genuine instruction conflicts, or contradictory requirements."
        }
        (false, Some(false)) => {
            "For validation failures, this is a narrow exception to the earlier gate/stop rules, including \
             the pre-push build gate: a failing gate warrants stopping without delivery only when it is \
             reproducible AND attributable to your change — fix it; if attribution remains unresolved, \
             the failure still stands. A test TIMEOUT result, a full-suite failure that passes in \
             isolation, or a failure in untouched code is not by itself a reason to stop or to refuse the push: \
             retry the specific failing command (two or three attempts maximum), and if it keeps failing, check \
             whether it reproduces on an unmodified base revision. You MAY push despite a still-red target, and \
             declare `delivered`, only with evidence that the failure is pre-existing or environmental (a \
             base reproduction, a passing rerun/isolation run, or a concrete code-path argument showing why \
             your change cannot cause it), recording the target, failure, attempts and evidence in the \
             PR body; merely calling it flaky is not evidence. The repo's own checks remain the source of truth; \
             still stop for missing credentials or authorization, genuine instruction conflicts, or contradictory requirements."
        }
        (false, None) => {
            "For validation failures, this is a narrow exception to the earlier gate/stop rules, including \
             the pre-push build gate: a failing gate warrants stopping without delivery only when it is \
             reproducible AND attributable to your change — fix it; if attribution remains unresolved, \
             the failure still stands. A test TIMEOUT result, a full-suite failure that passes in \
             isolation, or a failure in untouched code is not by itself a reason to stop or to refuse the push: \
             retry the specific failing command (two or three attempts maximum), and if it keeps failing, check \
             whether it reproduces on an unmodified base revision. You MAY push despite a still-red target, and \
             declare `delivered`, only with evidence that the failure is pre-existing or environmental (a \
             base reproduction, a passing rerun/isolation run, or a concrete code-path argument showing why \
             your change cannot cause it), recording the target, failure, attempts and evidence in the \
             PR body; merely calling it flaky is not evidence. The checks you discovered on this execution host \
             remain the source of truth; still stop for missing credentials or authorization, genuine \
             instruction conflicts, or contradictory requirements."
        }
    }
}

/// Control terminal run-done declaration directive.
///
/// Emitted for **every** execution kind, unlike every other directive,
/// because revisions, CI fixes, conflict resolutions and reviewer passes all
/// terminate without creating anything the engine can point at — precisely
/// the runs whose ending was previously guessed at.
///
/// The declaration ends the run synchronously the instant it is accepted
/// (`completion::run_done_declaration` finalizes it at submit, no turn
/// boundary needed) — the worker gets no turn after the call commits, not
/// even to see the response. It must therefore come *after* the push, as
/// the very last tool call of the run: declaring first would end the run
/// before the push ever happens (see [`pr_terminal_directive`](super::pr_terminal_directive)). And not
/// declaring is no shortcut to being left alone: the wording states the
/// real consequence — held, then asked, then failed visibly, never
/// quietly successful.
///
/// `conflict_resolution` is true when this prompt also carries a
/// conflict-resolution merge-correctness gate (Bazel or non-Bazel). That
/// gate is an absolute compile-or-do-not-push stop and never receives the
/// unattributable-failure exception; the closing paragraph here must not
/// read as overriding it.
/// `standard_worker` is true when
/// [`crate::worker_setup::worker_kind_for_execution`] maps this execution to
/// [`crate::worker_setup::WorkerKind::Standard`]. Question flags
/// (`--question` / `--explanation`) and the pointer to the generated-rules
/// writing contract are Standard-only: that contract lives in Standard
/// workers' rules, and Reviewer / Triage / AnswerAgent / ReviewGuide
/// workers cannot file those questions. Non-standard fallbacks of this
/// generic composer (a PrReview without a PR URL, an AutomationTriage
/// without an automation row) still get `propose done`.
fn run_done_directive(params: &RunDoneParams<'_>) -> String {
    let conflict_resolution = params.conflict_resolution;
    let bazel_workspace = params.bazel_workspace;
    let supports_prerequisite_wait = execution_kind_supports_prerequisite_wait(params.execution_kind);
    let outcomes_syntax = if supports_prerequisite_wait {
        "<delivered|no-changes-needed|blocked|waiting-prerequisites>"
    } else {
        "<delivered|no-changes-needed|blocked>"
    };
    let ends_run_outcomes = if supports_prerequisite_wait {
        "**An accepted `delivered`, `blocked`, or `waiting-prerequisites` declaration ends your run**"
    } else {
        "**An accepted `delivered` or `blocked` declaration ends your run**"
    };
    let boss = boss_engine_worker_bin::WORKER_BOSS_INVOCATION;
    let terminal_done_sentence = if supports_prerequisite_wait {
        format!(
            "Only `{boss} propose done --outcome blocked` or `--outcome waiting-prerequisites` ends the \
             run and releases the slot and lease. `blocked` parks the row for a human; `waiting-prerequisites` \
             resumes automatically after recorded prerequisites settle."
        )
    } else {
        format!(
            "Only `{boss} propose done --outcome blocked` ends the \
             run, releases the slot and lease, and parks the row for a human."
        )
    };
    let blocked_file = "Put the blocker reason in this call's `--summary`";
    let blocked_while_continuing = format!("`{boss} propose blocked --reason \"...\"` alone records");
    let gate_exception = run_done_gate_exception(conflict_resolution, bazel_workspace);
    format!(
        "\n## Declaring your run finished\n\n\
     When your run is over, say so — as the ABSOLUTE LAST thing you do:\n\n\
     ```\n\
     {boss} propose done --outcome {outcomes_syntax} --summary \"<one line>\"\n\
     ```\n\n\
     {ends_run_outcomes} — the engine tears your pane \
     down, with no turn after it, not even to see the response. Finish every other thing first, \
     including opening or updating the PR for delivery; blockers do not require a push.\n\n\
     Pick the outcome that is true:\n\n\
     - `delivered` — the deliverable exists (you opened or pushed to the PR, wrote the review, \
     posted the reply). If you closed the bound PR as superseded with approval, also pass \
     `--superseded-by <PR>` (URL, `owner/repo#N`, `#N`, or PR number) so the engine records \
     a non-merged completion instead of treating the closed PR as a failure.\n\
     - `no-changes-needed` — you verified there was nothing to produce. End your turn after submitting; \
     the engine checks command evidence at that boundary. If refused, verify again and redeclare.\n\
     - `blocked` — a genuine external blocker or mandated approval stop prevents delivery. This fails \
     the execution, releases its resources, and records the explanation on the task; it does not \
     park a live worker or automatically retry the same attempt. Fix recoverable failures first. \
     Never relax a repository check without approval. Include the exact failed command, missing \
     credential, or decision needed in the summary. {blocked_file} so the blocker itself is \
     recorded, not just the fact that you stopped.\n\n\
     \
     {gate_exception}\n\n\
     To flag a concern while continuing, {blocked_while_continuing} the blocker and pauses the \
     nudge loop; it does NOT end the run, but stopping with it unresolved records the run as blocked. {terminal_done_sentence}\n\n\
     If a failed infrastructure command prevents required verification, write its exact `command`, \
     nonzero `exit_code`, and error `output` (the tail of a long log) to JSON and pass \
     `--blocked-command-evidence-file <path>` to the blocked declaration. Merge-queue verification \
     and review-confirmation gates accept this terminal blocker without claiming recovery or \
     approving findings. Blocked decision requests, including splits and prerequisites, do not \
     require successful queue verification. Completion claims still require all evidence.\n\n\
     If you simply stop without declaring, you are not left alone: the engine holds the run open \
     while it can see you working, then asks you once whether you are finished, then fails the attempt \
     with a visible diagnostic. That is worse for you and for the human than \
     one command.\n"
    )
}

/// Standard, kind-gated `## Declaring your run finished` section: lists only the outcomes, flags, question types, and
/// build-gate exception applicable to `params.execution_kind`, pointing to the
/// long-form question contract and file-count protocol in the worker rules.
///
/// Must keep every invariant documented on [`run_done_directive`]: the
/// delivery declarations come after the push, blockers go in `--summary`,
/// and question flags are Standard-only.
fn run_done_directive_slim(params: &RunDoneParams<'_>) -> String {
    let boss = boss_engine_worker_bin::WORKER_BOSS_INVOCATION;
    let kind_str = params.execution_kind.as_str();
    let has_bound_pr = execution_kind_has_bound_pr(kind_str, params.existing_pr_url);
    let supports_no_op = execution_kind_supports_no_op_outcome(kind_str, has_bound_pr);
    let supports_multiple_choice = execution_kind_supports_multiple_choice_questions(kind_str);
    let supports_prerequisites = execution_kind_supports_prerequisite_questions(kind_str);
    let supports_file_count = execution_kind_supports_file_count_protocol(kind_str);
    let has_build_gate = execution_kind_has_build_gate(kind_str);

    let supports_prerequisite_wait = execution_kind_supports_prerequisite_wait(params.execution_kind);
    let outcomes_syntax = match (supports_no_op, supports_prerequisite_wait) {
        (true, true) => "<delivered|no-changes-needed|blocked|waiting-prerequisites>",
        (false, true) => "<delivered|blocked|waiting-prerequisites>",
        (true, false) => "<delivered|no-changes-needed|blocked>",
        (false, false) => "<delivered|blocked>",
    };
    let prerequisite_wait_pointer = if supports_prerequisite_wait {
        "If recorded prerequisite edges are unsettled, use `--outcome waiting-prerequisites`: this ends the attempt, preserves the checkout, and resumes automatically after all prerequisites settle. Missing edges require a structured link/create prerequisite question instead.\n\n"
    } else {
        ""
    };
    let blocked_file = "Put the blocker reason in this call's `--summary`";
    let blocked_while_continuing = format!("`{boss} propose blocked --reason \"...\"` alone records");
    let delivered_example = match params.execution_kind {
        ExecutionKind::CiRemediation => "you completed the CI remediation",
        ExecutionKind::ProductDesign => "you completed the assigned work",
        _ => "you opened or pushed to the PR",
    };
    let superseded_clause = if has_bound_pr {
        " If you closed the bound PR as superseded with approval, also pass `--superseded-by <PR>` \
         (URL, `owner/repo#N`, `#N`, or PR number) so the engine records a non-merged completion \
         instead of treating the closed PR as a failure. To request that approval first, declare \
         `--outcome blocked --answer-type yes-no --superseded-by <PR>` with `--question` and \
         `--explanation-file`."
    } else {
        ""
    };
    let no_op_bullet = if supports_no_op {
        "- `no-changes-needed` — you verified there was nothing to produce (follow \"Empty diff and no-changes-needed\" in the worker rules).\n"
    } else {
        ""
    };

    let mut question_types = vec!["Yes/No (`--answer-type yes-no`)"];
    if supports_multiple_choice {
        question_types.push("multiple-choice (`--answer-type multiple-choice`)");
    }
    if supports_prerequisites {
        question_types.push("prerequisite tasks (`create-prerequisite-task` / `link-prerequisite-task`)");
    }
    let question_pointer = format!(
        "When delivery requires a human decision ({}), attach one question to that blocked declaration \
         following the \"Write questions for someone arriving cold\" section in the worker rules (check \
         for an existing `## Recorded answer` before asking).\n\n",
        question_types.join(", "),
    );
    let file_count_pointer = if supports_file_count {
        "If the change would exceed the `change/file-count` limit (or an earlier approved bound), stop \
         adding scope and follow the \"Exceeding the `change/file-count` limit\" section in the worker rules.\n\n"
    } else {
        ""
    };
    let gate_exception = if has_build_gate {
        format!(
            "{}\n\n",
            run_done_gate_exception_slim(params.conflict_resolution, params.bazel_workspace)
        )
    } else {
        String::new()
    };
    let ends_run_outcomes = if supports_prerequisite_wait {
        "**An accepted `delivered`, `blocked`, or `waiting-prerequisites` declaration ends your run**"
    } else {
        "**An accepted `delivered` or `blocked` declaration ends your run**"
    };
    let terminal_done_sentence = if supports_prerequisite_wait {
        format!(
            "Only `{boss} propose done --outcome blocked` or `--outcome waiting-prerequisites` ends the \
             run and releases the slot and lease. `blocked` parks the row for a human; `waiting-prerequisites` \
             resumes automatically after recorded prerequisites settle."
        )
    } else {
        format!(
            "Only `{boss} propose done --outcome blocked` ends the \
             run, releases the slot and lease, and parks the row for a human."
        )
    };

    format!(
        "\n## Declaring your run finished\n\n\
         When your run is over, say so — as the ABSOLUTE LAST thing you do:\n\n\
         ```\n\
         {boss} propose done --outcome {outcomes_syntax} --summary \"<one line>\"\n\
         ```\n\n\
         {ends_run_outcomes} — the engine tears your \
         pane down immediately, with no turn after it, not even to see the response. Finish every \
         other thing first, including opening or updating the PR; PR creation/update still gives you a \
         turn to declare. Push code before declaring delivered; a blocked declaration needs no push.\n\n\
         Pick the outcome that is true:\n\n\
         - `delivered` — the deliverable exists ({delivered_example}).{superseded_clause}\n\
         {no_op_bullet}\
         - `blocked` — a genuine external blocker or mandated approval stop prevents delivery. This \
         fails the execution, releases its resources, and records the explanation on the task; it does \
         not park a live worker or automatically retry the same attempt. Fix recoverable failures \
         first. Include the exact failed command, missing credential, or decision needed in the \
         summary. {blocked_file} so the blocker itself is recorded, not just the fact that you stopped.\n\n\
         {prerequisite_wait_pointer}\
         {question_pointer}\
         {file_count_pointer}\
         {gate_exception}\
         To flag a concern while continuing, {blocked_while_continuing} the blocker and pauses the \
         nudge loop; it does NOT end the run, but stopping with it unresolved records the run as blocked. {terminal_done_sentence}\n\n\
     If a failed infrastructure command prevents required verification, write its exact `command`, \
     nonzero `exit_code`, and error `output` (the tail of a long log) to JSON and pass \
     `--blocked-command-evidence-file <path>` to the blocked declaration. Merge-queue verification \
     and review-confirmation gates accept this terminal blocker without claiming recovery or \
     approving findings. Blocked decision requests, including splits and prerequisites, do not \
     require successful queue verification. Completion claims still require all evidence.\n\n\
         If you simply stop without declaring, you are not left alone: the engine holds the run open \
         while it can see you working, then asks you once whether you are finished, then fails the \
         attempt with a visible diagnostic. That is worse for you and for the human than one command.\n"
    )
}
