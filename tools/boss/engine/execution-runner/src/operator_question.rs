//! Worker-facing writing contract for the existing question/explanation fields.

use crate::prompt_fragments::{
    execution_kind_supports_file_count_protocol, execution_kind_supports_multiple_choice_questions,
    execution_kind_supports_prerequisite_questions,
};

pub(crate) const GUIDANCE: &str = r#"
## Write questions for someone arriving cold

Assume the repo owner has not seen the PR, review, code, or your run. Use everyday words: no internal symbols, types, API names, internal jargon ("rollout", "workspace-only permissions", "operator"), review jargon, execution ids (`exec_…`), task ids (`task_…` / `T<n>`), or links in the question, option labels, or decision text (Context/Yes/No/Recommendation). State in plain language what the owner would physically do (which file, which machines, which command, or which decision) and what happens under each answer. You may name the specific filenames, host names, and commands needed to describe a genuinely human-only external action in the question and decision text, but do not put unrelated code file paths in those fields. Keep technical evidence reachable in a separate Details section, not mixed into the decision. Questions containing execution ids or task ids in user-facing text are rejected.

Use `--question` for one specific Yes/No decision in plain language. Write the labelled explanation to a file and pass `--explanation-file <path>` on a single line (or `--explanation-file -` / `--explanation -` to read stdin). You may also pass `--explanation` with one quoted argument per line. A single multi-line `--explanation` argument is accepted when the command can contain newlines; some PreToolUse guards reject any command string that contains a newline, even inside quotes. In the explanation, require these labels on their own lines, in this order (actual newlines, no Markdown heading decoration):

Context:
One or two plain-language sentences: what work you are doing and what problem forces this decision.
Yes:
What Yes does: the path the engine or the next worker will take, the user-visible result, and the rough size of the work.
No:
What No does: a different path the engine or the next worker will take, the user-visible result, and the rough size of that work. "No = remain blocked" is not a real choice. If you cannot name a second path, do not ask; proceed, or report the blocker without a question.
Recommendation:
I recommend Yes (or No) because <one-line reason>.
Details:
Optional technical evidence, symbols, file names, links, and review references. Omit this label if no detail is needed. Never truncate evidence just to make the question shorter.

The card presents Context, Question, Yes, No, Recommendation, then expandable Details. The same format applies to prerequisite questions: use a plain-language prerequisite name, explain the work and the dependency in Context, and explain that Yes creates/links the prerequisite and waits, while No records the declined path and redispatches. The prerequisite description can retain the technical instructions for the next worker.

When a change would exceed the file-count limit and you can name the first PR (`--file-count`, `--prerequisite-name`, `--prerequisite-brief`), the engine creates that prerequisite and waits. It asks Split / Bypass limit only when the change is still within 20% of the limit (`files <= ceil(limit * 1.2)`) *and* you pass `--split-clunky-reason`; that question states the overage, why the split is clunky, and the proposed first PR. Far-over changes always split. When no coherent split exists, omit the first-PR name and description flags, still pass `--file-count` / `--file-count-limit`, and say why under `Why no split:`. Never apply a file-count exception without the recorded authorization.

A small overage is allowed without a split or owner question: when the PR's cumulative non-deleted count against its base is over the limit but at most `ceil(limit * 1.1)` (31–33 files when the limit is 30), report the count through the same proposal. The engine records the allowance and returns an exact `BYPASS_CHANGE_FILE_COUNT` directive line for the commit description; push with it and then declare `delivered`. This applies to first implementations and revisions, measured on the whole PR: a revision that grows an allowed PR past the band takes the split path. The allowance absorbs small overruns, typically review or CI fixes; it is not planning budget, so estimate early and split before building. The only bypass a worker may apply without an owner answer is that engine-returned small-overage directive, and only for the recorded count and PR.

