# Codex coordinator launch policy

`coordinator_codex_routine_access` defaults on. Each new Codex coordinator
generation selects `permission-profile:boss-coordinator` in both the adapter's
`INITIAL_AGENT_MODE` and ACP session setup. Its private `CODEX_HOME/config.toml`
selects the same named profile, extending `:workspace` with network access.
This permits ordinary network reads, session-directory work and shell temporary
files without escalating out of a read-only sandbox. The adapter must advertise
the selected mode or startup fails with a diagnostic; there is no silent fallback.

The profile uses supported [Codex permission configuration](https://learn.chatgpt.com/docs/permissions).
It deliberately omits legacy `sandbox_mode` settings, which would override the
named profile. `approval_policy = "on-request"` remains active: explicit command
prompt rules still request consent for GitHub changes and Git/Jujutsu pushes.
HTTP write flags also prompt; spellings that would miss a prompt prefix are
refused by the shared shell guard and must be retried in canonical form. Network access grants connectivity, not
authorization to publish, delete or change external state. Existing coordinator
instructions requiring explicit consent for destructive actions and external
writes still apply to the coordinator and its research briefs.

Native research children inherit the selected filesystem/network policy on
fresh `fork_turns: "none"` launches. They must still receive a self-contained
brief without private handoff credentials. The named profile denies sandboxed tools access to the isolated `auth.json`
snapshot, including its logical and physical path spellings. The CLI itself
can still authenticate before launching those tools. The hook trust gate,
spawn guard, redaction, and worker lease/isolation policies remain active. Worker drivers and background execution roles do not use this flag.

Disable `coordinator_codex_routine_access` to restore the previous `read-only`
adapter mode and sandbox for subsequent coordinator sessions. The policy is
captured once when provisioning a generation and reused during session setup.
Changing the flag does not alter a running coordinator or its existing children;
reset/replace the coordinator to apply it. Reattaching after an engine restart
keeps the existing generation's policy. Fresh starts and replacements read the
current flag value.
