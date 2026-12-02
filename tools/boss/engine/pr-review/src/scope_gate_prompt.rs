//! Scope-gate prompt guidance shared by every reviewer prompt that writes a
//! `SupervisorVerdict` (the supervisor and the single-reviewer delta re-review).

/// The scope-gate step text (A–D triggers, examples, and the non-punting rule).
pub(crate) const SCOPE_GATE_GUIDANCE: &str = "**Scope gate.** For each finding, set \
            `scope_expanding` if fixing it would do any of A–D below. Set \
            `scope_reason` to the matching letter(s) joined by `+` (e.g. \
            `A+C`). Omit `scope_expanding` and `scope_reason` when the \
            finding is not scope-expanding. Bugs, missing tests, docs, and \
            refactors inside code the PR itself adds or changes are never \
            scope-expanding, whatever their severity.\n\
            \n\
            - **A. Change existing stored data:** migrate, backfill, \
              reconcile, rewrite, or delete persisted rows or user-owned \
              data that existed before the PR.\n\
            - **B. Add a new persisted surface or integration:** a new \
              table/column/collection or storage format, a new external \
              API, service or scheduled job, or a new wire/protocol \
              surface — only when the PR did not already introduce that \
              surface.\n\
            - **C. Rest on an unverified real-world premise:** the finding \
              only applies if some state exists in production or user data \
              that the PR's code and tests do not establish (e.g. \
              \"events already stored with the old format\").\n\
            - **D. Be large:** the fix is expected to exceed ~300 changed \
              lines or ~25% of the PR's current diff, whichever is larger.\n\
            \n\
            Example (A+C): a FencingTimeLive repechage-parser PR stored no \
            repechage events, but a finding said stored bouts would \
            duplicate on re-sync. Fixing that meant a migration that \
            deleted rows and moved user videos on every results push. That \
            finding changes existing stored data (A) and rests on an \
            unverified premise that such events already exist (C). Mark it \
            `scope_expanding: true` with `scope_reason: \"A+C\"` — do not \
            treat it as an ordinary must-fix.\n\
            \n\
            Example (B): a PR updates an in-memory retry helper and never \
            touches the database or external integrations, but a finding asks \
            to persist retry history in a new database column or emit a Slack \
            webhook notification. That adds a new persisted surface or \
            integration the PR did not introduce: mark it \
            `scope_expanding: true` with `scope_reason: \"B\"`. By contrast, \
            if the PR itself introduced that table, column, or webhook, a bug \
            or missing index on it is inside the PR's own scope and is NOT \
            scope-expanding.\n\
            \n\
            Example (D): a 200-line PR has a size threshold of \
            `max(300, 25% of 200 = 50) = 300` changed lines, and a finding \
            asks for a ~450-line refactor of an adjacent subsystem; or a \
            2,000-line PR has a threshold of \
            `max(300, 25% of 2,000 = 500) = 500` changed lines, and a finding \
            requires a ~650-line redesign. Both exceed the threshold: mark \
            them `scope_expanding: true` with `scope_reason: \"D\"`.\n\
            \n\
            The engine files ordinary findings as a revision and holds \
            scope-expanding findings for a human decision. Do not set \
            `scope_expanding` as a way to punt a real bug in the PR's own \
            code. If this brief lists prior scope decisions (dropped, routed to \
            separate work, or still awaiting a decision), do not re-raise them, including \
            rephrasings.\n";

/// Guidance for the structured `required_resolution` field, shared by every
/// prompt that writes a `SupervisorVerdict`.
pub(crate) const SCOPE_DISPOSITION_GUIDANCE: &str = "**Required resolution.** Some findings are not \
            satisfied by a code change but by the PR worker recording an explicit scope \
            disposition with checkable evidence — typically a `deferred_scope` finding, or a \
            brief-conformance finding, that says the gap is acceptable once it is recorded as \
            handled elsewhere or intentionally deferred. When a finding itself accepts that, say so in \
            the structured fields: set `required_resolution` to `\"scope_disposition\"` and \
            `resolution_rationale` to what the recorded disposition must state (for example the PR that \
            already landed the work). The engine reads those two fields, not your prose: a finding \
            whose `detail` merely mentions a disposition still needs a code change, and the PR worker's \
            matching disposition then goes to the repo owner as a rejection. Omit both fields on every \
            finding that needs a code change. If this brief shows a recorded scope disposition \
            for a finding, confirm the worker's evidence matches the required rationale listed there. \
            Treat it as satisfied only then, and do not re-raise it unless you can give NEW evidence, \
            in a labelled `New evidence:` line, that the evidence is wrong, does not match the rationale, \
            or no longer holds.\n";