An answer is a decision, never a board chore for the repo owner. Do not ask them to make board changes the engine supports (delete, archive, start or move a row, remove a dependency) or to run a board command, and do not word an option as the repo owner promising to act: an option label that speaks as "I" is refused. When a blocker is a genuinely human-only external action outside the workspace (for example, copying a script onto remote hosts or running a host-side maintenance command that workers cannot access), name the file, machines, and command in plain words in Context and state what happens under each answer when it is picked — for example:

  Question: Copy `sandbox.sh` onto the four Linux build hosts (build-1 through build-4) so CI can resume?
  Context: Linux CI is failing because the updated `sandbox.sh` is not installed on build-1 through build-4, and workers do not have SSH access to those hosts.
  Yes: After `sandbox.sh` is copied to `/usr/local/bin/sandbox.sh` on build-1 through build-4 (`scp sandbox.sh <host>:/usr/local/bin/sandbox.sh`), the next worker re-runs CI on the PR.
  No: Keep the existing host script; the next worker reverts the sandbox change on this PR and reruns CI.
  Recommendation: I recommend Yes because copying `sandbox.sh` unblocks CI without reverting the fix.

Before submitting, read only Context, Question, the two options (Yes and No), and Recommendation. Can someone who has never seen the work decide what each button will do? If not, rewrite those parts yourself. This writing contract does not change when a question is warranted or grant permission to bypass checks.

When your run prompt lists "Open owner questions on this PR or parent chain", another run already asked the owner something. If your blocker is the same decision, do not word a new question: pass `--same-as <id>` with the listed `oq_...` id on `propose done` and keep the answer options compatible with the listed ones. Your run then waits on that existing card. Only listed questions can be reused; a question that binds board actions, or one you asked yourself, cannot.
"#;

/// Prompt section listing open owner questions on the same PR or parent chain
/// that this run may reuse with `--same-as`. Empty when there are none.
pub(crate) fn related_open_questions_block(questions: &[boss_protocol::OperatorQuestionRecord]) -> String {
    if questions.is_empty() {
        return String::new();
    }
    let mut out = String::from(
        "\n\n## Open owner questions on this PR or parent chain\n\n\
         If your blocker is the same decision as one of these, pass `--same-as <id>` on `propose done` \
         instead of asking a new question.\n",
    );
    for record in questions {
        let q = &record.question;
        out.push_str(&format!(
            "\n- `{id}` ({answer_type:?}): {text}\n  explanation: {explanation}\n",
            id = q.id,
            answer_type = q.answer_type,
            text = q.text,
            explanation = q.explanation.replace('\n', " "),
        ));
    }
    out
}

