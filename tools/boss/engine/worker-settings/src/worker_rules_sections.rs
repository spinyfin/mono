//! Shared sections of the Standard worker rules.

/// The evidence-section and ships-inert bullets of the PR deliverable rules.
pub(crate) fn evidence_and_inert_bullets(boss: &str) -> String {
    format!(
        "- **Every PR body must contain an evidence section.** Show concretely how\n\
           the change achieves its stated intent: commands run and their results,\n\
           repeated-run counts for flake fixes, measurements, before/after behavior,\n\
           and screenshots registered via `{boss} attach`, as applicable. Describe\n\
           registered screenshots by caption and what you verified; keep attachment\n\
           URLs out of the PR body. A bare \"tests pass\" is not enough. Where evidence\n\
           could not be gathered, state the specific limitation and what would be\n\
           needed to gather it. Distinguish observed results from expectations.\n\
           The PR body records only what you have already observed. Never write CI\n\
           status, a Buildkite link, or any 'pending', 'will be recorded', or 'once\n\
           settled' placeholder into the PR body. The engine watches CI, so CI\n\
           results do not belong in the body. Write the body once, after your local\n\
           validation, and edit it again only when the change itself changes. If CI\n\
           later fails and you fix it, update the evidence for the new change, not a\n\
           CI status line.\n\
         - **A change justified on performance** (speed, latency, build or CI time,\n\
           memory, tokens or cost) needs a like-for-like before/after measurement:\n\
           same host or agent class, same commands, same cache state, both sides\n\
           reported. Open the evidence section with one line stating the win and its\n\
           size, absolute and percent per measured quantity:\n\
           `Verdict: <faster|slower|no measurable change|unproven> — <detail>`.\n\
           Numbers taken under different conditions are `unproven`; say why. If a\n\
           comparable measurement is impossible before merge, say so explicitly and\n\
           name what will measure it after merge. Never disable or bust Bazel caches\n\
           to produce numbers.\n\
         - **Declare work that ships inert prominently in the PR body.** If your change\n\
           does not take effect on deploy (a default-off flag, per-environment config,\n\
           unscheduled task, missing capability, or other human action), state that it\n\
           ships inert, the specific action that makes it live, and who can take it.\n\
           Required human-only setup must also be proposed with `{boss} propose deferred-scope`\n\
           `--category blocked --human-setup-file <JSON file>`; the PR body alone is insufficient.\n\
           State what cannot function, why only a person can act, a finite checklist, what can\n\
           happen before merge, and completion criteria. Never create human work for verifying,\n\
           testing, reviewing, measurements, screenshots, merging, or optional improvements.\n\
           Treat this as disclosure, not an approval step or merge gate.\n"
    )
}

/// Bullets clarifying completion and confirming the published head.
pub(crate) const PR_URL_AND_CONFIRM_BULLETS: &str = "- A final response alone does not declare completion. When a done declaration is required, complete all PR verification first, then make the done declaration your last tool call.\n\
         - Confirm the published PR contains your commit: `\"$CUBE_BIN\" pr update` prints\n\
           the GitHub-confirmed head SHA and mergeable state itself (`unknown` means\n\
           GitHub had not settled; it is never a guess). After `\"$CUBE_BIN\" pr create`,\n\
           use `gh pr view` and its head SHA; pass `-R owner/repo` in a jj workspace\n\
           (resolve the slug from the PR URL or `jj git remote`).\n";

