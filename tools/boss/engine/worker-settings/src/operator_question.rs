//! Worker-facing writing contract for the existing question/explanation fields.

use crate::prompt_fragments::{
    execution_kind_supports_file_count_protocol, execution_kind_supports_multiple_choice_questions,
    execution_kind_supports_prerequisite_questions,
};

/// Prompt section listing open owner questions on the same PR or parent chain
/// that this run may reuse with `--same-as`. Empty when there are none.
pub fn related_open_questions_block(questions: &[boss_protocol::OperatorQuestionRecord]) -> String {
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

/// Kind-gated question-writing contract and command templates. Holds the single long form of every question type the
/// execution kind can use so the brief's done-declaration section only carries
/// concise pointers.
pub fn render_slim_guidance(execution_kind: &str, boss: &str) -> String {
    let supports_multiple_choice = execution_kind_supports_multiple_choice_questions(execution_kind);
    let supports_prerequisites = execution_kind_supports_prerequisite_questions(execution_kind);
    let supports_file_count = execution_kind_supports_file_count_protocol(execution_kind);

    let mut out = format!(
        "\n## Write questions for someone arriving cold\n\
         \n\
         Assume the repo owner has not seen the PR, review, code, or your run. Use everyday words: \
         no internal symbols, types, API names, review jargon, execution ids (`exec_…`), task ids (`task_…` / `T<n>`), or links in the question or \
         option meanings. Keep technical evidence reachable in a separate `Details:` section, not mixed \
         into the decision. Questions containing execution ids or task ids in user-facing text are rejected. You may name specific filenames, host names, and commands needed to describe a genuinely human-only external action, but do not put unrelated code file paths in those fields.\n\
         An answer is a decision, never manual board work for the repo owner. Do not ask them to make board changes the engine supports or run a board command. Do not word an option as the repo owner promising to act: an option label that speaks as \"I\" is refused.\n\
         When the prompt lists open owner questions, reuse the same decision with `--same-as <id>` and keep the answer options compatible. Only listed questions can be reused; a question that binds board actions, or one you asked yourself, cannot.\n\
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
         A blocked declaration with no question asks the repo owner for direction. Add \
         `--temporary-failure` only when the blocker was temporary (an outage, a flaky host) and running \
         again unchanged could succeed; only then does the card offer a plain re-run.\n\
         \n\
         ### Not yet: wait for human confirmation\n\
         \n\
         When Yes proceeds now and No waits for a person to confirm a named condition, use \
         `--answer-type yes-no-wait --question \"Proceed now?\" --prerequisite-name \"Confirm the maintenance window\" \
         --prerequisite-brief \"Confirm that the maintenance window is open.\"` on the blocked done declaration, \
         with `--explanation-file` and the Context / Yes / No / Recommendation / Details format below. \
         Name the exact condition and how a person confirms it in the description. No creates one human-driven \
         prerequisite in the same project and product, closes the question, and waits without starting a worker. \
         Completing the prerequisite with a summary releases the original through its dependency. Yes proceeds now. \
         Supply the name and description as structured flags: the engine never derives a condition from prose. \
         Do not use plain yes-no for not-yet decisions, poll, sleep, or repeatedly ask the same question. \
         The default-on human_prerequisite_answers flag is checked when answered; OFF restores restart on No, \
         even for open questions, but does not remove gates already created.\n\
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
        let limit = boss_protocol::MONO_PR_FILE_LIMIT;
        let overage_min = limit + 1;
        let overage_max = boss_protocol::FileCountBypassSpec::small_overage_max_files(limit);
        out.push_str(&format!(
            "\n### Exceeding the `change/file-count` limit (Split vs Bypass limit)\n\
             \n\
             Estimate the file count early from the target repo's documented per-change costs (not the \
             number of deliverables); check the footprint once the shape is clear and again before \
             final validation. When the change would exceed the `change/file-count` limit, stop adding \
             scope. A mechanical refactor the target repo documents (moving files, a crate extraction, \
             a coordinated rename, with no behaviour change) may exceed the limit: put \
             `BYPASS_CHANGE_FILE_COUNT=Mechanical refactor: <what moved>` in the commit description \
             without asking, and say so in the PR body. Content changes beyond what the move needs do \
             not qualify and go in their own PR. Never choose a worse permanent source layout, API, or \
             abstraction to fit the limit. Feature work still splits through the proposal below (do \
             not file a plain blocker, plain Yes/No, or `followup-task`):\n\
             \n\
             ```\n\
             {boss} propose done --outcome blocked --summary \"<blocker>\" --answer-type create-prerequisite-task --prerequisite-name \"<first PR title>\" --prerequisite-brief \"<self-contained description of that first PR>\" --file-count <n> --file-count-limit <limit> --explanation-file /tmp/explanation.txt\n\
             ```\n\
             \n\
             A PR whose cumulative non-deleted file count against its base is over the limit but at most \
             `ceil(limit * 1.1)` ({overage_min}–{overage_max} files when the limit is {limit}) is allowed without a split or owner \
             question, for first implementations and revisions alike. Report the count through the same \
             proposal; the engine records the allowance and returns the exact \
             `BYPASS_CHANGE_FILE_COUNT` directive line to put in the commit description before pushing, \
             then declare `delivered`. The allowance is not planning budget: estimate early and split \
             before building, and a revision that grows an allowed PR past the band takes the split \
             path. Without an owner answer, a worker may apply that engine-returned small-overage \
             directive (for the recorded count and PR) or a mechanical-refactor directive as above.\n\
             \n\
             With a named first PR, the proposal above automatically creates the prerequisite and waits. Use `Context:`, `Recommendation:` and optional `Details:` for that auto-split explanation, without option sections. Far-over changes always split. Only when `files <= ceil(limit * 1.2)` (within 20% of the limit) and the split is clunky, add `--split-clunky-reason \"<why the split is clunky>\"` to request Split / Bypass limit.\n\
             When no coherent split exists, omit `--prerequisite-name` and `--prerequisite-brief`, still pass `--file-count` / `--file-count-limit`, and use `Context:`, `Why no split:`, `Yes:`, `No:`, `Recommendation:` and optional `Details:`. Explain why no split works; Yes authorizes the exception and No resumes finding a coherent split.\n\
             For the clunky-split question only, this is not a Yes/No question: the card shows buttons named **Split** and **Bypass \
             limit**, and the engine words the question and owns those labels. Replace `Yes:` and \
             `No:` with `Split:` and `Bypass limit:` in the order `Context`, `Split`, `Bypass limit`, \
             `Recommendation`, `Details` (`--explanation` is refused if it still uses `Yes:` / `No:`). \
             Never write \"Yes\" or \"No\" for these options. State the projected upper-bound file \
             count (`--file-count`), the limit, and what lands in this PR versus the prerequisite or \
             follow-up along capability boundaries. Recommend **Split** by default (`I recommend Split \
             because <one-line reason>`); recommend **Bypass limit** only for the unsplittable cases \
             named in the target repo's `CHECKS.yaml` (in spinyfin/mono, generated trees). Mechanical \
             refactors apply the bypass above instead of this question.\n\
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
                "\nThe cube push gate runs `checkleft run` for every revision push; do not run a separate pre-push pass. If addressing review pushes the \
                 PR's cumulative non-deleted count past the limit but not past `ceil(limit * 1.1)`, \
                 report the count through the same proposal and push with the engine-returned \
                 small-overage directive. A revision of a mechanical extraction that already carries a \
                 valid mechanical-refactor directive keeps that \
                 directive while the revision stays within the move; content beyond the move goes in \
                 its own PR. For other (non-mechanical) changes, past the allowance band, or with the \
                 kill switch off, stop adding scope, finish the in-scope work that fits, and report \
                 the proposed split through the same proposal, recommending Split; never silently grow \
                 the PR. An earlier approval or allowance covers only the file count it was given.\n",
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