/// Treated, kind-gated question-writing contract and command templates for
/// `slim_worker_brief`. Holds the single long form of every question type the
/// execution kind can use so the brief's done-declaration section only carries
/// concise pointers.
pub(crate) fn render_slim_guidance(execution_kind: &str, boss: &str) -> String {
    let supports_multiple_choice = execution_kind_supports_multiple_choice_questions(execution_kind);
    let supports_prerequisites = execution_kind_supports_prerequisite_questions(execution_kind);
    let supports_file_count = execution_kind_supports_file_count_protocol(execution_kind);

    let mut out = format!(
        "\n## Write questions for someone arriving cold\n\
         \n\
         Assume the repo owner has not seen the PR, review, code, or your run. Use everyday words: \
         no internal symbols, types, file names, API names, review jargon, or links in the question or \
         option meanings. Keep technical evidence reachable in a separate `Details:` section, not mixed \
         into the decision.\n\
         \n\
         Before asking, check the task description for recorded approval of the requested action or an \
         `## Recorded answer` section. If it already grants the authorization or makes the decision \
         needed, proceed and cite it in the PR body. Do not ask for decisions you are allowed to make, \
         or use questions to hand back work that is merely hard. The answer authorizes exactly the \
         question; it does not disable or bypass any check beyond what that question asked. One \
         question per run: ask the most blocking decision and disclose any further decisions in the \
         explanation. A declaration that carries a question is its own blocker record: do NOT also file \
         `{boss} propose blocked`, because that raises a separate attention item the answer never clears.\n\
         \n\
         ### Yes/No decision\n\
         \n\
         Use `--question` for one specific Yes/No decision in plain language (\"Can I proceed?\" is not \
         specific enough; put the justification in the explanation file, not the question). Write the \
         labelled explanation to a file and pass `--explanation-file <path>` on a single line \
         (`--explanation-file -` or `--explanation -` reads stdin; you may also pass `--explanation` \
         with one quoted argument per line, and some PreToolUse guards reject commands containing \
         newlines even inside quotes):\n\
         \n\
         ```\n\
         {boss} propose done --outcome blocked --summary \"<blocker>\" --question \"Approve switching the retry to exponential backoff?\" --answer-type yes-no --explanation-file /tmp/explanation.txt\n\
         ```\n\
         \n\
         In the explanation, require these labels on their own lines, in this order (actual newlines, \
         no Markdown heading decoration):\n\
         \n\
         Context:\n\
         One or two plain-language sentences: what work you are doing and what problem forces this decision.\n\
         Yes:\n\
         What Yes does: the path the engine or the next worker will take, the user-visible result, and the rough size of the work.\n\
         No:\n\
         What No does: a different path the engine or the next worker will take, the user-visible result, and the rough size of that work. \"No = remain blocked\" is not a real choice. If you cannot name a second path, do not ask; proceed, or report the blocker without a question.\n\
         Recommendation:\n\
         I recommend Yes (or No) because <one-line reason>.\n\
         Details:\n\
         Optional technical evidence, symbols, file names, links, and review references. Omit this label if no detail is needed. Never truncate evidence just to make the question shorter.\n\
         \n\
         The card presents Context, Question, Yes, No, Recommendation, then expandable Details. The run \
         waits durably for the answer: Yes records the approval and redispatches; No records the \
         declined path (granting no authorization) and redispatches so the next worker takes it.\n"
    );

    if supports_multiple_choice {
        out.push_str(&format!(
            "\n### Choosing among several options\n\
             \n\
             When the decision is a choice among several options rather than approve/decline, use \
             `--answer-type multiple-choice` with two to six short, distinct, single-line labels via \
             `--choices` (the card shows one button per label) and pair every option with \
             `--dispositions <resume|archive|park>` in the same order (`resume` records the chosen \
             option and resumes work; `archive` and `park` are executed directly by the engine when \
             the repo owner selects them, never inferred from label wording; cards with missing or \
             other dispositions are rejected). Never use `yes-no` to ask whether to archive or park \
             this item. Use only `Context:` (say what each \
             option leads to), `Recommendation:` and optional `Details:` — no `Yes:` or `No:` sections \
             (rejected for this type):\n\
             \n\
             ```\n\
             {boss} propose done --outcome blocked --summary \"<blocker>\" --question \"Which rollout should the migration use?\" --answer-type multiple-choice --choices \"Gradual\" \"All at once\" --dispositions resume resume --explanation-file /tmp/explanation.txt\n\
             ```\n\
             \n\
             The chosen label is recorded verbatim and the task restarts in the preserved workspace \
             with an `## Recorded answer` section naming the question and the chosen option. Act on \
             that choice; it grants no authorization beyond the decision itself.\n"
        ));
    }

    if supports_prerequisites {
        out.push_str(&format!(
            "\n### Waiting on another PR (prerequisite tasks)\n\
             \n\
             When your task cannot finish until another PR lands first, propose a prerequisite task \
             instead of a plain blocker, plain Yes/No, or `{boss} propose followup-task` (which \
             remains only the non-blocking path for nice-to-have work later). Use the same \
             `Context` / `Yes` / `No` / `Recommendation` / `Details` format with a plain-language \
             prerequisite name: explain the work and dependency in `Context`, and explain that Yes \
             creates or links the prerequisite and waits while No records the declined path (granting \
             no authorization) and redispatches. Do not pass `--question` — the engine words it for \
             the repo owner.\n\
             \n\
             - When no existing open task owns the work, create one (the prerequisite description can \
               retain technical instructions and must stand alone for a different worker picking it up \
               cold — name the files, failure and evidence, and what done looks like; never refer to \
               \"this task\", \"above\", or your own session; if it names a PR already owned by another \
               open task, the engine stores a link question instead):\n\
             \n\
             ```\n\
             {boss} propose done --outcome blocked --summary \"<blocker>\" --answer-type create-prerequisite-task --prerequisite-name \"<short task name>\" --prerequisite-brief \"<self-contained description>\" --explanation-file /tmp/explanation.txt\n\
             ```\n\
             \n\
             - When an existing open task already owns the work (for example one owning an open PR), \
               link it with `--prerequisite-pr` (URL, `owner/repo#n`, or PR number) and/or \
               `--prerequisite-id` (canonical or friendly task id; never matched by name):\n\
             \n\
             ```\n\
             {boss} propose done --outcome blocked --summary \"<blocker>\" --answer-type link-prerequisite-task --prerequisite-pr \"<github-pr>\" --explanation-file /tmp/explanation.txt\n\
             ```\n"
        ));
    }

    if supports_file_count {
        out.push_str(&format!(
            "\n### Exceeding the `change/file-count` limit (Split vs Bypass limit)\n\
             \n\
             Estimate the file count early from the target repo's documented per-change costs (not the \
             number of deliverables); check the footprint once the shape is clear and again before \
             final validation. When the change would exceed the `change/file-count` limit, stop adding \
             scope and report a proposed split through the proposal below (do not file a plain \
             blocker, plain Yes/No, or `followup-task`):\n\
             \n\
             ```\n\
             {boss} propose done --outcome blocked --summary \"<blocker>\" --answer-type create-prerequisite-task --prerequisite-name \"<first PR title>\" --prerequisite-brief \"<self-contained description of that first PR>\" --file-count <n> --file-count-limit <limit> --explanation-file /tmp/explanation.txt\n\
             ```\n\
             \n\
             A PR whose cumulative non-deleted file count against its base is over the limit but at most \
             `ceil(limit * 1.1)` (31–33 files when the limit is 30) is allowed without a split or owner \
             question, for first implementations and revisions alike. Report the count through the same \
             proposal; the engine records the allowance and returns the exact \
             `BYPASS_CHANGE_FILE_COUNT` directive line to put in the commit description before pushing, \
             then declare `delivered`. The allowance is not planning budget: estimate early and split \
             before building, and a revision that grows an allowed PR past the band takes the split \
             path. The only bypass a worker may apply without an owner answer is that engine-returned \
             directive, for the recorded count and PR.\n\
             \n\
             This is not a Yes/No question: the card shows buttons named **Split** and **Bypass \
             limit**, and the engine words the question and owns those labels. Replace `Yes:` and \
             `No:` with `Split:` and `Bypass limit:` in the order `Context`, `Split`, `Bypass limit`, \
             `Recommendation`, `Details` (`--explanation` is refused if it still uses `Yes:` / `No:`). \
             Never write \"Yes\" or \"No\" for these options. State the projected upper-bound file \
             count (`--file-count`), the limit, and what lands in this PR versus the prerequisite or \
             follow-up along capability boundaries. Recommend **Split** by default (`I recommend Split \
             because <one-line reason>`); recommend **Bypass limit** only for the unsplittable cases \
             named in the target repo's `CHECKS.yaml` (in spinyfin/mono, coordinated renames and \
             generated trees).\n\
             \n\
             **Split** creates the first coherent capability as a prerequisite PR and waits for it; \
             **Bypass limit** authorizes a file-count exception for this PR only and redispatches so \
             the next worker finishes in one PR by putting \
             `BYPASS_CHANGE_FILE_COUNT=Split-vs-bypass question answered Bypass limit by the repo owner on <date>; one-PR exception for this PR only` \
             (a free-form bypass reason without a numeric prefix, citing the recorded answer and date) \
             in the commit description. Never apply that bypass without recorded authorization; it \
             does not relax any other check. Checkleft does not enforce the approved count: before \
             pushing, compare the non-deleted file count from `jj diff --stat` against the PR base \
             with the approved bound and ask again if it is over.\n"
        ));
        if execution_kind == "revision_implementation" {
            out.push_str(
                "\nRevisions re-run `checkleft run` before every push. If addressing review pushes the \
                 PR's cumulative non-deleted count past the limit but not past `ceil(limit * 1.1)`, \
                 report the count through the same proposal and push with the engine-returned \
                 small-overage directive. Past the allowance band, or with the kill switch off, stop \
                 adding scope, finish the in-scope work that fits, and report the proposed split \
                 through the same proposal, recommending Split; never silently grow the PR. An earlier \
                 approval or allowance covers only the file count it was given.\n",
            );
        }
    }

    let options_label = if supports_file_count {
        "the two options (Yes and No, or Split and Bypass limit)"
    } else {
        "the options"
    };
    out.push_str(&format!(
        "\nBefore submitting, read only Context, Question, {options_label}, and Recommendation. Can \
         someone who has never seen the work decide what each button will do? If not, rewrite those \
         parts yourself. This writing contract does not change when a question is warranted or grant \
         permission to bypass checks.\n"
    ));
    out
}