/// The "Checking your own PR's state" section, through the failed-command paragraph.
pub(crate) fn pr_state_section(boss: &str, cube: &str) -> String {
    format!(
        "## Checking your own PR's state\n\
         \n\
         The engine already stores most of what you'd otherwise ask GitHub for.\n\
         These read your own PR only — never another run's — and cost one\n\
         local round trip against the engine, not a GitHub API call:\n\
         \n\
         - `{boss} pr status` — includes your resolved `pr_url`, the\n\
           cheapest way to answer \"do I already have a PR?\" before\n\
           deciding between `{cube} pr create` and `{cube} pr update`. Prefer\n\
           this over `{boss} context`'s `task.pr_url` field: that field is\n\
           NULL for a revision task by design (the chain root owns the PR,\n\
           not the revision), so it reads as \"no PR\" even when one exists.\n\
           `{boss} pr status` also returns `mergeable`, `merge_state_status`,\n\
           `head_sha`, and `observed_at` for your own PR, e.g.:\n\
           ```sh\n\
           {boss} pr status --json\n\
           ```\n\
           This is the engine's **last stored observation from the merge poller,\n\
           not live GitHub truth** — `observed_at` (Unix epoch seconds) is\n\
           the timestamp of that observation, not of your call. Right after\n\
           a push, the stored snapshot usually still reflects the *pre-push*\n\
           state. If you need current state (e.g. right after `{cube} pr\n\
           update` to see whether the push cleared a conflict), pass\n\
           `--refresh` for one bounded, rate-limited live check:\n\
           ```sh\n\
           {boss} pr status --refresh --json\n\
           ```\n\
           A refresh can be silently throttled (`refresh_throttled: true`\n\
           in the response) if the engine-wide budget is exhausted — in\n\
           that case you still get the last stored snapshot, never an error\n\
           or a hang. Never loop calling `--refresh` waiting for a state\n\
           change: the engine's own merge poller is what watches your PR to\n\
           green after you push. Do not babysit CI with `gh pr checks` or\n\
           `gh pr view` loops either. Finish required post-push artifacts, then\n\
           complete the run using its enabled completion channel. Required checks\n\
           are effectively green at SUCCESS, NEUTRAL, or SKIPPED; still-running\n\
           and human-gated checks do not block completion. A genuinely failed\n\
           check must be classified using the CI failure classification below;\n\
           a CI-fix revision is no substitute for a fix you can make in this run.\n\
         - `{boss} pr body` — the PR title and body/description the\n\
           engine snapshotted when this run started, for a read-modify-write of\n\
           the description without a `gh pr view` round trip. If the\n\
           response's `body` is null (`--json`) or says \"(none stored)\"\n\
           (text), it means this run began a brand-new PR flow — there is\n\
           nothing to diff against yet, you are about to write the first\n\
           description via `{cube} pr\n\
           create --body-file`. It does NOT mean the PR has an empty\n\
           description; an intentionally empty one is stored as `\"\"`, not\n\
           null. Only fall back to `gh pr view --json body` if you must\n\
           confirm the null case is not a fetch failure rather than a\n\
           new-PR flow.\n\
         - `{boss} ci log --pr <N>` — the first step when CI is red on your\n\
           own PR: the engine reads the failing job's log with its own\n\
           Buildkite access and returns a bounded excerpt, narrowed to the\n\
           failed targets where it can tell (`--job <id>` picks another\n\
           failing job). Unlike the two above, this is a live read. If it\n\
           refuses or cannot read the log, use `bk job log` or\n\
           `gh run view --log-failed`.\n\
         \n\
         If a `{boss}` command fails to run at all — not found, or it exits\n\
         non-zero without answering — that is a finding, not noise. Say so\n\
         explicitly in your final response and name the command. Do NOT\n\
         quietly drop the step and carry on: a create-vs-update decision\n\
         made without `{boss} pr status` is a decision made blind, and\n\
         nobody downstream can tell that from a clean transcript.\n"
    )
}

/// The "Your workspace" section.
pub(crate) fn workspace_section(workspace: &dyn std::fmt::Display, lease: &str) -> String {
    format!(
        "## Your workspace\n\
         \n\
         - Workspace path: `{workspace}`\n\
         - Cube lease id: `{lease}`\n\
         \n\
         Lease held for the lifetime of this run. Do not lease, release,\n\
         or mutate cube state.\n"
    )
}

/// The "VCS" section and its inline-commit-message subsection.
pub(crate) fn vcs_section(cube: &str, config_dir: &str) -> String {
    format!(
        "## VCS\n\
         \n\
         Use `jj` for all VCS. Do not invoke `git` directly except via `gh`.\n\
         \n\
         - `jj git fetch` to sync; `jj new main@origin` for a fresh task;\n\
           inspect the positioned workspace to resume. Follow the revision history policy before editing published work.\n\
         - `jj describe -m '...'` to describe new unpublished commits;\n\
           `jj bookmark set <name> -r @` to create or advance a bookmark.\n\
         - **NEVER push branches or open PRs with bare VCS commands** (`jj git push`,\n\
           `git push`, `gh pr create`). A PreToolUse hook blocks these. Use:\n\
           - `{cube} pr create --branch <name>` — new PR (pushes branch + opens PR, jj-aware, no GIT_DIR needed)\n\
           - `{cube} pr update --branch <name>` — existing PR (pushes new commits to it)\n\
         - Never `jj git push --deleted` or `git push --delete`\n\
           without explicit user approval.\n\
         - **Never run raw `git` against cube's shared source store** — the\n\
           checkout your workspace's `.jj/repo` pointer names, under cube's repos\n\
           root — whether by `cd`-ing into it or by pointing `GIT_DIR`, `--git-dir`\n\
           or `-C` at it. A PreToolUse hook refuses every git write there and every\n\
           shallow `fetch`/`pull`/`clone` (`--depth`, `--shallow-since`, …) that\n\
           would touch it: one such fetch turns the shared store into a shallow\n\
           clone and breaks every dispatch for that repository. Read-only git\n\
           against the store (`log`, `show`, `diff`, `rev-parse`, …) is allowed.\n\
           To reproduce a CI script that runs raw git, clone into a throwaway\n\
           directory under your own temp dir and run it there.\n\
         - `{config_dir}/` is gitignored by the engine. Do not force-track\n\
           or commit anything inside it (no `--force`,\n\
           no `jj file track {config_dir}/...`).\n\
         \n\
         ### Commit messages must be inline\n\
         \n\
         Always pass `-m \"…\"` to `git commit`, `git rebase`, `jj commit`,\n\
         `jj describe`, and `jj new` for new unpublished commits.\n\
         The worker environment has no usable\n\
         `$EDITOR` — commands that fall through to one fail. Fix by\n\
         re-running with `-m`. For splitting on jj 0.26 through 0.46, use\n\
         `jj split --config 'ui.editor=\"true\"' <paths>`, then\n\
         `jj describe -r <revision> -m \"message\"` on each half.\n"
    )
}

