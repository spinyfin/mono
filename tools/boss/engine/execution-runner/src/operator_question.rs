//! Worker-facing writing contract for the existing question/explanation fields.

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
