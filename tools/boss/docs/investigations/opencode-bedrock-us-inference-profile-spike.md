# Amazon Bedrock US inference profile (`us.amazon.ergo-1.0`) and `maxTokens` reservation evaluation with opencode

- Date: 2026-12-14
- Status: keep `global.amazon.ergo-1.0` (`32,000` effective wire `maxTokens`); neither `us.amazon.ergo-1.0` nor lowering `maxTokens` to `8,192` reduces HTTP `429` throttling
- Repository baseline: `9bd4d1ec`
- Candidate: `opencode-ai` `1.19.6` (`opencode-darwin-arm64`)
- Profiles evaluated: `us.amazon.ergo-1.0` (4-region US cross-region profile) vs `global.amazon.ergo-1.0` (2-region global cross-region profile) against `https://bedrock-runtime.us-east-2.amazonaws.com` (`us-east-2`)
- Baseline investigation: [Amazon Bedrock agent workload qualification with opencode (`global.amazon.ergo-1.0`)](opencode-bedrock-agent-workload-spike.md) (`mono#4857`)
- Related reference: [Driver traffic split and API key storage](../driver-traffic-and-api-key-settings.md)

Repeating the `mono#4857` coding-agent benchmark on Amazon Bedrock's 4-region US profile (`us.amazon.ergo-1.0` in `us-east-2`) and testing `maxTokens` from `16` to `65,536` shows that `us.amazon.ergo-1.0` does not reduce HTTP `429` throttling relative to `global.amazon.ergo-1.0` (`19.0%` vs `19.1%` workload `429` share). Neither output-token (`maxTokens`) reservation nor a `~100k` input-context compaction cap lowers throttling, confirming an unlisted account-level request-rate cap (`~11–12` steady-state RPM) that requires an AWS Support RPM increase.

## Verdict

