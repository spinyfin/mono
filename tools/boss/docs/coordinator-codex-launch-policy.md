# Codex coordinator launch policy

`coordinator_codex_routine_access` and `coordinator_codex_auto_review` both
default on. Each new Codex coordinator generation selects
`permission-profile:boss-coordinator` in both the adapter's
`INITIAL_AGENT_MODE` and ACP session setup (`codex-agent-acp` `2.14.1-boss.2+`
wrapping `codex-cli` `0.177.3`). Its private `CODEX_HOME/config.toml` selects
the same named profile (`extends = ":workspace"` with network access enabled)
and configures `approval_policy = "on-request"` together with
`approvals_reviewer = "auto_review"` — the Codex equivalent of Claude
coordinator sessions running under `--permission-mode auto` (`modeId: "auto"`).
This permits ordinary network reads, session-directory work, shell temporary
files, and automatic safety review of eligible routine escalations without
blanket `approval_policy = "never"` or `danger-full-access`. The adapter must
advertise the selected mode or startup fails with a diagnostic; there is no
silent fallback.

The profile uses supported [Codex permission configuration](https://learn.chatgpt.com/docs/permissions).
It deliberately omits legacy `sandbox_mode` settings, which would override the
named profile. `approval_policy = "on-request"` and explicit command prompt
rules remain active: destructive Boss subcommands (`boss project delete`,
`boss product delete`, `boss automation delete`), mutating GitHub subcommands,
Git/Jujutsu pushes, and HTTP write flags still require explicit operator
authorization. Under `approvals_reviewer = "auto_review"`, Codex routes
non-precleared escalations and `decision = "prompt"` matches to its built-in
automatic reviewer, which rejects unapproved destructive or external-write
commands unless explicit operator authorization is present in the trusted user
conversation; interactive user elicitations (`request_user_input` /
`session/request_permission`) continue to reach the user. Unlisted `gh`
subcommands that are not on the explicit read allow-list
(`routine_access_gh_read_allow` in `coordinator_permissions.json`) are denied
fail-closed by the shared shell guard so newly added or unlisted mutating verbs
cannot run silently. HTTP write spellings that would miss a prompt prefix are
also refused by the shared shell guard and must be retried in canonical form.
Network access grants connectivity, not authorization to publish, delete or
change external state.

Native research children inherit `permission-profile:boss-coordinator`,
`approval_policy = "on-request"`, and `approvals_reviewer = "auto_review"` on
fresh `fork_turns: "none"` launches. They must still receive a self-contained
brief without private handoff credentials. The named profile denies sandboxed
tools access to the isolated `auth.json` snapshot as well as well-known local
credential paths under `HOME` (`~/.ssh`, `~/.aws`, `~/.gnupg`, `~/.kube`,
`~/.netrc`, `~/.npmrc`, `~/.pypirc`, `~/.docker/config.json`,
`~/.cargo/credentials*`, `~/.codex/auth.json`, `~/.claude/.credentials.json`),
including logical and physical path spellings. The CLI itself can still
authenticate before launching those tools. The hook trust gate, spawn guard,
redaction, and worker lease/isolation policies remain active. Worker drivers
and background execution roles do not use these flags.

### Supported Cube boundary for research workspaces

Automatic approval review does not relax `[permissions.boss-coordinator.filesystem]`
`"deny"` entries: even when Codex approves an escalated command, `~/.ssh` and
the other denied credential paths remain unreadable inside coordinator and
research-child tools. Direct `cube workspace lease` or `cube workspace release`
invocations inside a research child would run `jj git fetch` over SSH inside
that sandbox and fail on `~/.ssh/known_hosts`, and would also require write
access outside `:workspace`.

Coordinator research subagents therefore acquire and release Cube workspaces
through Boss's engine-mediated CLI surface (already precleared under
`["bossctl", "workspace"]`):

- `bossctl workspace lease --json --task "<summary>" <repo> [--pr <n> | --revision <sha>]`
  resolves `<repo>` (registered Cube `repo_id` such as `mono`, `owner/repo`
  slug such as `spinyfin/mono`, or remote URL), acquires and positions the
  workspace via the engine's `CubeClient` outside the Codex sandbox, records
  the issued lease as coordinator-research-owned, and returns `lease_id` and
  `workspace_path`.
- The research subagent reads directly from `workspace_path` (`jj log --ignore-working-copy`,
  `jj diff --ignore-working-copy`, file reads/search) without modifying files
  or running `jj git fetch`.
- `bossctl workspace release --lease <lease_id>` releases only an owned
  research lease recorded by the engine and refuses worker-execution leases,
  unknown leases, and calls from worker, progression, or background-coordinator
  peers.

### Residual network exposure

Routine network access permits outbound read requests (such as `gh` read
subcommands and HTTP GETs) while keeping tooling config needed for routine
coordinator work (such as `~/.config/gh` and inherited `GH_TOKEN`/`GITHUB_TOKEN`
or `BOSS_*` environment variables) accessible. Command-prefix prompt rules
cannot detect arbitrary GET-based exfiltration of readable workspace or
tool-accessible files. Operators who require strict no-network isolation can
disable `coordinator_codex_routine_access`.

### Runtime kill switches and when running sessions pick up changes

- Disable `coordinator_codex_auto_review` to restore manual `on-request` user
  approval prompts (`approvalsReviewer: "user"`) while keeping
  `permission-profile:boss-coordinator` on subsequent coordinator generations,
  and to refuse new `bossctl workspace lease` requests immediately at the
  engine RPC boundary (cleanup `bossctl workspace release` of an already-owned
  research lease remains permitted so in-flight leases never leak).
- Disable `coordinator_codex_routine_access` to restore the previous `read-only`
  adapter mode, sandbox, execpolicy rules, and PreToolUse guard behaviour for
  subsequent coordinator generations.

Launch policy (`CODEX_HOME/config.toml`, `INITIAL_AGENT_MODE`, and ACP session
mode) is captured once when provisioning a generation and reused during session
setup. Changing either flag does not alter a running coordinator session or its
already-running children; reset or replace the coordinator to apply the new
launch policy. Reattaching after an engine restart keeps the existing
generation's policy, while fresh starts and confirmed or recovery replacements
sample the current flag values.
