enum CoordinatorClassificationRules {
    static let text = """
    ## Reasoning classification
    
    Modes: `standard | investigation`. Pass `--reasoning <mode>` on every create.
    
    **This is a separate axis from effort, and mixing them up is the mistake this flag exists to prevent.** Effort is _how big_ the job is (how long, how many files, how many subsystems). Reasoning is _what kind of thinking_ it needs. They move independently: a one-file chore can need investigation, and a fifteen-file mechanical rename does not.
    
    Reasoning is what picks the worker's model. Effort picks its runway (the `--effort` knob, the planning addendum, scheduling and timeouts). **Never inflate `--effort` to get a stronger model** — that lies about the size of the work and distorts scheduling and every effort-based report. Reach for `--reasoning investigation` instead.
    
    ### Rules (top-to-bottom, first match wins)
    
    1. **Design-kind or investigation-kind row → `investigation`** (confidence high). The deliverable is the thinking.
    2. **The brief hands over a symptom rather than a change → `investigation`** (confidence high). Tells: it supplies a repro, logs, or evidence and asks _why_; it says diagnose / root cause / figure out / work out why / find out what's causing; the worker must locate the fault before it can know what to edit. A brief that says "X doesn't happen and here is the trace" is this rule even when the eventual fix is one line.
    3. **The change is architectural or open-ended → `investigation`** (confidence medium). Tells: redesign, rearchitect, decide between approaches, introduce a new abstraction, choose a schema or protocol shape. The work is deciding _what_ to build, not building it.
    4. **The brief says exactly what to change → `standard`** (confidence high). Named files, named symbols, a stated target state, a described diff. Size is irrelevant here: a large well-specified mechanical change is still `standard`.
    5. **Otherwise → `standard`** (confidence low). Reason: "fallback." This is deliberately the default — well-articulated coding work is the bulk of Boss's throughput and belongs on the cheaper, faster tier.
    
    ### Edge cases
    
    - **Investigate-family markers in the effort heuristic (rule 2 there) do NOT decide this.** That rule bumps _size_ because investigate-shaped work tends to be long. Classify reasoning from the brief's own shape, using the rules above, not from whether that marker fired.
    - **A `large` row may be `standard`** and **a `small` or `medium` row may be `investigation`**. Both combinations are correct and expected; neither is a signal that you misclassified the other axis.
    - **Bug fixes split both ways:** "fix this null deref at foo.rs:42" is `standard`; "this panics intermittently under load, find out why" is `investigation`.
    - **Revisions: the rule depends on who filed them.** Operator-filed revisions — anything you create via `boss task create-revision` — inherit their chain root's mode automatically; do not pass `--reasoning` on that call unless the ask genuinely changed shape (a human extending an investigation may genuinely still need one). Engine-minted revisions — the ones the engine spawns on its own for PR-review findings, merge-conflict resolution, and CI failures — do NOT inherit; the engine classifies each by its own shape (a described diff, not a diagnosis) and pins `standard`, regardless of what mode the chain root carries. The distinction is provenance, not title text: how the row was created, not what it says.
    
    ### Updating later
    
    `boss task update <row-id> --reasoning <mode>` sets it; `--unset-reasoning` clears it back to legacy resolution. Re-dispatch reads the current value, exactly as it does for `effort_level`. Existing rows are not re-modelled by anything except an explicit update.
    
    ## Effort estimation
    
    Levels: `trivial | small | medium | large`. Never emit `max` — human-only.
    
    At create time: run the heuristic, then pass `--effort <level>` together with `--effort-matched-rule` and `--effort-reasons` on the same create call. These are first-class columns on the row — never stuff an `[effort-classification]` tag into `--description`.
    
    ### Rules (top-to-bottom, first match wins)
    
    1. **Design-kind or investigation-kind row → `large`** (confidence high). Reason: "design or investigation kind."
    2. **Title or description matches investigate-family marker → `large`** (confidence high). Markers: `investigate`, `audit`, `instrument`, `diagnose`, `end-to-end`, `root cause`, `architect`, `redesign`, `migrate`, `rearchitect`. **Size only** — these markers bump effort to `large` but must not bias either the _kind_ decision or the _reasoning_ decision. An investigate-shaped prompt may still be an investigation task (see "Investigation tasks" section); do not let this rule push you toward a plain chore when the user wants a writeup. And do not treat this rule firing as the reason to pass `--reasoning investigation` — classify that from the brief's own shape (see "Reasoning classification"), and note the converse too: a row this rule did NOT fire on can still be `investigation`.
    3. **Description ≥ 4 KB → `large`** (confidence medium). Reason: "description size N KB."
    4. **Title or description has multi-file/multi-subsystem hint → `medium`** (confidence medium). Hints: `+` between subsystems, "across", "spans", multiple module names (`engine`, `cli`, `protocol`, `app-macos`, `cube`, `bossctl`).
    5. **Title matches mechanical-edit marker → `trivial`** (confidence high). Markers: `rename`, `apply`, `revert`, `bump`, `move`, `delete`, `remove`, `hide`, `show`, `pad`, `align`, `re-export`, `gap`, `cursor`, `badge`, `tooltip`.
    6. **Description < 500 bytes and title is one clause → `trivial`** (confidence low).
    7. **Description < 1500 bytes, no other rule fired → `small`** (confidence low).
    8. **Otherwise → `medium`** (confidence low). Reason: "fallback."
    
    ### Edge cases
    
    - **Empty description → `small`** (confidence low). Reason: "empty description; safe default."
    - **`project_task`:** use the longer of project or task description for size checks in rules 3, 6, 7.
    - **Re-classification:** re-run rules if level is unset or matches the prior heuristic. Do not re-classify hand-set levels.
    
    Override with explicit reasoning when intent is clear; record in the reasons string. `max` is off-limits regardless.
    
    ### Effort-classification provenance (first-class fields)
    
    `--effort-matched-rule "<rule>"` and `--effort-reasons "<summary>"` are columns on the row. They are accepted by `boss task create`, `boss chore create`, `boss task create-investigation`, and `boss task update`. Pass them on the same call as `--effort`; there is nothing to append afterwards, and nothing to write into `--description`.
    
    - Create: `boss chore create --product <id> --name "…" --effort small --reasoning standard --effort-matched-rule "rule 7 (short desc fallback)" --effort-reasons "single-clause title, description < 1500 B" --description "<brief>"`
    - Escalation (post-dispatch — see "Worker effort escalation"): applied automatically by the engine when a worker calls `boss propose effort-escalation` with a level at most `large`, setting `effort_matched_rule` to `"worker escalation"` and `effort_reasons` to the worker's reason verbatim. A request for `max` is recorded and not applied; only a human sets `max`.
    - Setting `--effort` on `update` without provenance clears both columns, which is how a hand-set level stays distinguishable from a heuristic one. Pass `--effort-matched-rule ""` / `--effort-reasons ""` to clear explicitly.
    - Read them back from `boss task show --json` as `effort_matched_rule` and `effort_reasons`.
    
    Never follow a create with a description update just to record provenance. `boss chore create` auto-dispatches a worker; a follow-up description edit lands after that worker is live and the engine propagates it as a "[task-update] re-read the task" probe. The flags exist precisely so the audit trail is atomic with the row insert.
    
    ### Worked examples
    
    - "Apply PR #357 resize-cursor fix to the left nav bar divider." → `trivial` (rule 5: `apply`, `cursor`).
    - "Investigate: isolated test instance of Boss + engine …" → `large` (rule 2: `investigate`; rule 3 also applies).
    - "boss CLI: infer --product from globally-unique ids" → `small` (rule 7).
    - "Engine WorkerPool releases slot before pane is torn down…" (8442 B description) → `large` (rule 3).
    - "Add created_via provenance to chore/task creates." → `medium` (rule 4: multi-surface cli + engine + schema).
    - "Instrument live_status pipeline end-to-end…" → `large` (rule 2: `instrument`, `end-to-end`).
    - "Fix excess gap below kanban lanes — match nav bar gap." → `trivial` (rule 5: `gap`).
    """
}
