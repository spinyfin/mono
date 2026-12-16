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
not consume time left over after a slow plan read.

Fresh, explicitly enabled, payable credits with positive headroom cover
plan quota and automatic short-window pacing. Manual concurrency caps and
runtime refusals still apply. Credit observations expire after 30 minutes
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