1. **`us.amazon.ergo-1.0` does not reduce `429` throttling compared with `global.amazon.ergo-1.0`; keep `global.amazon.ergo-1.0` as the target profile.** Across matched solo (`11.0 m`), two-worker concurrent (`11.0 m`), and extended solo (`14.4 m` to completion) runs (`311` total requests: `252` HTTP `200`, `59` HTTP `429`), `us.amazon.ergo-1.0` recorded a **`19.0%` `429` rate** versus **`19.1%` (`72 / 377`)** on `global.amazon.ergo-1.0` in `mono#4857`. Under two-worker saturation, `us.amazon.ergo-1.0` sustained **`10.68` admitted RPM (`25.0%` `429`s, max Retry #4 at `18.28 s`)** versus **`12.21` admitted RPM (`26.0%` `429`s, max Retry #4 at `18.16 s`)** on `global.amazon.ergo-1.0`, and its cold 18-request burst capacity was slightly lower (`10–13` admitted, mean `11.25`, vs `13–16` admitted, mean `14.25` on `global.`). Because regional non-global `standard` SKUs also carry a **+10% list-price premium** over `global-standard`, `us.amazon.ergo-1.0` offers no throughput or cost reason to prefer it.
2. **Throttling is NOT explained by output-token (`maxTokens`) reservation against the 10M TPM quota.** Wire inspection of `opencode` `1.19.6` confirms that `mono#4857`'s `limit.output: 128000` configuration actually sent **`inferenceConfig.maxTokens = 32000`** on every ConverseStream request (`ProviderTransform.maxOutputTokens` clamps `Math.min(limit.output, 32000)` unless `OPENCODE_EXPERIMENTAL_OUTPUT_TOKEN_MAX` is set). Varying `maxTokens` across a **4,096× range (`65,536`, `32,000`, `8,192`, and `16`)** in 18-request concurrent ConverseStream micro-bursts (`< 500` total input tokens per burst, 75 s full-window cooldowns) left admitted burst counts unchanged on both `global.amazon.ergo-1.0` (`16`, `14`, `13`, `14`) and `us.amazon.ergo-1.0` (`12`, `10`, `13`, `10`). Lowering `limit.output` to `8,192` under the live single-session workload likewise failed to remove `429`s (`16.7%` `429`s on `global.` at `10.32` attempted RPM) **and broke session reliability**: on Turn 35 of `global_8192_solo` (`x-amzn-requestid` `d8905ffb-8859-454e-932e-a32a73079747`), internal reasoning consumed all `8,192` output tokens (`stopReason: "max_tokens"`, `0` visible text chars, `0` completed tool calls), causing headless `opencode run` to exit `0` prematurely at `246.1 s` mid-task.
3. **Capping input context near `~100k` tokens via auto-compaction (secondary experiment) worsens both throttling and cost.** Forcing `opencode` to auto-compact at `92,000` tokens (`limit.context: 124000`, wire `maxTokens: 32000`) kept `96.8%` of requests (`273 / 282`) below `100k` input tokens (`mean = 53,429`), yet produced **`15.5%` `429`s (`11 / 71`) during its pure solo phase** (`12.12` attempted RPM) and **`34.0%` `429`s (`96 / 282`, `34.1%` under `100k`) overall** once `opencode` spawned `task` subagents (`25.44` attempted RPM). Uncapped runs saw fewer `< 100k` `429`s (`0%–9.1%`) only because `< 100k` turns occur in the first `60–90 s` while the ~`11–15`-request cold burst bucket is still full. Compaction prefix rewrites also cut prompt-cache read hits from `97.65%` to `79.93%`, increasing cache-write tokens `7.5×` (`1.98M` vs `263K`) and raising 11-minute run cost **`3.6×` (`$3.65` vs `$1.02`)**.
4. **The remaining and definitive root cause is an unlisted account-level gateway Request-Rate (RPM / burst) cap (`~11–12` steady-state RPM, `10–16` cold burst).** Every one of the `222` HTTP `429` responses captured across `929` total requests returned `ThrottlingException` (`"Too many requests, please wait before trying again. You have sent too many requests.  Wait before trying again."`) with no `Retry-After` header. Scaling beyond `1` comfortable worker (`2` saturated ceiling) requires an **AWS Support RPM quota increase** on `global.amazon.ergo-1.0` in `us-east-2` (`60 RPM` for 3–5 concurrent workers; `120 RPM` for 8–10 workers), citing the `222` `x-amzn-requestid` values recorded in this document.

## Configuration and wire `maxTokens` audit

### Exact `us.amazon.ergo-1.0` configuration (secrets redacted)

All workload and probe runs used `opencode-ai` `1.19.6` (`opencode-darwin-arm64`) installed into an isolated `/private/tmp` prefix, per-session `XDG_{CONFIG,DATA,STATE,CACHE}_HOME` directories, and `AWS_BEARER_TOKEN_BEDROCK` read exclusively into child process memory at spawn time from `~/secure/bedrock_key` (`0600`) with all other `AWS_*` credential environment variables unset and `AWS_SHARED_CREDENTIALS_FILE=/dev/null`, `AWS_CONFIG_FILE=/dev/null`. Traffic flowed through a local non-buffering HTTP/1.1 TLS telemetry proxy (`127.0.0.1:18971` → `https://bedrock-runtime.us-east-2.amazonaws.com`) that recorded ConverseStream binary event-stream usage frames, `stopReason`, wire `inferenceConfig.maxTokens`, status codes, `x-amzn-requestid`, response headers, and error bodies while never logging `Authorization`.

Baseline `us.amazon.ergo-1.0` `opencode.json` (identical to `mono#4857`, changing only `global.amazon.ergo-1.0` → `us.amazon.ergo-1.0`):

```json
{
  "$schema": "https://opencode.ai/config.json",
  "model": "amazon-bedrock/us.amazon.ergo-1.0",
  "small_model": "amazon-bedrock/us.amazon.ergo-1.0",
  "permission": {
    "*": "allow",
    "question": "deny",
    "webfetch": "deny",
    "websearch": "deny"
  },
  "provider": {
    "amazon-bedrock": {
      "options": {
        "region": "us-east-2"
      },
      "models": {
        "us.amazon.ergo-1.0": {
          "name": "Amazon Ergo 1.0 (US)",
          "tool_call": true,
          "reasoning": true,
          "limit": {
            "context": 1048568,
            "output": 128000
          }
        }
      }
    }
  }
}
```

Variant model `limit` settings tested in the `maxTokens` and `~100k` context-cap experiments:

- **`maxTokens = 8,192` workload runs (`us_8192_solo` and `global_8192_solo`):** `"limit": { "context": 1048568, "output": 8192 }` on `us.amazon.ergo-1.0` and `global.amazon.ergo-1.0` respectively.
- **Secondary `~100k` context-cap run (`us_cap100k_solo`):** `"limit": { "context": 124000, "output": 128000 }` plus top-level `"compaction": { "auto": true, "prune": true }` on `us.amazon.ergo-1.0`. Because `opencode` `1.19.6` computes its auto-compaction overflow threshold as `usable = model.limit.context - effectiveMaxOutputTokens = 124,000 - 32,000 = 92,000` tokens (`SessionCompaction.isOverflow`), this triggers automatic compaction whenever a turn's total token footprint reaches `92,000` tokens, keeping primary-agent requests below `100k` input tokens (`max = 95,727`) while holding wire `maxTokens` constant at `32,000`.

Headless invocation command (identical to `mono#4857`):

```sh
AWS_REGION=us-east-2 \
AWS_SHARED_CREDENTIALS_FILE=/dev/null \
AWS_CONFIG_FILE=/dev/null \
OPENCODE_CONFIG=/path/to/opencode.json \
OPENCODE_DISABLE_AUTOUPDATE=1 \
OPENCODE_DISABLE_MODELS_FETCH=1 \
AWS_BEARER_TOKEN_BEDROCK="<read-at-runtime-from-0600-key-file>" \
opencode run --pure --auto --title "worker-run" --format json --dir /path/to/workspace "<prompt>"
```

### What `maxTokens` `opencode` `1.19.6` actually sends on the wire

Inspecting `opencode` `1.19.6`'s compiled bundle (`ProviderTransform.maxOutputTokens`) and verifying live ConverseStream request payloads on the proxy reveals an internal `32,000`-token default ceiling (`var Fx = 32000`):

```js
// opencode 1.19.6 ProviderTransform.maxOutputTokens
var Fx = 32000;
function maxOutputTokens(model, flagOutputTokenMax = Fx) {
  return Math.min(model.limit.output, flagOutputTokenMax) || flagOutputTokenMax;
}
```

Live wire verification across three 2-turn qualification probes on `POST /model/us.amazon.ergo-1.0/converse-stream` confirmed the exact `inferenceConfig.maxTokens` serialized in every request body:

| Configuration under test                                                         | Configured `model.limit.output` | `OPENCODE_EXPERIMENTAL_OUTPUT_TOKEN_MAX` | Actual wire `inferenceConfig.maxTokens` | Qualification probe verification (`proxy.jsonl`)                                                                                     |
| -------------------------------------------------------------------------------- | ------------------------------- | ---------------------------------------- | --------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------ |
| Baseline spike config (`mono#4857` + `us_run_{a,b,b_sat,c}` + `us_cap100k_solo`) | `128,000`                       | _(unset → defaults to `32,000`)_         | **`32,000`**                            | `qual_default_128k`: `max_tokens = 32000`; Turn 1 `6,800` cache-write → Turn 2 `6,800` cache-read (`200 OK`).                        |
| Reduced output-limit workload config (`us_8192_solo`, `global_8192_solo`)        | `8,192`                         | _(unset → defaults to `32,000`)_         | **`8,192`**                             | `qual_limit_8192`: `max_tokens = 8192`; Turn 1 `6,800` cache-write → Turn 2 `6,800` cache-read (`200 OK`).                           |
| Raised `65,536` ceiling (`qual_exp_65536`)                                       | `65,536`                        | `65536`                                  | **`65,536`**                            | `qual_exp_65536`: `max_tokens = 65536` accepted by Bedrock ConverseStream (`9c19d48c-a5d7-420d-8645-fd1cec1a7900`, `200 OK`).        |
| `mono#4857` raw 18-request `/openai/v1/responses` micro-burst (`oai_probe`)      | N/A (direct HTTP JSON)          | N/A                                      | **`16`** (`max_output_tokens: 16`)      | `mono#4857` sent `max_output_tokens: 16` (`< 500` total tokens across 18 requests) and still throttled after `15` admitted requests. |

This resolves the first part of the reservation question immediately: `mono#4857`'s 18-request micro-burst did **not** carry a hidden `65,536` or `128,000` output reservation (it explicitly sent `16`), and `mono#4857`'s `opencode` workload runs sent `32,000`, not `128,000`.

## Output-token (`maxTokens`) reservation experiment (`profile × maxTokens`)

### 1. Micro-burst matrix (`{global, us} × {65,536, 32,000, 8,192, 16}`)

To test whether Bedrock reserves `maxTokens` (or `10 × maxTokens`, matching Bedrock's `10×` output weight in `EstimatedTPMQuotaUsage`) against the `10,000,000` TPM quota at request start, 18 concurrent minimal ConverseStream requests (`"Reply OK"`, `~18` input tokens per request, `< 350` input tokens across the entire 18-request batch) were released simultaneously via an 18-thread barrier for each `(profile, maxTokens)` cell. Every cell was preceded by a full **75-second idle cooldown** so any 60-second sliding TPM or RPM window drained completely before the burst.

If Bedrock reserved `10 × maxTokens` against the `10,000,000` TPM quota, `maxTokens = 65,536` (`655,360` weighted tokens/req) would admit at most `15` requests (`9.83M`), whereas `maxTokens = 32,000` (`320,000`/req → `31` capacity), `maxTokens = 8,192` (`81,920`/req → `122` capacity), and `maxTokens = 16` (`160`/req → `62,500` capacity) would admit **all `18 / 18` requests with zero `429`s**. Instead, every cell throttled in the exact same `10–16` burst band:

| Profile                  | `maxTokens = 65,536` (`200` / `429`) | `maxTokens = 32,000` (`200` / `429`) | `maxTokens = 8,192` (`200` / `429`) | `maxTokens = 16` (`200` / `429`) | Aggregate across all 4 `maxTokens` (`72` reqs)                |
| ------------------------ | ------------------------------------ | ------------------------------------ | ----------------------------------- | -------------------------------- | ------------------------------------------------------------- |
| `global.amazon.ergo-1.0` | **`16` / `2`** (`11.1%` `429`)       | **`14` / `4`** (`22.2%` `429`)       | **`13` / `5`** (`27.8%` `429`)      | **`14` / `4`** (`22.2%` `429`)   | **`57` / `15`** (`20.8%` `429`; mean **`14.25`** `200`/burst) |
| `us.amazon.ergo-1.0`     | **`12` / `6`** (`33.3%` `429`)       | **`10` / `8`** (`44.4%` `429`)       | **`13` / `5`** (`27.8%` `429`)      | **`10` / `8`** (`44.4%` `429`)   | **`45` / `27`** (`37.5%` `429`; mean **`11.25`** `200`/burst) |

_(Note on admission ordering: because front-door `429` rejections return in `~140–180 ms` whereas admitted `200` ConverseStream responses return first headers in `~420–600 ms`, all `2–8` excess requests in each 18-thread barrier batch are rejected immediately at arrival while the `10–16` admitted requests stream `200 OK` concurrently.)_

A separate 28-request **dual-profile simultaneous burst** (`14` requests to `global.amazon.ergo-1.0` + `14` requests to `us.amazon.ergo-1.0` at `maxTokens = 8,192` after a 75 s cooldown) admitted **`20` total requests** (`9 / 14` on `global.` and `11 / 14` on `us.`, with `8` `429`s) — exceeding either profile's standalone `10–16` burst ceiling and indicating partially independent per-profile burst buckets that still contend slightly at the `us-east-2` front door.

### 2. Single-session agent workload matrix (`{global, us} × {32,000, 8,192}`) and `max_tokens` truncation hazard

We then ran the full multi-crate Rust implementation and `bazel test` solo workload (`11.0 min` cap) with `limit.output: 8192` (wire `maxTokens = 8,192`) on both `us.amazon.ergo-1.0` (`us_8192_solo`) and `global.amazon.ergo-1.0` (`global_8192_solo`), comparing directly against the `limit.output: 128000` (wire `maxTokens = 32,000`) solo runs:

| Metric                                     | `global.amazon.ergo-1.0` @ `32,000` (`mono#4857` `run_a`) | `global.amazon.ergo-1.0` @ `8,192` (`global_8192_solo`)                             | `us.amazon.ergo-1.0` @ `32,000` (`us_run_a`) | `us.amazon.ergo-1.0` @ `8,192` (`us_8192_solo`)              |
| ------------------------------------------ | --------------------------------------------------------- | ----------------------------------------------------------------------------------- | -------------------------------------------- | ------------------------------------------------------------ |
| Effective wire `inferenceConfig.maxTokens` | `32,000`                                                  | `8,192`                                                                             | `32,000`                                     | `8,192`                                                      |
| Wall clock / active LLM span               | `660.1 s` / `411.2 s`                                     | **`246.1 s` (premature `exit 0`)** / `244.3 s`                                      | `660.1 s` / `666.6 s`                        | `660.0 s` / `635.2 s` _(incl. one 51 s transient TCP stall)_ |
| Total HTTP requests                        | `52`                                                      | `42`                                                                                | `94`                                         | `38` (`37` HTTP + `1` TCP connect timeout retried cleanly)   |
| HTTP `200` / HTTP `429` (`429` share)      | `47` / `5` (**`9.6%`**)                                   | `35` / `7` (**`16.7%`**)                                                            | `81` / `13` (**`13.8%`**)                    | `35` / `2` (**`5.3%`** at `3.34` RPM)                        |
| Avg RPM (all attempts / HTTP `200`)        | `7.59` / `6.86`                                           | `10.32` / `8.60`                                                                    | `8.46` / `7.29`                              | `3.34` / `3.08`                                              |
| `429` rate `< 100k` input tokens           | `0%`                                                      | **`13.8%` (`4 / 29`)**                                                              | `6.5%` (`2 / 31`)                            | `3.4%` (`1 / 29`)                                            |
| `429` rate `100k–200k` input tokens        | _(part of `18–29%` `100k–320k`)_                          | **`23.1%` (`3 / 13`)**                                                              | `17.1%` (`7 / 41`)                           | `11.1%` (`1 / 9`)                                            |
| Output tokens / req (mean / max)           | `1,288` / **`11,817`**                                    | `1,490` / **`8,192` (hit ceiling)**                                                 | `1,136` / **`10,468`**                       | `1,064` / **`7,170`**                                        |
| `stopReason == "max_tokens"` count         | **`0`**                                                   | **`1` (fatal silent early `exit 0` on Turn 35)**                                    | **`0`**                                      | `0` _(peaked at `7,170` / `8,192`)_                          |
| Verified work produced                     | `+858` lines across 3 crates                              | **`+842` lines across 5 files; aborted mid-Milestone 3 on `max_tokens` truncation** | `+2,790` lines across 17 files (11 crates)   | `+790` lines across 4 files                                  |

**Observed `max_tokens` reasoning-exhaustion failure at `8,192`:** On Turn 35 of `global_8192_solo` (`2026-12-14T08:14:59.784Z`, `x-amzn-requestid` `d8905ffb-8859-454e-932e-a32a73079747`, `141,489` input tokens), `Amazon Ergo 1.0` consumed the entire `8,192`-token output allowance inside internal reasoning / incomplete tool generation and terminated with ConverseStream `stopReason: "max_tokens"`, `text_chars: 0`, and `tool_uses: 0`. `opencode` recorded `step_finish` with `"reason": "length"` and `"output": 8192`, saw no pending tool call on the assistant message, and **exited `0` cleanly at `246.1 s` (`4.1 min`) with Milestones 3–7 untouched**. Across all six uncapped `32,000`-token baseline runs (`mono#4857` `run_{a,b,c}` and `us_run_{a,b_sat,c}`), peak legitimate single-turn output ranged from **`10,468` to `16,766` tokens** (`0` `max_tokens` stops across `557` HTTP `200` turns).

### Verdict on output-token reservation

**No — output-token (`maxTokens`) reservation does not explain the HTTP `429` throttling on `Amazon Ergo 1.0`.** Both the 4,096× micro-burst sweep (`16` to `65,536`) and the live agent workload runs at `8,192` vs `32,000` show that throttling tracks **attempted request cadence (RPM)** rather than `maxTokens`. Lowering `limit.output` to `8,192` yields zero throttling relief while introducing silent premature session exits (`stopReason: "max_tokens"`) whenever reasoning plus multi-hunk Rust edits exceed `8,192` output tokens.

## Workload comparison: `us.amazon.ergo-1.0` vs `global.amazon.ergo-1.0`

### Side-by-side per-run metrics (`wire maxTokens = 32,000`)

Every workload session ran inside a clean local-only APFS copy-on-write clone of `mono` under `/private/tmp` (`.jj` and `.agy` excluded, zero Git remotes) with `AGENTS.md` (`22.7 KB`) plus an `84.3 KB` 7-milestone Rust implementation and `bazel test` / `rust_clippy_aspect` specification spanning the same 12 crates as `mono#4857` (`prose-vocabulary`, `comment-classifier`, `unified-patch`, `pr-template`, `transient-error`, `jsonl-append`, `single-flight`, `timer-wheel`, `conflict-diagnosis`, `effort`, `transcript-markdown`, and `checkleft`).

For Run (b) (two concurrent sessions on `us.amazon.ergo-1.0`), we report both the warm-Bazel saturation run (`us_run_b_sat`, matching `mono#4857`'s warm-Bazel two-worker request cadence) and an initial cold-Bazel two-session run (`us_run_b`, where first-time Bzlmod JVM initialization in two uncached paths held client request demand to `7.33` RPM):

| Metric                                             | `global.` Run (a) (`11 m` solo, `mono#4857`) | `us.` Run (a) (`11 m` solo, `us_run_a`) | `global.` Run (b) (`11 m` 2× conc., `mono#4857`) | `us.` Run (b) (`11 m` 2× conc. warm, `us_run_b_sat`) | `us.` Run (b-cold) (`11 m` 2× conc. cold Bazel) | `global.` Run (c) (`22 m` solo, `mono#4857`) | `us.` Run (c) (`14.4 m` solo to `exit 0`, `us_run_c`) |
| -------------------------------------------------- | -------------------------------------------- | --------------------------------------- | ------------------------------------------------ | ---------------------------------------------------- | ----------------------------------------------- | -------------------------------------------- | ----------------------------------------------------- |
| Wall clock / active LLM span                       | `660.1 s` / `411.2 s`                        | `660.1 s` / `666.6 s`                   | `660.3 s` / `628.8 s`                            | `660.5 s` / `657.1 s`                                | `660.1 s` / `630.2 s`                           | `1,320.1 s` / `1,236.2 s`                    | **`862.2 s` (`exit 0`)** / `859.9 s`                  |
| Total HTTP requests                                | `52`                                         | `94`                                    | `173` (`87` + `86`)                              | `156` (`68` + `88`)                                  | `77` (`52` + `25`)                              | `152`                                        | `61`                                                  |
| HTTP `200` / HTTP `429` (`429` share)              | `47` / `5` (**`9.6%`**)                      | `81` / `13` (**`13.8%`**)               | `128` / `45` (**`26.0%`**)                       | `117` / `39` (**`25.0%`**)                           | `70` / `7` (**`9.1%`**)                         | `130` / `22` (**`14.5%`**)                   | `54` / `7` (**`11.5%`**)                              |
| Avg RPM (all attempts / HTTP `200`)                | `7.59` / `6.86`                              | `8.46` / `7.29`                         | `16.51` / **`12.21`**                            | `14.24` / **`10.68`**                                | `7.33` / `6.66`                                 | `7.38` / `6.31`                              | `4.26` / `3.77`                                       |
| Peak 60 s sliding RPM (all / HTTP `200`)           | `11` / `10`                                  | `15` / `13`                             | `25` / `23`                                      | `25` / `22`                                          | `19` / `19`                                     | `18` / `15`                                  | `12` / `9`                                            |
| Input tokens / req (first → mean → max)            | `34,094` → `137,810` → `186,590`             | `31,138` → `140,187` → `263,171`        | `33,737` → `201,242` → `305,338`                 | `31,126` → `113,695` → `212,675`                     | `31,138` → `95,092` → `159,337`                 | `33,944` → `175,368` → `336,436`             | `31,126` → `149,598` → `225,172`                      |
| Output tokens / req (mean / max)                   | `1,288` / `11,817`                           | `1,136` / `10,468`                      | `1,243` / `16,766`                               | `1,213` / `14,668`                                   | `1,443` / `10,123`                              | `1,034` / `14,038`                           | `1,340` / `12,452`                                    |
| Total input tokens (`uncached` + `write` + `read`) | `6,477,061`                                  | `11,214,980`                            | `25,758,960`                                     | `13,302,300`                                         | `6,656,411`                                     | `22,797,890`                                 | `8,078,289`                                           |
| Uncached input / Cache write tokens                | `188` / `186,586`                            | `320` / `263,167`                       | `512` / `548,568`                                | `468` / `399,744`                                    | `280` / `314,175`                               | `520` / `336,432`                            | `216` / `194,046`                                     |
| Cache read tokens (% of total input)               | `6,290,287` (`97.1%`)                        | `10,951,493` (`97.65%`)                 | `25,209,880` (`97.9%`)                           | `12,902,088` (`96.99%`)                              | `6,341,956` (`95.28%`)                          | `22,460,938` (`98.5%`)                       | `7,884,027` (`97.60%`)                                |
| Total output tokens                                | `60,524`                                     | `90,868`                                | `159,156`                                        | `141,904`                                            | `101,007`                                       | `134,477`                                    | `72,365`                                              |
| Avg / Peak 60 s total input TPM                    | `0.95M` / `1.57M`                            | `1.01M` / `2.07M`                       | `2.46M` / `4.01M`                                | `1.21M` / `2.63M`                                    | `0.63M` / `1.41M`                               | `1.11M` / `3.89M`                            | `0.56M` / `1.97M`                                     |
| Peak 60 s `EstimatedTPMQuotaUsage` (% of `10M`)    | `201,121` (`2.01%`)                          | `239,410` (`2.39%`)                     | `393,530` (`3.94%`)                              | `404,397` (`4.04%`)                                  | `341,685` (`3.42%`)                             | `191,024` (`1.91%`)                          | `240,106` (`2.40%`)                                   |
| Consecutive-`429` streak distribution              | `5×1` (max 1 retry)                          | `9×1, 2×2` (max 2 retries)              | `23×1, 6×2, 2×3, 1×4` (max 4 retries)            | `18×1, 5×2, 1×3, 2×4` (max 4 retries)                | `3×1, 2×2` (max 2 retries)                      | `20×1, 1×2` (max 2 retries)                  | `4×1, 1×3` (max 3 retries)                            |
| Session survival & error events                    | Survived (`0` errors)                        | Survived (`0` errors)                   | Both survived (`0` errors; `b1` `exit 0`)        | Both survived (`0` errors)                           | Both survived (`0` errors)                      | Survived (`0` errors)                        | **Completed all 7 milestones (`exit 0`, `0` errors)** |
| Verified work produced                             | `66` tools; `+858` lines (3 crates)          | `104` tools; `+2,790` lines (11 crates) | `207` tools; `+2,421` lines (11 crates)          | `148` tools; `+3,080` lines (11 crates)              | `91` tools; `+2,305` lines (11 crates)          | `165` tools; `+2,273` lines (6 crates)       | `59` tools; `+2,465` lines (all 12 crates + clippy)   |
| Estimated list cost (`global-std` vs `us.` `+10%`) | `$0.6037`                                    | `$1.0235` (`$0.9304` at `global-std`)   | `$1.9200`                                        | `$1.4442` (`$1.3129` at `global-std`)                | `$0.9749` (`$0.8863` at `global-std`)           | `$1.4983`                                    | **`$0.7660`** (`$0.6964` at `global-std`)             |

### Side-by-side HTTP `429` rate by input-size bucket

For every `429` response (which Bedrock rejects at the front door before returning `usage`), `opencode` retries the identical request payload `2–18 s` later on the same session; matching each `429` to its succeeding `200 OK` turn gives exact per-attempt input token counts across all buckets:

| Input-token bucket (`uncached + write + read`)      | `global.` Runs (a)+(b)+(c) (`mono#4857`) | `global.` @ `8,192` (`global_8192_solo`) | `us.` Run (a) (`11 m` solo) | `us.` Run (b) (`11 m` 2× warm) | `us.` Run (c) (`14.4 m` solo) | `us.` Aggregate Runs (a)+(b-warm)+(c) | `us.` `~100k` context cap (`us_cap100k_solo`)     |
| --------------------------------------------------- | ---------------------------------------- | ---------------------------------------- | --------------------------- | ------------------------------ | ----------------------------- | ------------------------------------- | ------------------------------------------------- |
| **`< 100k` tokens**                                 | `0%` _(interim solo/early-turn bucket)_  | `4 / 29` (**`13.8%`**)                   | `2 / 31` (**`6.5%`**)       | `7 / 55` (**`12.7%`**)         | `0 / 13` (**`0.0%`**)         | **`9 / 99` (`9.1%`)**                 | **`93 / 273` (`34.1%`)** _(`15.5%` pre-subagent)_ |
| **`100k – 200k` tokens**                            | `~18%–29%` _(across `100k–320k`)_        | `3 / 13` (**`23.1%`**)                   | `7 / 41` (**`17.1%`**)      | `27 / 93` (**`29.0%`**)        | `4 / 28` (**`14.3%`**)        | **`38 / 162` (`23.5%`)**              | `3 / 9` (`33.3%`) _(subagent overflow)_           |
| **`200k – 300k` tokens** (`200k–340k` on `global.`) | `~18%–29%` _(peaked at `336.4k`)_        | `0 / 0` (N/A)                            | `4 / 22` (**`18.2%`**)      | `5 / 8` (**`62.5%`**)          | `3 / 20` (**`15.0%`**)        | **`12 / 50` (`24.0%`)**               | `0 / 0` (N/A)                                     |
| **All requests combined**                           | **`72 / 377` (`19.1%`)**                 | **`7 / 42` (`16.7%`)**                   | **`13 / 94` (`13.8%`)**     | **`39 / 156` (`25.0%`)**       | **`7 / 61` (`11.5%`)**        | **`59 / 311` (`19.0%`)**              | **`96 / 282` (`34.0%`)**                          |

## Secondary result: `~100k` input-context cap (`us_cap100k_solo`)

To test directly whether keeping requests under `100k` input tokens removes `429` throttling, `us_cap100k_solo` ran the exact same 11-minute workload on `us.amazon.ergo-1.0` with `limit.context: 124000` and `limit.output: 128000` (wire `maxTokens = 32,000`), setting `opencode`'s auto-compaction trigger to `124,000 - 32,000 = 92,000` tokens (`compaction: {auto: true, prune: true}`).

Disaggregating the `282` captured proxy requests by tool-schema signature separates the three internal request streams `opencode` generated during this run:

| Stream inside `us_cap100k_solo`                    | Wire `tools_count`  | Window             | HTTP attempts | HTTP `200` | HTTP `429` (`429` rate) | Input tokens / req (mean / max) | What happened                                                                                                                                   |
| -------------------------------------------------- | ------------------- | ------------------ | ------------- | ---------- | ----------------------- | ------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------- |
| **Pure solo phase (before first `task` subagent)** | `9` (and `0` comp.) | `0.00 – 5.86 min`  | `71`          | `60`       | **`11` (`15.5%`)**      | `52,140` / **`95,727`**         | `100%` of requests `< 96k` tokens (`3` auto-compactions); rapid short-context turns (`12.12` attempted RPM) still hit `15.5%` `429`s.           |
| Primary `build` agent (full 11 m run)              | `9`                 | `0.00 – 11.00 min` | `68`          | `57`       | **`11` (`16.2%`)**      | `54,818` / **`95,727`**         | Every primary-agent turn stayed strictly under `100k` tokens; first `429` hit at Turn 9 (`62,676` tokens, `t + 39 s`).                          |
| Auto-compaction summarizer (`agent=compaction`)    | `0` (`None`)        | `0.00 – 11.00 min` | `22`          | `14`       | **`8` (`36.4%`)**       | `18,990` / `39,138`             | Extra summarization LLM calls added request-rate pressure and reset the prompt prefix (`cacheRead = 0` on the following turn).                  |
| Spawned `task` subagents                           | `7`                 | `5.86 – 11.00 min` | `192`         | `115`      | **`77` (`40.1%`)**      | `56,962` / `129,082`            | One `task` invocation fanned out concurrent subagent turns, driving aggregate demand to `25.44` RPM (`63` peak 60 s RPM) and `6`-retry streaks. |
| **Full `us_cap100k_solo` session combined**        | All                 | `0.00 – 11.00 min` | **`282`**     | **`186`**  | **`96` (`34.0%`)**      | **`53,429`** / `129,082`        | **`93 / 273` (`34.1%`) of `< 100k` requests throttled**; cache-read share fell to **`79.93%`** (`1.98M` cache-write tokens, **`$3.65`** cost).  |

**Why `< 100k` looked throttle-free in uncapped runs:** In an uncapped session (`us_run_a`, `us_run_c`, and `mono#4857` `run_a`), the session spends only its first `~12–15` turns (`60–90 s`) below `100k` tokens — right when the account's `~11–16`-request cold burst bucket starts full. By the time the cold burst bucket drains to its `~11–12` RPM steady-state refill rate, an uncapped coding session has already accumulated `> 100k` cached context tokens. Holding context below `100k` across an entire 11-minute run proves `< 100k` requests throttle at the exact same `~15.5%–34.1%` rate once the cold burst allowance is consumed, while sacrificing prompt-cache prefix stability (`$3.65` vs `$1.02` list cost for fewer completed lines).

## Recommendations

1. **Keep `global.amazon.ergo-1.0` as the Bedrock profile; do not switch to `us.amazon.ergo-1.0`.** `us.amazon.ergo-1.0` provides no throttling reduction (`19.0%` vs `19.1%` workload `429` share; `10.68` vs `12.21` two-worker admitted RPM; `11.25` vs `14.25` mean cold burst admission) and costs 10% more at regional `standard` list pricing than `global-standard`. _(Only if an emergency 2-worker split is needed prior to an AWS quota increase, pinning 1 worker to `global.amazon.ergo-1.0` and 1 worker to `us.amazon.ergo-1.0` can draw on their partially separate burst buckets — `20` combined burst admissions vs `14–16` single-profile — at a 10% cost premium on the `us.` worker.)_
2. **Keep `opencode`'s `32,000` effective wire `maxTokens` (`limit.output: 32000` or `128000`); never lower `limit.output` to `8,192`.** Output-token reservation is not active on this quota, and `8,192` causes silent premature `exit 0` truncation (`stopReason: "max_tokens"`, `0` tool calls) on reasoning + multi-hunk Rust edit turns that legitimately require `10,500–16,800` output tokens.
3. **Keep the full `1,048,568`-token context window (no `~100k` compaction cap) and deny `task` subagent fan-out (`"task": "deny"`) while RPM-constrained.** Uncapped sessions achieve `97.0%–98.5%` prompt-cache read hit rates (`$0.70–$1.04` per completed multi-crate task) and naturally moderate their request cadence as context grows. Adding `"task": "deny"` to `permission` in `opencode.json` prevents a single worker from spawning parallel subagent turns that multiply per-worker RPM demand `2–4×` against the `~11–12` RPM ceiling.
4. **Cap concurrency at `1` Bedrock worker by default (`2` maximum) until AWS Support raises the account RPM limit.** At concurrency `1`, `opencode` runs comfortably at `3.8–7.3` admitted RPM (`10%–14%` transient `429`s, `100%` absorbed in `2–8 s` backoff; `us_run_c` completed all 7 milestones across 12 crates and exited `0` in `14.4 min`). At concurrency `2`, workers saturate the `~11–12` admitted RPM ceiling (`25%–26%` `429`s, reaching Retry #4 of 5 at `18.3 s`).
5. **Pair `opencode`'s built-in 5-retry backoff with the `auth.loader` + `shell.env` plugin if running 2 concurrent workers, and file an AWS Support RPM increase case:**
   - **Transport retry & pacing settings:** Keep `opencode` `SessionProcessor`'s built-in 5-retry exponential backoff (`2.0–40.0 s`) intact and layer `mono#4857`'s `auth.loader` `fetch` wrapper (`8` full-jitter `429` retries, `2.5 s` base, `30 s` cap, `4,500–5,000 ms` minimum per-worker inter-request interval) plus `shell.env` `AWS_BEARER_TOKEN_BEDROCK` scrubbing.
   - **AWS Support case ask:** Request an unlisted **gateway Request-Rate (RPM / burst) increase** in `us-east-2` for `global.amazon.ergo-1.0` (and optionally `us.amazon.ergo-1.0`) from the observed **`~12 RPM` steady-state / `~15`-request burst** cap to **`60 RPM`** (for 3–5 concurrent workers) or **`120 RPM`** (for 8–10 concurrent workers). Note explicitly that `L-A0973153` (`10,000,000` Global cross-region TPM) and `L-6DEC8A2E` (`10,000,000` Cross-region TPM) peaked below `4.1%` (`404,397` TPM in uncapped 2-worker saturation; `916,399` TPM even under heavy cache-write compaction), `AWS/Bedrock` `InvocationThrottles` remains `0`, and `maxTokens` sweeps from `16` to `65,536` confirmed a pure front-door request-rate limit.

## Complete HTTP 429 request ID inventory (`222` events for AWS Support)

Every HTTP `429` observed across all `929` requests in this investigation (`06:49Z–08:30Z` on `2026-12-14` against `https://bedrock-runtime.us-east-2.amazonaws.com`) returned HTTP status `429`, header `x-amzn-errortype: ThrottlingException:http://internal.amazon.com/coral/com.amazon.bedrock/`, `Retry-After: null` (absent), and JSON body `{"message":"Too many requests, please wait before trying again. You have sent too many requests.  Wait before trying again."}`:

| `#`   | UTC request timestamp      | Experiment (`session`)          | Inference profile        | Wire `maxTokens` | Input tokens | `x-amzn-requestid`                     |
| ----- | -------------------------- | ------------------------------- | ------------------------ | ---------------- | ------------ | -------------------------------------- |
| `1`   | `2026-12-14T06:50:44.458Z` | `qual_exp_65536` (`s1`)         | `us.amazon.ergo-1.0`     | `65,536`         | `6,805`      | `621bb5f2-384a-42ec-b244-9cc3930db3de` |
| `2`   | `2026-12-14T06:52:53.350Z` | `burst_global_65536` (`req_11`) | `global.amazon.ergo-1.0` | `65,536`         | `27`         | `17901d32-a1f2-4af3-8cf7-dd68f0ee36ff` |
| `3`   | `2026-12-14T06:52:53.351Z` | `burst_global_65536` (`req_14`) | `global.amazon.ergo-1.0` | `65,536`         | `27`         | `5e7fc5cc-b7a0-4214-818d-8af93125cca2` |
| `4`   | `2026-12-14T06:54:11.039Z` | `burst_global_32000` (`req_02`) | `global.amazon.ergo-1.0` | `32,000`         | `27`         | `1392521a-e4b7-4ebc-8c22-032b8c3fa611` |
| `5`   | `2026-12-14T06:54:11.040Z` | `burst_global_32000` (`req_01`) | `global.amazon.ergo-1.0` | `32,000`         | `27`         | `e028dcaf-7135-4699-bc0b-708a0ddfe5df` |
| `6`   | `2026-12-14T06:54:11.041Z` | `burst_global_32000` (`req_05`) | `global.amazon.ergo-1.0` | `32,000`         | `27`         | `8cb0ebdc-3ab0-4448-b63a-fab57439bb54` |
| `7`   | `2026-12-14T06:54:11.041Z` | `burst_global_32000` (`req_18`) | `global.amazon.ergo-1.0` | `32,000`         | `27`         | `cf7cf4a7-47d8-45d7-9709-65eeb14809ec` |
| `8`   | `2026-12-14T06:55:39.214Z` | `burst_global_8192` (`req_04`)  | `global.amazon.ergo-1.0` | `8,192`          | `27`         | `0bb73197-34cf-454a-95db-e9ea6859f8d4` |
| `9`   | `2026-12-14T06:55:39.214Z` | `burst_global_8192` (`req_08`)  | `global.amazon.ergo-1.0` | `8,192`          | `27`         | `f7ac205e-3b93-4599-8ce8-7247baea8786` |
| `10`  | `2026-12-14T06:55:39.215Z` | `burst_global_8192` (`req_03`)  | `global.amazon.ergo-1.0` | `8,192`          | `27`         | `b0131fbd-6c4d-422d-8a7e-16b9b4d42989` |
| `11`  | `2026-12-14T06:55:39.215Z` | `burst_global_8192` (`req_17`)  | `global.amazon.ergo-1.0` | `8,192`          | `27`         | `abf97bee-89f4-4db8-a3ee-97b6c1e945b6` |
| `12`  | `2026-12-14T06:55:39.215Z` | `burst_global_8192` (`req_14`)  | `global.amazon.ergo-1.0` | `8,192`          | `27`         | `3d334518-5d91-4c82-9cc5-bfdd639b3705` |
| `13`  | `2026-12-14T06:56:57.098Z` | `burst_global_16` (`req_18`)    | `global.amazon.ergo-1.0` | `16`             | `26`         | `36117662-990e-40bf-b128-415664f5bba1` |
| `14`  | `2026-12-14T06:56:57.098Z` | `burst_global_16` (`req_02`)    | `global.amazon.ergo-1.0` | `16`             | `26`         | `50a4bec3-a0f8-4537-a9cc-438291881b28` |
| `15`  | `2026-12-14T06:56:57.100Z` | `burst_global_16` (`req_16`)    | `global.amazon.ergo-1.0` | `16`             | `26`         | `65e3f15e-97fc-442c-a118-2383bc5bbc47` |
| `16`  | `2026-12-14T06:56:57.100Z` | `burst_global_16` (`req_06`)    | `global.amazon.ergo-1.0` | `16`             | `26`         | `751c2823-999b-41cb-a96c-a0ac5ac9083e` |
| `17`  | `2026-12-14T06:58:13.712Z` | `burst_us_65536` (`req_12`)     | `us.amazon.ergo-1.0`     | `65,536`         | `27`         | `1939ac54-25a9-4405-a9fd-ae2975a38850` |
| `18`  | `2026-12-14T06:58:13.713Z` | `burst_us_65536` (`req_14`)     | `us.amazon.ergo-1.0`     | `65,536`         | `27`         | `456d5e31-f82a-47a4-a5a0-983dade77f6b` |
| `19`  | `2026-12-14T06:58:13.713Z` | `burst_us_65536` (`req_05`)     | `us.amazon.ergo-1.0`     | `65,536`         | `27`         | `eb0e6b59-90d8-463c-85b4-ad023a654ce3` |
| `20`  | `2026-12-14T06:58:13.713Z` | `burst_us_65536` (`req_01`)     | `us.amazon.ergo-1.0`     | `65,536`         | `27`         | `52dbde86-82a1-4033-88bf-889d705bd6f9` |
| `21`  | `2026-12-14T06:58:13.713Z` | `burst_us_65536` (`req_02`)     | `us.amazon.ergo-1.0`     | `65,536`         | `27`         | `40962017-de1e-4c38-8d01-b556f3e55d59` |
| `22`  | `2026-12-14T06:58:13.714Z` | `burst_us_65536` (`req_17`)     | `us.amazon.ergo-1.0`     | `65,536`         | `27`         | `f5ac8172-b7b0-4be1-a56c-3cbb3fda28b3` |
| `23`  | `2026-12-14T06:59:29.954Z` | `burst_us_32000` (`req_08`)     | `us.amazon.ergo-1.0`     | `32,000`         | `27`         | `59ba6d0f-dae7-4a14-868e-28a28044e8e3` |
| `24`  | `2026-12-14T06:59:29.954Z` | `burst_us_32000` (`req_02`)     | `us.amazon.ergo-1.0`     | `32,000`         | `27`         | `78e1ec8c-2cb7-4e5e-bafa-49f8d12b1206` |
| `25`  | `2026-12-14T06:59:29.954Z` | `burst_us_32000` (`req_04`)     | `us.amazon.ergo-1.0`     | `32,000`         | `27`         | `4aa1b1be-5673-4dcc-9455-b3967454a749` |
| `26`  | `2026-12-14T06:59:29.954Z` | `burst_us_32000` (`req_17`)     | `us.amazon.ergo-1.0`     | `32,000`         | `27`         | `ded29f98-ef24-40cf-a70c-04ba4eb6ad61` |
| `27`  | `2026-12-14T06:59:29.955Z` | `burst_us_32000` (`req_05`)     | `us.amazon.ergo-1.0`     | `32,000`         | `27`         | `06976350-50a3-433a-8ff6-0b98c0b59bac` |
| `28`  | `2026-12-14T06:59:29.955Z` | `burst_us_32000` (`req_15`)     | `us.amazon.ergo-1.0`     | `32,000`         | `27`         | `30bb7d92-82a8-43e0-b97e-95dcf07799ce` |
| `29`  | `2026-12-14T06:59:29.955Z` | `burst_us_32000` (`req_06`)     | `us.amazon.ergo-1.0`     | `32,000`         | `27`         | `eda36d09-cac9-4737-a5b3-ff1dc81105cb` |
| `30`  | `2026-12-14T06:59:29.955Z` | `burst_us_32000` (`req_09`)     | `us.amazon.ergo-1.0`     | `32,000`         | `27`         | `91a40083-b7fd-44b2-882c-7440b1fa06f5` |
| `31`  | `2026-12-14T07:00:46.759Z` | `burst_us_8192` (`req_02`)      | `us.amazon.ergo-1.0`     | `8,192`          | `27`         | `7decc640-f4aa-445b-9672-405e96cd3ac7` |
| `32`  | `2026-12-14T07:00:46.759Z` | `burst_us_8192` (`req_18`)      | `us.amazon.ergo-1.0`     | `8,192`          | `27`         | `6131a614-6122-4b30-8f37-2b8dc8b6ebc5` |
| `33`  | `2026-12-14T07:00:46.760Z` | `burst_us_8192` (`req_15`)      | `us.amazon.ergo-1.0`     | `8,192`          | `27`         | `82a8325f-e766-48da-be0f-c89d9a663e29` |
| `34`  | `2026-12-14T07:00:46.760Z` | `burst_us_8192` (`req_10`)      | `us.amazon.ergo-1.0`     | `8,192`          | `27`         | `f16617d3-0e75-49bd-a3b6-a95d4575b29c` |
| `35`  | `2026-12-14T07:00:46.760Z` | `burst_us_8192` (`req_11`)      | `us.amazon.ergo-1.0`     | `8,192`          | `27`         | `402bb967-a51b-4551-9940-1cb4a9bfe6ba` |
| `36`  | `2026-12-14T07:02:07.358Z` | `burst_us_16` (`req_17`)        | `us.amazon.ergo-1.0`     | `16`             | `26`         | `b1efac4f-dda4-4610-8075-9cef288fcdca` |
| `37`  | `2026-12-14T07:02:07.358Z` | `burst_us_16` (`req_01`)        | `us.amazon.ergo-1.0`     | `16`             | `26`         | `1d017ea4-9653-4be7-8f6f-aa8ff28f9225` |
| `38`  | `2026-12-14T07:02:07.358Z` | `burst_us_16` (`req_07`)        | `us.amazon.ergo-1.0`     | `16`             | `26`         | `7eb9fea5-50e8-49a3-8e29-a335cb6a9eaf` |
| `39`  | `2026-12-14T07:02:07.359Z` | `burst_us_16` (`req_05`)        | `us.amazon.ergo-1.0`     | `16`             | `26`         | `d61eb597-7632-4556-b97f-6f6365613596` |
| `40`  | `2026-12-14T07:02:07.359Z` | `burst_us_16` (`req_04`)        | `us.amazon.ergo-1.0`     | `16`             | `26`         | `ccc3a851-1788-4361-9c0f-caaad85b8837` |
| `41`  | `2026-12-14T07:02:07.359Z` | `burst_us_16` (`req_03`)        | `us.amazon.ergo-1.0`     | `16`             | `26`         | `90bca5a7-8eb6-4b99-8897-4fc05119e4a4` |
| `42`  | `2026-12-14T07:02:07.360Z` | `burst_us_16` (`req_08`)        | `us.amazon.ergo-1.0`     | `16`             | `26`         | `1cf161e5-58d4-4ea7-a6c8-2f4c852a9f86` |
| `43`  | `2026-12-14T07:02:07.360Z` | `burst_us_16` (`req_18`)        | `us.amazon.ergo-1.0`     | `16`             | `26`         | `89d969e8-a419-49b0-8484-31b9d989c9cc` |
| `44`  | `2026-12-14T07:04:57.486Z` | `us_run_a` (`s1`)               | `us.amazon.ergo-1.0`     | `32,000`         | `51,658`     | `e5684109-8fb9-40eb-ad48-620fa79c5b65` |
| `45`  | `2026-12-14T07:07:55.386Z` | `us_run_a` (`s1`)               | `us.amazon.ergo-1.0`     | `32,000`         | `96,727`     | `4104c287-141d-4abd-b58f-098eeffb73d6` |
| `46`  | `2026-12-14T07:08:35.844Z` | `us_run_a` (`s1`)               | `us.amazon.ergo-1.0`     | `32,000`         | `102,393`    | `cd86fd54-f019-4fbf-8b40-251b654bef3a` |
| `47`  | `2026-12-14T07:09:35.059Z` | `us_run_a` (`s1`)               | `us.amazon.ergo-1.0`     | `32,000`         | `137,046`    | `4faf5c80-2058-496e-afdb-9363a39d455d` |
| `48`  | `2026-12-14T07:10:52.140Z` | `us_run_a` (`s1`)               | `us.amazon.ergo-1.0`     | `32,000`         | `161,537`    | `99ac86ab-23a0-46d7-863d-ec3cbade709e` |
| `49`  | `2026-12-14T07:11:12.027Z` | `us_run_a` (`s1`)               | `us.amazon.ergo-1.0`     | `32,000`         | `167,683`    | `3517d628-aa1a-4fad-bed0-e6b97bfdb383` |
| `50`  | `2026-12-14T07:11:39.931Z` | `us_run_a` (`s1`)               | `us.amazon.ergo-1.0`     | `32,000`         | `173,106`    | `b73acaaf-4d72-4bbd-b5cf-6907c54a34f8` |
| `51`  | `2026-12-14T07:11:42.733Z` | `us_run_a` (`s1`)               | `us.amazon.ergo-1.0`     | `32,000`         | `173,106`    | `db7324ee-5fb1-463d-a39b-58b2eb4e5da5` |
| `52`  | `2026-12-14T07:12:22.599Z` | `us_run_a` (`s1`)               | `us.amazon.ergo-1.0`     | `32,000`         | `177,710`    | `9c65b864-0b67-4015-9cf0-fe9589a3e0cc` |
| `53`  | `2026-12-14T07:12:42.070Z` | `us_run_a` (`s1`)               | `us.amazon.ergo-1.0`     | `32,000`         | `219,809`    | `7882e212-17c1-4ef8-a02c-829c7cbeaf8e` |
| `54`  | `2026-12-14T07:13:52.151Z` | `us_run_a` (`s1`)               | `us.amazon.ergo-1.0`     | `32,000`         | `255,244`    | `04e40363-d878-4548-a3bc-37975e958af6` |
| `55`  | `2026-12-14T07:13:54.695Z` | `us_run_a` (`s1`)               | `us.amazon.ergo-1.0`     | `32,000`         | `255,244`    | `54739f04-24a2-40f6-b642-23d1922cc91f` |
| `56`  | `2026-12-14T07:14:49.609Z` | `us_run_a` (`s1`)               | `us.amazon.ergo-1.0`     | `32,000`         | `263,171`    | `b3da27e5-4c8a-4c65-9ead-30ca832f140f` |
| `57`  | `2026-12-14T07:19:38.238Z` | `us_run_b` (`s2`)               | `us.amazon.ergo-1.0`     | `32,000`         | `111,571`    | `faff9b6a-9d31-4db3-9c48-26669082cc1f` |
| `58`  | `2026-12-14T07:19:41.051Z` | `us_run_b` (`s2`)               | `us.amazon.ergo-1.0`     | `32,000`         | `111,571`    | `186f1367-5d12-4061-9465-5accb34de1d9` |
| `59`  | `2026-12-14T07:19:57.140Z` | `us_run_b` (`s1`)               | `us.amazon.ergo-1.0`     | `32,000`         | `96,773`     | `d1dcbca2-e53c-430a-bf74-03182508351f` |
| `60`  | `2026-12-14T07:19:59.656Z` | `us_run_b` (`s1`)               | `us.amazon.ergo-1.0`     | `32,000`         | `96,773`     | `72c96ccb-7978-42d1-9557-88ec2bc34e43` |
| `61`  | `2026-12-14T07:20:10.400Z` | `us_run_b` (`s1`)               | `us.amazon.ergo-1.0`     | `32,000`         | `98,387`     | `3749d112-b528-449a-a461-fbbf18d766c7` |
| `62`  | `2026-12-14T07:22:04.295Z` | `us_run_b` (`s1`)               | `us.amazon.ergo-1.0`     | `32,000`         | `105,841`    | `ed4bd4cf-5587-49b1-82f4-02aa7479e457` |
| `63`  | `2026-12-14T07:23:08.551Z` | `us_run_b` (`s2`)               | `us.amazon.ergo-1.0`     | `32,000`         | `129,731`    | `e5c235cd-fe85-4129-802a-313c324a02bf` |
| `64`  | `2026-12-14T07:31:11.701Z` | `us_run_b_sat` (`s1`)           | `us.amazon.ergo-1.0`     | `32,000`         | `62,346`     | `ad14b51d-7102-41a1-a051-caf00e71524d` |
| `65`  | `2026-12-14T07:31:20.416Z` | `us_run_b_sat` (`s2`)           | `us.amazon.ergo-1.0`     | `32,000`         | `55,312`     | `9f8bf1af-6a7c-4f5b-85bc-ec1960dae701` |
| `66`  | `2026-12-14T07:31:42.809Z` | `us_run_b_sat` (`s2`)           | `us.amazon.ergo-1.0`     | `32,000`         | `59,991`     | `06096eb6-0386-4f83-bfec-489a23f3e977` |
| `67`  | `2026-12-14T07:31:49.490Z` | `us_run_b_sat` (`s2`)           | `us.amazon.ergo-1.0`     | `32,000`         | `62,009`     | `ecdb893a-72a6-4dc7-9e82-5192aaa88124` |
| `68`  | `2026-12-14T07:33:49.059Z` | `us_run_b_sat` (`s1`)           | `us.amazon.ergo-1.0`     | `32,000`         | `82,915`     | `33214d2c-c78e-4728-aa2c-2a0c1b616862` |
| `69`  | `2026-12-14T07:34:04.543Z` | `us_run_b_sat` (`s2`)           | `us.amazon.ergo-1.0`     | `32,000`         | `67,224`     | `ffbad711-d4ec-4004-8a81-f17b005a753f` |
| `70`  | `2026-12-14T07:34:07.006Z` | `us_run_b_sat` (`s2`)           | `us.amazon.ergo-1.0`     | `32,000`         | `67,224`     | `a97a49c1-1a7a-4597-81d4-461d8ce42f3d` |
| `71`  | `2026-12-14T07:34:36.573Z` | `us_run_b_sat` (`s1`)           | `us.amazon.ergo-1.0`     | `32,000`         | `106,814`    | `a77d9b1e-be33-417c-b5de-08c4ea574945` |
| `72`  | `2026-12-14T07:34:45.237Z` | `us_run_b_sat` (`s2`)           | `us.amazon.ergo-1.0`     | `32,000`         | `116,748`    | `5cbca181-d21a-4d95-b6dc-31f479fd4e6c` |
| `73`  | `2026-12-14T07:35:02.890Z` | `us_run_b_sat` (`s1`)           | `us.amazon.ergo-1.0`     | `32,000`         | `114,181`    | `f4bec0f0-88a3-4c86-ba73-895d4a111b06` |
| `74`  | `2026-12-14T07:35:05.266Z` | `us_run_b_sat` (`s1`)           | `us.amazon.ergo-1.0`     | `32,000`         | `114,181`    | `a0859710-012f-496e-8f42-e0d3e3180af0` |
| `75`  | `2026-12-14T07:36:01.529Z` | `us_run_b_sat` (`s1`)           | `us.amazon.ergo-1.0`     | `32,000`         | `115,856`    | `a805ec27-4e68-48e7-927a-a8bd96fe60bf` |
| `76`  | `2026-12-14T07:36:06.512Z` | `us_run_b_sat` (`s1`)           | `us.amazon.ergo-1.0`     | `32,000`         | `116,059`    | `9b0bb1fd-23f9-47e1-a70b-24777920bf0f` |
| `77`  | `2026-12-14T07:36:09.270Z` | `us_run_b_sat` (`s1`)           | `us.amazon.ergo-1.0`     | `32,000`         | `116,059`    | `d45a1d16-5961-4560-9d24-0f5c2dc9846b` |
| `78`  | `2026-12-14T07:36:13.987Z` | `us_run_b_sat` (`s1`)           | `us.amazon.ergo-1.0`     | `32,000`         | `116,059`    | `947bb7a8-49d6-44f2-92a7-bbadd722e1ea` |
| `79`  | `2026-12-14T07:37:06.073Z` | `us_run_b_sat` (`s1`)           | `us.amazon.ergo-1.0`     | `32,000`         | `117,221`    | `cf6a98fa-d9d6-45a0-9ad3-f628baf1e705` |
| `80`  | `2026-12-14T07:37:08.625Z` | `us_run_b_sat` (`s1`)           | `us.amazon.ergo-1.0`     | `32,000`         | `117,221`    | `c7dd5e1f-a027-4e84-ac7a-5bbc5e73f7e7` |
| `81`  | `2026-12-14T07:37:09.463Z` | `us_run_b_sat` (`s2`)           | `us.amazon.ergo-1.0`     | `32,000`         | `133,598`    | `df0154ac-6b13-4f68-8766-56507f31cbeb` |
| `82`  | `2026-12-14T07:37:12.046Z` | `us_run_b_sat` (`s2`)           | `us.amazon.ergo-1.0`     | `32,000`         | `133,598`    | `20592677-bd5e-4b29-ade5-cb85da64b022` |
| `83`  | `2026-12-14T07:37:20.344Z` | `us_run_b_sat` (`s2`)           | `us.amazon.ergo-1.0`     | `32,000`         | `154,360`    | `05a30ca2-9cd3-415d-be10-1bebc4086603` |
| `84`  | `2026-12-14T07:38:01.309Z` | `us_run_b_sat` (`s1`)           | `us.amazon.ergo-1.0`     | `32,000`         | `120,039`    | `a2174127-f469-44ce-b3bf-fb6f55b90b97` |
| `85`  | `2026-12-14T07:38:18.601Z` | `us_run_b_sat` (`s1`)           | `us.amazon.ergo-1.0`     | `32,000`         | `120,661`    | `90de2f99-3878-470f-9800-b23a4f2b1b00` |
| `86`  | `2026-12-14T07:38:26.340Z` | `us_run_b_sat` (`s1`)           | `us.amazon.ergo-1.0`     | `32,000`         | `139,446`    | `4d1c1292-7e57-4800-b3d9-0b54b87104be` |
| `87`  | `2026-12-14T07:38:28.747Z` | `us_run_b_sat` (`s1`)           | `us.amazon.ergo-1.0`     | `32,000`         | `139,446`    | `e5541a58-9cc0-4f2f-8dba-0306b9ca2e5d` |
| `88`  | `2026-12-14T07:38:33.524Z` | `us_run_b_sat` (`s1`)           | `us.amazon.ergo-1.0`     | `32,000`         | `139,446`    | `4730dac5-623b-44ad-8d65-9757084cd23d` |
| `89`  | `2026-12-14T07:38:43.307Z` | `us_run_b_sat` (`s1`)           | `us.amazon.ergo-1.0`     | `32,000`         | `139,446`    | `261c6f1c-e150-4094-a94a-9853c73a9e51` |
| `90`  | `2026-12-14T07:38:56.053Z` | `us_run_b_sat` (`s2`)           | `us.amazon.ergo-1.0`     | `32,000`         | `188,907`    | `bb0966d0-83b4-472b-a086-585eba2999ac` |
| `91`  | `2026-12-14T07:38:58.575Z` | `us_run_b_sat` (`s2`)           | `us.amazon.ergo-1.0`     | `32,000`         | `188,907`    | `61a09672-429a-4776-a5bd-745bbabc82f5` |
| `92`  | `2026-12-14T07:39:13.373Z` | `us_run_b_sat` (`s2`)           | `us.amazon.ergo-1.0`     | `32,000`         | `192,134`    | `9f50db8d-1323-48ca-a9fa-f72a52164c10` |
| `93`  | `2026-12-14T07:39:24.575Z` | `us_run_b_sat` (`s1`)           | `us.amazon.ergo-1.0`     | `32,000`         | `151,517`    | `e5311c28-6e89-4060-8bd7-26c956106e07` |
| `94`  | `2026-12-14T07:40:10.341Z` | `us_run_b_sat` (`s1`)           | `us.amazon.ergo-1.0`     | `32,000`         | `169,608`    | `4320f198-f877-476f-b6cf-2b398e8cfe4c` |
| `95`  | `2026-12-14T07:40:25.281Z` | `us_run_b_sat` (`s2`)           | `us.amazon.ergo-1.0`     | `32,000`         | `195,114`    | `ceefd7b1-fe16-4887-80df-f7daa86044b8` |
| `96`  | `2026-12-14T07:40:32.069Z` | `us_run_b_sat` (`s2`)           | `us.amazon.ergo-1.0`     | `32,000`         | `208,551`    | `ee770e96-13c2-4d04-be60-59bd68ea68b8` |
| `97`  | `2026-12-14T07:40:51.581Z` | `us_run_b_sat` (`s1`)           | `us.amazon.ergo-1.0`     | `32,000`         | `182,274`    | `07795ee5-39f4-4c03-b94a-4bba39fcad3a` |
| `98`  | `2026-12-14T07:40:59.309Z` | `us_run_b_sat` (`s2`)           | `us.amazon.ergo-1.0`     | `32,000`         | `216,917`    | `3b32d728-1f6c-4013-971c-359ae9440ffb` |
| `99`  | `2026-12-14T07:41:01.769Z` | `us_run_b_sat` (`s2`)           | `us.amazon.ergo-1.0`     | `32,000`         | `216,917`    | `0bd25e51-8d10-479e-9abd-935b0b2549f9` |
| `100` | `2026-12-14T07:41:06.783Z` | `us_run_b_sat` (`s2`)           | `us.amazon.ergo-1.0`     | `32,000`         | `216,917`    | `21a39029-c20a-407e-bcb5-6ce5cebe8668` |
| `101` | `2026-12-14T07:41:15.520Z` | `us_run_b_sat` (`s2`)           | `us.amazon.ergo-1.0`     | `32,000`         | `216,917`    | `67fd67d8-f293-47af-a2c5-5350255bcaec` |
| `102` | `2026-12-14T07:41:17.514Z` | `us_run_b_sat` (`s1`)           | `us.amazon.ergo-1.0`     | `32,000`         | `193,383`    | `e686cb02-463a-4cec-81ff-f688b197652e` |
| `103` | `2026-12-14T07:47:09.586Z` | `us_run_c` (`s1`)               | `us.amazon.ergo-1.0`     | `32,000`         | `106,800`    | `3806edd3-a84c-4029-a120-72365e94eeab` |
| `104` | `2026-12-14T07:47:14.850Z` | `us_run_c` (`s1`)               | `us.amazon.ergo-1.0`     | `32,000`         | `107,246`    | `8e5904ad-e182-4058-9d72-074c2a714a07` |
| `105` | `2026-12-14T07:47:30.446Z` | `us_run_c` (`s1`)               | `us.amazon.ergo-1.0`     | `32,000`         | `108,403`    | `11f1c0a5-2a7e-4b1f-aceb-e4b4121a87e6` |
| `106` | `2026-12-14T07:48:54.674Z` | `us_run_c` (`s1`)               | `us.amazon.ergo-1.0`     | `32,000`         | `148,509`    | `c5829187-926d-49d9-a7c0-1639d4bbd5b4` |
| `107` | `2026-12-14T07:56:01.932Z` | `us_run_c` (`s1`)               | `us.amazon.ergo-1.0`     | `32,000`         | `215,516`    | `e9d7ce9e-90d4-4df1-b395-4250a8f1beaf` |
| `108` | `2026-12-14T07:56:04.750Z` | `us_run_c` (`s1`)               | `us.amazon.ergo-1.0`     | `32,000`         | `215,516`    | `9a84dcf1-ae1d-48f6-9abc-920c795f1913` |
| `109` | `2026-12-14T07:56:09.464Z` | `us_run_c` (`s1`)               | `us.amazon.ergo-1.0`     | `32,000`         | `215,516`    | `9d90ba73-04a1-409c-939b-50a4c01f8b09` |
| `110` | `2026-12-14T07:59:40.254Z` | `us_8192_solo` (`s1`)           | `us.amazon.ergo-1.0`     | `8,192`          | `66,894`     | `3de71606-2831-4e19-8d91-5c27f3cd0757` |
| `111` | `2026-12-14T08:08:35.506Z` | `us_8192_solo` (`s1`)           | `us.amazon.ergo-1.0`     | `8,192`          | `107,782`    | `9b95394f-5078-4012-bc3e-faa2215134d2` |
| `112` | `2026-12-14T08:11:35.844Z` | `global_8192_solo` (`s1`)       | `global.amazon.ergo-1.0` | `8,192`          | `55,132`     | `43303658-e8d5-49b2-bbfd-098649d76efa` |
| `113` | `2026-12-14T08:12:08.408Z` | `global_8192_solo` (`s1`)       | `global.amazon.ergo-1.0` | `8,192`          | `66,016`     | `9c5a8d1d-fec9-4402-89bd-15e5b9aae460` |
| `114` | `2026-12-14T08:12:11.035Z` | `global_8192_solo` (`s1`)       | `global.amazon.ergo-1.0` | `8,192`          | `66,016`     | `63ab9f7e-8493-41bc-bbfb-9e2779ae368c` |
| `115` | `2026-12-14T08:13:09.147Z` | `global_8192_solo` (`s1`)       | `global.amazon.ergo-1.0` | `8,192`          | `88,584`     | `e80807c5-bb1b-4b2f-9f0e-91bb3fb7d2a0` |
| `116` | `2026-12-14T08:13:55.390Z` | `global_8192_solo` (`s1`)       | `global.amazon.ergo-1.0` | `8,192`          | `103,041`    | `1957fc92-76c6-4dc4-a412-a1875159156a` |
| `117` | `2026-12-14T08:14:21.191Z` | `global_8192_solo` (`s1`)       | `global.amazon.ergo-1.0` | `8,192`          | `131,218`    | `896e59d8-a93c-4979-9bd6-c40a3e0e88b0` |
| `118` | `2026-12-14T08:14:37.405Z` | `global_8192_solo` (`s1`)       | `global.amazon.ergo-1.0` | `8,192`          | `135,887`    | `d65337ea-3685-4cae-898b-bf5552ac8722` |
| `119` | `2026-12-14T08:17:33.799Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `62,676`     | `6b01598e-f0b1-4b5b-b6f8-55e0768731e3` |
| `120` | `2026-12-14T08:17:40.119Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `64,464`     | `7f6170e7-91c7-4b24-9687-43b1a8b10242` |
| `121` | `2026-12-14T08:18:04.409Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `69,172`     | `14ce3f12-2f44-490d-8a2f-dbe31d315a12` |
| `122` | `2026-12-14T08:18:33.515Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `74,684`     | `923961ed-f07e-4bfe-9928-552e20bb64a5` |
| `123` | `2026-12-14T08:18:36.289Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `74,684`     | `caabebfb-3429-40de-aa9f-4c51df0785dc` |
| `124` | `2026-12-14T08:18:41.166Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `74,684`     | `1cb77a23-03d9-4adc-a646-04b39f6a4829` |
| `125` | `2026-12-14T08:19:25.741Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `26,688`     | `d2e5fae7-19e0-4565-bb14-df65091eafe8` |
| `126` | `2026-12-14T08:19:32.896Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `30,349`     | `7a739f87-8295-4070-9e8a-caa341f5cee9` |
| `127` | `2026-12-14T08:20:44.407Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `30,750`     | `c5cd8123-7099-46a6-aa93-e4fd16fe93b6` |
| `128` | `2026-12-14T08:21:07.222Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `37,558`     | `767fac38-9a22-4dea-9e6c-0217c2c22898` |
| `129` | `2026-12-14T08:21:46.999Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `54,444`     | `94780fac-a3d5-4575-87d6-5f8e396b9ae0` |
| `130` | `2026-12-14T08:22:55.148Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `52,629`     | `c7690f44-dc12-4eb0-90af-f9d9d6f00672` |
| `131` | `2026-12-14T08:22:55.776Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `52,629`     | `220e5133-f759-4bdb-8942-41f77550c5c9` |
| `132` | `2026-12-14T08:22:57.265Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `52,629`     | `0c1ac6cc-160c-4769-9f78-62d7993f6bb6` |
| `133` | `2026-12-14T08:22:57.713Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `20,106`     | `0accd48d-6b82-4e54-bdfd-47bc02c55433` |
| `134` | `2026-12-14T08:22:58.365Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `20,106`     | `c3ff150c-0b69-414e-9633-388c495e9dee` |
| `135` | `2026-12-14T08:23:01.370Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `37,567`     | `7b7975d2-ea20-4ed7-ad3b-8ccf172a21af` |
| `136` | `2026-12-14T08:23:02.965Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `47,387`     | `333f0a3e-3514-4055-9dff-5eee7ec8542b` |
| `137` | `2026-12-14T08:23:06.152Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `72,540`     | `ea09bbe6-8cb4-49c3-8bd8-b7db6e449a05` |
| `138` | `2026-12-14T08:23:08.602Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `78,426`     | `fff583f2-f2e5-4c1c-a74e-fdca32ea9469` |
| `139` | `2026-12-14T08:23:17.386Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `78,657`     | `9776000e-5af7-4398-9956-dc1b899deb5f` |
| `140` | `2026-12-14T08:23:18.046Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `25,978`     | `bf3221bf-24c3-40b2-9814-6954df47ea29` |
| `141` | `2026-12-14T08:23:19.834Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `84,829`     | `a68b1e9a-572e-4743-9e71-4ff8f78f95f2` |
| `142` | `2026-12-14T08:23:20.785Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `89,368`     | `6bb994d0-49e5-431c-a046-630ca06bb518` |
| `143` | `2026-12-14T08:23:24.028Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `92,848`     | `c47c0932-b5bd-4ee5-8628-c33775bf91e0` |
| `144` | `2026-12-14T08:23:43.003Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `42,018`     | `e1f664d5-4566-47c3-ba04-17d216d24381` |
| `145` | `2026-12-14T08:23:46.194Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `48,052`     | `a54f620c-315d-44af-836d-e46b626380a8` |
| `146` | `2026-12-14T08:23:48.935Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `48,052`     | `d33db4e8-73c9-49e7-80b7-c92d335ee766` |
| `147` | `2026-12-14T08:24:03.737Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `58,937`     | `e3ca9b36-2331-4319-8a33-64112f3f6f21` |
| `148` | `2026-12-14T08:24:04.097Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `58,937`     | `9043d3de-6742-41d6-b2d5-9ea3c21e3a68` |
| `149` | `2026-12-14T08:24:10.763Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `96,785`     | `b7fbc1a8-bc84-4257-9f92-b4d250bb66cf` |
| `150` | `2026-12-14T08:24:10.916Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `96,785`     | `6bbd4669-08aa-4d17-bd26-c1d12768a3be` |
| `151` | `2026-12-14T08:24:18.788Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `13,361`     | `c2edc27c-790d-469b-adef-008a9e6d500d` |
| `152` | `2026-12-14T08:24:26.198Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `61,844`     | `43a4540a-0a82-4ec4-9d0a-80bf693be1ef` |
| `153` | `2026-12-14T08:24:26.441Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `61,844`     | `a35700c2-1b48-49da-800f-5e3cce15d1d6` |
| `154` | `2026-12-14T08:24:28.557Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `61,844`     | `ba00df34-3fab-4abc-b183-4ff2e1195ff6` |
| `155` | `2026-12-14T08:24:30.388Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `14,665`     | `faf3d6f8-ff97-4806-a869-b0ba822492f4` |
| `156` | `2026-12-14T08:24:36.920Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `53,292`     | `1808f13f-5dcb-4912-855d-471113fb4686` |
| `157` | `2026-12-14T08:24:37.698Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `62,680`     | `49713ff6-145a-4f4d-a34e-7f6d71d63d53` |
| `158` | `2026-12-14T08:24:39.314Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `62,680`     | `81ff4fdf-7fae-44af-a6aa-82a0289a157f` |
| `159` | `2026-12-14T08:24:42.887Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `63,356`     | `768b2659-d52e-42b0-a946-73fa63e254cb` |
| `160` | `2026-12-14T08:24:45.560Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `97,947`     | `249b6a11-5868-450b-9d25-b4671dfef39a` |
| `161` | `2026-12-14T08:24:50.376Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `129,082`    | `58cab870-0316-4c7d-9f89-598da6b29f51` |
| `162` | `2026-12-14T08:24:50.407Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `129,082`    | `a8fe3b4c-7e75-40fc-a0a6-f83be142d208` |
| `163` | `2026-12-14T08:24:52.937Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `71,427`     | `3c771204-6b79-43fc-a40d-4cdda2da56cc` |
| `164` | `2026-12-14T08:24:53.476Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `71,427`     | `d0532cb3-e86e-454e-b591-abe169495b43` |
| `165` | `2026-12-14T08:24:56.104Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `71,427`     | `d30ba25c-721d-4393-ae05-6ff28ee0d3ae` |
| `166` | `2026-12-14T08:25:05.645Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `27,363`     | `90ee3e8f-0b53-454d-9156-cb4a06000da0` |
| `167` | `2026-12-14T08:25:07.562Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `27,363`     | `ea858b68-f2dc-4d88-a36a-d54513fb9bd5` |
| `168` | `2026-12-14T08:25:08.397Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `27,363`     | `656833e4-50f8-43fa-974c-5b8546c515f1` |
| `169` | `2026-12-14T08:25:15.001Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `71,245`     | `c060df98-46a3-4b3b-9ca5-f4423e435763` |
| `170` | `2026-12-14T08:25:16.562Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `71,245`     | `8e33e154-3336-4f6d-953a-b1d247e865d9` |
| `171` | `2026-12-14T08:25:17.529Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `71,245`     | `a583ab22-c6b5-4780-a432-af6d484e4148` |
| `172` | `2026-12-14T08:25:19.283Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `83,356`     | `dd5a582e-f232-482c-b414-609e9edc99cd` |
| `173` | `2026-12-14T08:25:22.298Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `83,356`     | `11b25027-766a-4898-b251-7e2591f3a02b` |
| `174` | `2026-12-14T08:25:23.561Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `83,356`     | `03b3ff21-6a2e-4910-9158-ae18077f781c` |
| `175` | `2026-12-14T08:25:24.434Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `83,356`     | `c9681b46-b02f-4441-b0a6-269a14829f1b` |
| `176` | `2026-12-14T08:25:26.146Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `83,356`     | `2b193e03-7767-43e7-99a1-780bad0be349` |
| `177` | `2026-12-14T08:25:31.148Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `87,377`     | `261cd49c-47e3-49bc-a610-204cfafd04cb` |
| `178` | `2026-12-14T08:25:33.199Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `87,377`     | `fd7907a0-70ad-490c-9114-5bbea5e94027` |
| `179` | `2026-12-14T08:25:33.801Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `87,377`     | `480bff6f-175c-4c36-83e2-470e04464900` |
| `180` | `2026-12-14T08:25:38.987Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `100,722`    | `6953b0d2-8a7f-49fb-9a73-8540b22d8c66` |
| `181` | `2026-12-14T08:25:45.155Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `15,387`     | `0b6221e4-90cf-4903-b7c2-fd6a6209c19e` |
| `182` | `2026-12-14T08:25:55.647Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `71,515`     | `cdc0fbe1-6b61-461d-8564-6ff3fd1e67e0` |
| `183` | `2026-12-14T08:25:58.023Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `19,273`     | `2ab5dde0-951e-42ef-8adb-5e3eab6cdfa1` |
| `184` | `2026-12-14T08:25:59.660Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `19,273`     | `1c16c228-b0c8-4f87-b03e-fd152a505088` |
| `185` | `2026-12-14T08:26:05.517Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `85,275`     | `8d4b5e38-4201-4b0a-9eaa-c7f82e8b15d5` |
| `186` | `2026-12-14T08:26:08.096Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `42,143`     | `eba248b0-6a5e-4ef1-956f-eff46d31bf70` |
| `187` | `2026-12-14T08:26:10.075Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `42,143`     | `d1865677-bc9a-40d3-99b0-9ab10d1da858` |
| `188` | `2026-12-14T08:26:12.863Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `42,143`     | `8f170201-9dc7-45c5-a5c4-93cd93be9bf4` |
| `189` | `2026-12-14T08:26:16.939Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `75,579`     | `a0c3dfb8-f3b9-4f4a-b782-938ec6839aec` |
| `190` | `2026-12-14T08:26:17.209Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `75,579`     | `bb792a95-0fed-4dd6-a4ac-06b8361468d2` |
| `191` | `2026-12-14T08:26:19.316Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `75,579`     | `8139a369-c5d1-4254-9930-b08bbf50f84a` |
| `192` | `2026-12-14T08:26:20.320Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `75,579`     | `8b822ab7-95d8-4cc3-87e5-b0f924f5858f` |
| `193` | `2026-12-14T08:26:23.033Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `75,579`     | `1e7db753-6016-4413-9c9f-5b15d1742464` |
| `194` | `2026-12-14T08:26:25.697Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `40,911`     | `f9006f36-eb2b-498a-94fb-18c702331065` |
| `195` | `2026-12-14T08:26:27.618Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `40,911`     | `08481afc-8592-4ed6-9366-1ea1401190be` |
| `196` | `2026-12-14T08:26:31.069Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `40,911`     | `5cd6cbd6-a6a0-4ef4-aa49-3471a8ca3e3c` |
| `197` | `2026-12-14T08:26:33.594Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `40,911`     | `828cfd06-21de-4895-8197-fa72c42e560c` |
| `198` | `2026-12-14T08:26:41.337Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `86,195`     | `b2760dbb-22ed-446d-a918-056e408d2aaf` |
| `199` | `2026-12-14T08:26:43.272Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `55,808`     | `58170f65-300a-47da-9530-66d65ede7fef` |
| `200` | `2026-12-14T08:26:45.552Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `56,603`     | `1307f5b3-273b-4a8c-a292-2c0c0964a3b2` |
| `201` | `2026-12-14T08:26:50.542Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `24,248`     | `4c4832be-cf32-4155-8c0d-1c061c2952cf` |
| `202` | `2026-12-14T08:26:50.740Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `24,248`     | `32117578-d429-46a9-8e54-6103b6be251d` |
| `203` | `2026-12-14T08:26:53.015Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `24,248`     | `30886c34-39dd-4f89-9a78-762199c11157` |
| `204` | `2026-12-14T08:26:53.245Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `24,248`     | `69aae4fe-e1ca-406f-9518-38289b70f257` |
| `205` | `2026-12-14T08:26:55.606Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `24,248`     | `1729f11d-c60d-4bb3-95d3-d6b47110fb40` |
| `206` | `2026-12-14T08:26:58.353Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `24,248`     | `65c2c48e-260b-46ab-9bf5-746e6ab3dd76` |
| `207` | `2026-12-14T08:27:00.346Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `14,182`     | `93ec558b-02ad-4920-ad2e-af6c5e92a7d7` |
| `208` | `2026-12-14T08:27:07.363Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `14,182`     | `90de3550-a535-489a-b381-7a7806e2262b` |
| `209` | `2026-12-14T08:27:10.613Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `14,182`     | `d7e655a6-fd25-420f-bdf7-c709e544021a` |
| `210` | `2026-12-14T08:27:12.372Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `14,182`     | `c82128d7-faff-4122-a6df-c30337b699b1` |
| `211` | `2026-12-14T08:27:14.932Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `14,182`     | `9777d5ab-dae7-4ea2-9b85-23c48a9d4481` |
| `212` | `2026-12-14T08:27:28.160Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `47,752`     | `23cda800-a173-4638-8342-7b729893679d` |
| `213` | `2026-12-14T08:27:28.767Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `47,752`     | `c8fb693d-eb38-4a59-aad3-5ce804dd8412` |
| `214` | `2026-12-14T08:27:43.096Z` | `us_cap100k_solo` (`s1`)        | `us.amazon.ergo-1.0`     | `32,000`         | `64,808`     | `83b38914-02c9-431e-8ce2-55ea7c2dc20c` |
| `215` | `2026-12-14T08:29:44.009Z` | `burst_dual_profile` (`g_10`)   | `global.amazon.ergo-1.0` | `8,192`          | `27`         | `42c8b734-70f6-4941-900d-1da47757e8c6` |
| `216` | `2026-12-14T08:29:44.012Z` | `burst_dual_profile` (`g_08`)   | `global.amazon.ergo-1.0` | `8,192`          | `27`         | `4e99653a-e523-43ef-ab2a-24fa9e0d96b9` |
| `217` | `2026-12-14T08:29:44.013Z` | `burst_dual_profile` (`g_11`)   | `global.amazon.ergo-1.0` | `8,192`          | `27`         | `1a07fe0e-f995-4370-8a28-1a958fc834a1` |
| `218` | `2026-12-14T08:29:44.014Z` | `burst_dual_profile` (`u_01`)   | `us.amazon.ergo-1.0`     | `8,192`          | `27`         | `b33fce15-af5f-422d-9ba8-b2eba41e25b7` |
| `219` | `2026-12-14T08:29:44.014Z` | `burst_dual_profile` (`g_12`)   | `global.amazon.ergo-1.0` | `8,192`          | `27`         | `d87d2bd9-72e2-4c84-8179-eadce6bf4aa9` |
| `220` | `2026-12-14T08:29:44.016Z` | `burst_dual_profile` (`u_02`)   | `us.amazon.ergo-1.0`     | `8,192`          | `27`         | `d16f1850-0934-41ec-b7b0-bc934431ab64` |
| `221` | `2026-12-14T08:29:44.020Z` | `burst_dual_profile` (`u_09`)   | `us.amazon.ergo-1.0`     | `8,192`          | `27`         | `fd53a797-10f1-4ab6-aef7-4412cae5d0a1` |
| `222` | `2026-12-14T08:29:44.021Z` | `burst_dual_profile` (`g_03`)   | `global.amazon.ergo-1.0` | `8,192`          | `27`         | `6f020449-81ed-4b25-a6d7-cdf6d858e489` |
