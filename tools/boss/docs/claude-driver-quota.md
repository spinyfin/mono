# Claude quota and usage credits

Boss reads plan windows with `claude -p /usage --output-format json`, with
`ANTHROPIC_API_KEY` removed. Claude Code 2.1.348 returned a local command
with zero turns, zero cost, and a 100% weekly all-models window on December
15, 2026. It omitted extra usage. `/extra-usage` only redirects to
`/usage-credits` and opens billing settings, so it is not a probe.

The same CLI binary identifies `https://api.anthropic.com/api/oauth/usage`
as its usage source. A read of that endpoint with the CLI's OAuth bearer
and `anthropic-beta: oauth-2025-04-20` returned:

```json
{
  "extra_usage": {
    "is_enabled": true,
    "monthly_limit": 500000,
    "used_credits": 278995.0,
    "utilization": 55.799,
    "currency": "USD",
    "decimal_places": 2,
    "disabled_reason": null,
    "user_disabled": false,
    "spend_limit_reached": false,
    "credits_can_pay": "yes",
    "credits_ever_enabled": true,
    "daily": null,
    "weekly": null
  }
}
```

These are monetary minor units: $2,210.05 of monthly spending headroom
remained. This is **not a prepaid balance** and is never labeled as one.
The explicit `credits_can_pay` confirmation is also required: a remaining
spend limit alone does not prove funds are available. Anthropic describes
both restrictions in its [usage-credit documentation](https://support.claude.com/en/articles/12429409-manage-usage-credits-for-paid-claude-plans).

`claude_credit_aware` defaults on. The existing quota probe cadence supplies
one additional read, using the shared HTTP client. Credentials stay in
memory: the explicit OAuth token environment variable, the standard macOS
Claude keychain entry, or the standard non-macOS credentials file. Boss
never refreshes, writes, or logs credentials and never opens billing UI.
Custom Claude config directories, unknown currencies or spend-window
shapes, and unbounded/missing monetary limits are unreadable rather than
assumed funded. The credit read has a ten-second deadline and emits a
sanitized warning on a read or parse failure. Plan and credit reads run
concurrently within the existing probe deadline, so the credit request does
not consume time left over after a slow plan read. The ten seconds are
enforced where the two reads are joined, for any credit source: a credit
read that never answers is reported as unreadable credit state beside the
plan reading and cannot turn a landed plan reading into a probe timeout.

Fresh, explicitly enabled, payable credits with positive headroom cover
plan quota and automatic short-window pacing. Manual concurrency caps and
refusals from runs admitted on credits still apply. Credit observations expire after 30 minutes
plus 25 seconds (two sampler intervals plus a probe timeout). Failed or
unreadable observations revoke
credit capacity. Raw plan holds remain stored, so disabling the flag restores
plan-only behavior immediately, including waiting review work, with no restart.
The switch also stops new credit reads and discards an in-flight observation
if disabled before completion. No additional spending setting is changed.

The Settings quota row retains the provider's plan percentages and displays
usage-credit state and remaining monthly headroom. While credits cover an
exhausted plan, the row says “On credits.” `bossctl conditions` reports
`driver_credit_state` for healthy and exhausted plans, including disabled,
unknown, stale, and switch-off observations. It shares the Antigravity condition
shape while retaining monetary headroom and Claude’s freshness window; the hard
`driver_quota_exhausted` condition disappears only when its plan hold is
covered. Real runtime exhaustion remains a hard condition.

Credit observations extend the existing typed credit state and its JSON
history storage from [mono#5035](https://github.com/spinyfin/mono/pull/5035).
Claude monetary headroom remains separate from Antigravity whole AI credits.

`usage_credit_refusal_recovery` defaults on and applies the shared launch-credit
tracking to Claude and Codex. A fresh payable observation also covers an older
subscription refusal recorded before credits were available, releasing ordinary
and review dispatch on that observation rather than at the weekly reset. The
raw refusal remains stored. Turning this switch off restores the previous
refusal hold immediately, while the existing credit-aware flags still control
coverage of plan readings. Billing and authentication failures always hold;
a run refused after admission on credits remains held even if observations
subsequently fail or the switches change.


## What the probe deadline covers

The reported fraction-of-a-second `/usage` in an already-running Claude Code
session excludes that session's start-up work. It does not measure the same
operation as the quota probe, or establish which part of the probe stalled.
Every probe starts a new
`claude` process, and the 25-second deadline
(`DEFAULT_PROBE_TIMEOUT`) is counted from before that process is launched
until Boss has an answer it can use. It covers, in order:

1. launching the process;
2. the CLI loading settings, running start-up hooks to completion, connecting
   configured MCP servers, reading its credential (and refreshing an expired
   token), and making its start-up requests to the provider;
3. executing `/usage`, including receiving and formatting the provider response;
4. printing the JSON envelope;
5. the CLI shutting down (exit hooks, telemetry flush), exiting, and every
   process that inherited its output pipes closing them.

The command is supplied in the process arguments at launch; Boss does not
send it to an existing interactive terminal. The CLI may execute it only after
its initialization has completed. Boss uses `/` as the working directory,
closes stdin, captures stdout/stderr instead of using a terminal, removes
`ANTHROPIC_API_KEY`, and otherwise inherits the engine environment. A running
interactive session can have different settings, authentication and environment.
No comparison here assumes that the provider itself takes 25 seconds.

The plain run (`Command::output()`) sees all five as one event, so a CLI that
answered at once and then lingered in step 5 was indistinguishable from one
that never answered, and its answer was discarded with the timeout.

An isolated Claude Code 2.1.352 run with a fabricated login, a local HTTP
fixture, a scratch home/config directory, blocked external network access and
blocked keychain access reproduced a start-up stall. With a `SessionStart`
hook containing `sleep 40`, the plain invocation printed nothing before the
25-second cutoff. With hooks disabled and strict MCP configuration, the same
fixture printed its envelope at 0.316 seconds and exited at 0.328 seconds.
The fabricated login yielded a subscription report without quota figures;
this comparison establishes hook blocking before command output, not live
provider latency or a successful authenticated quota read.

The production probe and quota cache are separately exercised with controlled
CLI and credit fixtures: prompt and delayed quota answers, silence, partial
JSON, a complete answer followed by a stuck CLI or inherited pipes, genuine
failures, cancellation, and repeated success/timeout/recovery. Recovery must
carry new quota and credit amounts, and failed attempts must leave no running
descendants. These fixtures do not establish which phase caused a particular
production timeout; the safe phase logs below supply that missing distinction.

The credit source lead from [mono#5050](https://github.com/spinyfin/mono/pull/5050)
was serial: a plan answer at 24 seconds could be discarded during the credit
wait by the outer 25-second timer.
[mono#5097](https://github.com/spinyfin/mono/pull/5097) already changed current
main to concurrent plan and credit reads. Regression tests isolate this from
CLI startup: a never-answering credit source expires at ten seconds, and a
plan answer at 24 seconds still returns inside 25 seconds with unreadable
credits. The provider HTTP deadline remains eight seconds. No network retry,
quota/reset, refresh-floor or routing policy is changed.

## Phased probe (`claude_quota_phased_probe`)

`claude_quota_phased_probe` defaults on. With it on, the plan read:

- passes `--settings '{"disableAllHooks":true}' --strict-mcp-config`, so the
  user's hooks and MCP servers are not part of the cold start. Neither can
  change the provider's figures. User settings are still loaded, because
  they can decide which account the CLI meters;
- runs the CLI in its own process group and watches the phases separately. A
  complete JSON envelope is the answer: once it has arrived the CLI gets five
  seconds to exit on its own, and output pipes held open by a descendant get
  half a second after the CLI exits, before the group is stopped and the
  answer already received is used. Neither grace extends the deadline;
- stops the whole process group of an attempt that is abandoned, timed out or
  cancelled, so repeated probes cannot accumulate stuck CLIs or descendants;
- names the phase a timeout stalled in: `no answer within 25s: claude started
but printed nothing` (steps 1 to 3) or `no answer within 25s: claude printed
output but no complete answer` (step 4);
- logs one `driver_quota: claude /usage phases` line per run with `end`,
  `spawn_ms`, `first_output_ms`, `answer_ms`, `exit_ms` and `total_ms`. It
  carries durations and an outcome class only, never output, arguments or
  environment.

The time allowed for an answer is unchanged at 25 seconds. An answer that has
not arrived by then is still a `timeout`; it is never reported as exhaustion
and never replaced by an earlier reading. The cache waits two further seconds
for a phased run only so the run itself can stop the group and report the
phase. A token refresh that hangs, or a provider that cannot be reached, is a
genuine timeout and stays one.

Turning the flag off restores the plain run on the next probe, with no
restart: the original arguments, a single wait for exit and end of output
under the cache's 25-second timer, and the bare `no answer within 25s`
reason.
