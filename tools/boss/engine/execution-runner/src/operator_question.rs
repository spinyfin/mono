//! Worker-facing writing contract for the existing question/explanation fields.

pub(crate) const GUIDANCE: &str = r#"
## Write questions for someone arriving cold

Assume the repo owner has not seen the PR, review, code, or your run. Use everyday words: state in plain language what the owner would physically do (which file, which machines, which command, or which decision) and what happens under each answer; no internal symbols, no internal jargon ("rollout", "workspace-only permissions", "operator"), types, file names, API names, review jargon, execution ids (`exec_…`), task ids (`task_…` / `T<n>`), or links in the question, option labels, or decision text (Context/Yes/No/Recommendation). Keep technical evidence reachable in a separate Details section, not mixed into the decision. Questions containing execution ids or task ids in user-facing text are rejected.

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

An answer is a decision, never a task for the repo owner. Do not ask them to change the board (delete, archive, start or move a row, remove a dependency) or to run a command, and do not word an option as the repo owner promising to act: an option label that speaks as "I" is refused. Each answer names what the engine or the next worker does when it is picked.

Before submitting, read only Context, Question, the two options (Yes and No), and Recommendation. Can someone who has never seen the work decide what each button will do? If not, rewrite those parts yourself. This writing contract does not change when a question is warranted or grant permission to bypass checks.
"#;