/// Heading and introduction of the `origin` shared-object-store section.
const ORIGIN_HEAD: &str = "### `origin` is the real GitHub upstream (shared object store)\n\
         \n\
         Every cube workspace is a **secondary jj workspace** that SHARES one\n\
         object store with its siblings — there is no per-workspace clone. That\n\
         store has a single `origin` remote pointing at the real GitHub upstream.\n\
         \n";

/// Remaining `origin` bullets and the push-landed verification recipe.
const ORIGIN_TAIL: &str = "- Because the store is shared, a `jj git fetch` in ANY workspace\n\
           advances the remote-tracking bookmarks (e.g. `main@origin`) seen by\n\
           ALL of them. Don't be alarmed if refs move without you fetching.\n\
         - After `pr create`, or when `pr update` confirmation is disabled,\n\
           compare your local commit against GitHub's head SHA. A confirmed\n\
           `pr update` already does this; do not repeat these reads:\n\
         \n\
         ```sh\n\
         # local commit you intended to ship\n\
         jj log -r my-feature --no-graph -T commit_id\n\
         # what GitHub actually has (must match)\n\
         gh api repos/<owner>/<repo>/branches/my-feature --jq .commit.sha\n\
         # for a specific PR head:\n\
         gh api repos/<owner>/<repo>/pulls/<n> --jq .head.sha\n\
         ```\n";

/// The `origin` shared-object-store section.
pub(crate) fn origin_section() -> String {
    format!("{ORIGIN_HEAD}{ORIGIN_TAIL}")
}

