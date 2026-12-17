# Codex quota and ChatGPT credits

Boss reads Codex plan windows with the app-server method `account/rateLimits/read`, the same source the CLI's `/status` uses. No model turn is spent and Boss handles no credential. The plan snapshot (`limitId` `codex`) of the same reply carries the credit balance (codex-cli 0.169.0):

```json
{
  "primary": { "usedPercent": 100, "windowDurationMins": 10080 },
  "credits": { "hasCredits": true, "unlimited": false, "balance": "29996.3400295000" },
  "spendControlReached": false,
  "rateLimitReachedType": "rate_limit_reached"
}
```

Credits are payable when `hasCredits` is true and the balance is positive or unlimited, unless the provider also reports a reached spend control, an exhausted individual limit, or a `rateLimitReachedType` other than `rate_limit_reached` (the workspace credit and usage-cap markers, or a value Boss does not know). A missing or malformed `credits` object, or a failed probe, is no observation: quota-only policy applies.

`codex_credit_aware` defaults on. A fresh payable observation covers plan quota and automatic short-window pacing. Manual concurrency caps and runtime refusals (including `credits_depleted`) still apply. Observations expire after two sampler intervals plus 25 seconds, so a balance that runs out is noticed at the next probe or at the first runtime refusal. Raw plan holds stay stored, so turning the flag off restores plan-only behaviour at once, with no restart, and removes the credit figures from the app and `bossctl conditions`.

While covering, the Settings quota row keeps the plan percentages, shows the remaining credits and says "On credits". `bossctl conditions` reports `driver_credit_state` for `codex`.

The model admission check (`probe_admission`), which no production path calls, still reads plan windows only.