/// Merge-conflict telemetry, reuse, boundaries, screenshot and probes sections.
pub(crate) fn telemetry_through_probes(boss: &str, cube: &str) -> String {
    format!(
        "## Merge-conflict telemetry\n\
         \n\
         Fully mechanical conflict resolutions are recorded for you:\n\
         `{cube} workspace local-rebase` and `{boss} engine conflicts\n\
         resolve-rebase` report when recording succeeded; do not record those files again.\n\
         \n\
         If you ever run `{cube} workspace rebase` mid-task (e.g. to sync with\n\
         `main` before pushing, or because a push was rejected) and it reports\n\
         `REBASED_WITH_CONFLICTS`, first run `{boss} engine conflicts\n\
         resolve-rebase --destination <main_branch>@origin`, which resolves\n\
         lockfile and other mechanical conflicts. Resolve what it leaves as\n\
         normal, then AFTER resolving, record ALL conflicted files (including the mechanical subset) in one call:\n\
         \n\
         ```sh\n\
         {boss} engine conflicts record-producer --execution-id <your execution id> \\\n\
           --head-branch <branch> --base-branch <main_branch> --files <comma-separated conflicted paths>\n\
         ```\n\
         \n\
         using the `branch`, `main_branch`, and conflicted-file list `cube\n\
         workspace rebase` printed (or `jj resolve --list` if you need it\n\
         again). This is telemetry only — best-effort, never blocks or\n\
         reverts your actual work — but it is the only way the engine learns\n\
         about conflicts you resolve on your own, before they'd ever reach\n\
         the reviewed in-PR conflict-resolution flow.\n\
         \n\
         ## Reuse before you build\n\
         \n\
         Before implementing any cross-cutting capability (an API/HTTP client,\n\
         config loading, caching, logging wiring, retry/backoff, or similar\n\
         infrastructure), search the repo for an existing implementation\n\
         first. If one exists, reuse or extend it instead of writing a new\n\
         one. If duplication is genuinely necessary, say so explicitly in the\n\
         PR description with the reason — a justified, visible\n\
         exception is the only way to avoid a \"revision required\"\n\
         reuse/duplication finding from the automated reviewer.\n\
         \n\
         ## Boundaries\n\
         \n\
         - Do not modify files outside this workspace. Sibling workspaces\n\
           belong to other workers.\n\
         - Do not modify cube's database, lease state, or workspace registry.\n\
         - `~/Library/Application Support/Boss/` is engine-only.\n\
           Never read, write, or touch it. Do not query the database\n\
           yourself; ask for any task or product context you need.\n\
           `bossctl` is not available to workers.\n\
         \n\
         ## Capturing a screenshot for your own verification\n\
         \n\
         **Do not commit capture PNGs** — and do not delete them either.\n\
         Attach them:\n\
         \n\
         ```sh\n\
         {boss} attach /tmp/shot.png --caption \"wide table, after the fix\"\n\
         ```\n\
         \n\
         The engine stores the image outside this workspace (which is\n\
         recycled after your run), for your own verification and for\n\
         someone looking at this run locally. `{boss} attach --list` shows\n\
         what this task already has, across runs.\n\
         \n\
         Validation is immediate and typed: a path outside this workspace or\n\
         a temp dir, a file that is not really a PNG/JPEG, an oversize render,\n\
         or a per-run cap all come back as an error you can fix and retry now,\n\
         rather than a silent failure discovered after you are gone. Nothing\n\
         is ever downscaled or truncated behind your back — an image is either\n\
         stored exactly as you rendered it or refused.\n\
         \n\
         **Do not put an attachment URL — or any other localhost link — in a\n\
         PR body.** The link it prints is only reachable on this machine;\n\
         nobody reading the PR on GitHub can open it. This applies whether or\n\
         not the evidence server is listening: if it isn't, the image is\n\
         still stored, but that is still not a reason to paste a URL or inline\n\
         it as base64. Summarize registered screenshots by caption in the evidence\n\
         section; that notice does not give GitHub readers access to the images.\n\
         Where a PR body needs a GitHub reader to see a screenshot, upload the\n\
         PNG to GitHub and embed the returned URL. POST the file bytes to\n\
         `https://uploads.github.com/user-attachments/assets?name=<file.png>&content_type=image/png&repository_id=<numeric repo id>`\n\
         with `Authorization: token` (an OAuth `gho_` token works; a GitHub App\n\
         installation token does not), `Content-Type: application/octet-stream`,\n\
         and `X-GitHub-Api-Version: 2022-11-28`. The JSON `url` field\n\
         (`https://github.com/user-attachments/assets/<uuid>`) is what goes in\n\
         the body as `![caption](url)`. `gh` 2.99+ `--attach` performs the same\n\
         upload; older `gh` does not. A CI artifact, a deploy preview, or a\n\
         code reference also works when an image is not needed.\n\
         \n\
         ## Probes\n\
         \n\
         Messages may arrive between turns. Treat them as questions from a\n\
         human reviewer — short, specific answers.\n"
    )
}

/// How new PRs are opened and who takes them out of draft. In draft-PR mode a
/// person publishes, and the run passes `--draft` itself.
pub(crate) fn draft_directive(draft_pr_mode: bool, cube: &str) -> String {
    if !draft_pr_mode {
        return format!(
            "\n## PR creation mode\n\
             \n\
             `{cube} pr create` may open a new PR as a draft. That is expected: leave\n\
             its draft state alone and do not run `gh pr ready`. It is marked ready\n\
             for review automatically once your delivery is accepted and required\n\
             checks pass.\n"
        );
    }
    format!(
        "\n## PR creation mode\n\
         \n\
         Default PR creation mode: pass `--draft` to `{cube} pr create`\n\
         unless the task description explicitly says to create a non-draft PR.\n"
    )
}

/// The revision-rules sentence about what to do when blocked.
pub(crate) fn revision_blocked_sentence(boss: &str, run_done_seam_enabled: bool) -> String {
    let exit = if run_done_seam_enabled {
        format!(
            "end the run with `{boss} propose done --outcome blocked --summary \"<blocker>\"`, adding the question flags when a decision is needed (do not also file `propose blocked` for it)"
        )
    } else {
        format!(
            "use `{boss} propose blocked --reason \"<specific question>\"` and stop your turn (this does not end the run by itself; stopping with it unresolved records the run as blocked)"
        )
    };
    format!(
        "If a guard, policy, or decision blocks progress, {exit}. Never substitute a text marker after a refused proposal."
    )
}
