# Amazon Bedrock agent workload qualification with opencode (`global.amazon.ergo-1.0`)

- Date: 2026-12-14
- Status: viable at concurrency 1 (comfortable) to 2 (saturated ceiling) at current account quota (`opencode` `1.19.6` on `global.amazon.ergo-1.0` in `us-east-2`)
- Repository baseline: `98d12bff`
- Candidate: `opencode-ai` `1.19.6` (`opencode-darwin-arm64`, SHA-256 `caf965f08f58574a79a9b5b579856d1cf443e8ed55d310e3529ddd5ae8cf5698`)
- Target model: `global.amazon.ergo-1.0` (`Amazon Ergo 1.0` global cross-region inference profile, `us-east-2`, `1,048,568`-token context)
- Baseline reference: Codex CLI `0.169.0` against `https://bedrock-runtime.us-east-2.amazonaws.com/openai/v1` (`wire_api = "responses"`)
- Related reference: [Driver traffic split and API key storage](../driver-traffic-and-api-key-settings.md)

Driving `global.amazon.ergo-1.0` in `us-east-2` with the same Bedrock bearer API key (`AWS_BEARER_TOKEN_BEDROCK`), `opencode` `1.19.6` sustained representative multi-crate Rust coding and `bazel test` workloads across an 11-minute solo run, an 11-minute two-session concurrent run, and a 22-minute extended solo run (`305` successful turns, `55.0M` input tokens, `72` HTTP `429` responses, and zero session failures). Every `429` came from an unlisted short-window request-rate cap (~`12–15` steady-state RPM, ~`15`-request burst) rather than the account's `10,000,000` TPM quota, and `opencode`'s built-in 5-retry exponential backoff absorbed 100% of throttles.

## Verdict

**`opencode` `1.19.6` on Amazon Bedrock (`global.amazon.ergo-1.0`, `us-east-2`) is viable for Boss coding-agent workloads at the account's current quota when capped at 1 concurrent Bedrock worker (or at most 2 with extended transport retries):**

1. **Throttling still occurs, but it is non-fatal under `opencode`.** Codex CLI `0.169.0` failed after 3–21 requests because custom `[model_providers.*]` entries in Codex default to zero retries, turning the first HTTP `429` into an immediate fatal abort. `opencode` `1.19.6` wraps every turn in a 5-retry exponential backoff loop (`2.0–2.5 s`, `4.0–5.0 s`, `8.0–10.0 s`, `16.0–20.0 s`, `32.0–40.0 s`, spanning `62.0–77.5 s` per turn). Across `377` workload requests (`305` HTTP `200` and `72` HTTP `429`), zero turns failed: solo sessions recovered `25/26` throttled turns on Retry #1 (`~2.2 s`) and `1/26` on Retry #2 (`4.5 s`).
2. **The limit hit is a short-window Request-Rate (RPM) cap (~12–15 steady-state RPM), not TPM.** Both Bedrock ConverseStream and `/openai/v1/responses` return `"Too many requests, please wait before trying again. You have sent too many requests.  Wait before trying again."` with no `Retry-After` header. CloudWatch `EstimatedTPMQuotaUsage` (`InputTokenCount + CacheWriteInputTokenCount + 10 × OutputTokenCount`, with `0×` weight on prompt-cache reads) peaked at `393,530` TPM during two-worker saturation — **3.94%** of the account's `10,000,000` TPM Service Quota (`L-A0973153`). An 18-request concurrent probe carrying `< 500` total tokens tripped the identical `429` after 15 admitted requests.
3. **Concurrency 1 is comfortable today; concurrency 2 is the unassisted ceiling; scaling higher needs an AWS Support RPM increase.** Two concurrent workers averaged `12.21` admitted RPM against `16.51` attempted RPM (`45` `429`s in 11 minutes) and reached Retry #4 of 5 (`18.16 s` backoff) once per-request context passed `240k–305k` tokens. Running 3+ concurrent Bedrock workers without an RPM increase risks exhausting the 5-retry ceiling.
4. **Prompt caching makes workload economics very strong.** Cache reads accounted for `97.1%–98.5%` of input tokens across the three runs and are priced at `$0.00003 / 1K` (`$0.03 / 1M`, a 97% discount off `$1.00 / 1M` base input). A completed 4-crate, 63-turn implementation and `bazel test` run (`14.73M` input tokens, `1,503` lines added) cost **`$1.04`** (`~$0.26` per crate milestone), and HTTP `429` responses incur zero billed invocations or tokens.

## Provider qualification and configuration

`opencode-ai` `1.19.6` (`opencode-darwin-arm64` on Bun `1.4.4`) was installed into an isolated `/tmp` prefix without modifying global tooling, using isolated `XDG_{CONFIG,DATA,STATE,CACHE}_HOME` directories per session and reading the Bedrock bearer key only into process memory (`AWS_BEARER_TOKEN_BEDROCK`) at child spawn time.

All three candidate provider routes in `opencode` `1.19.6` were tested against `global.amazon.ergo-1.0` in `us-east-2` using a file-read tool-call turn followed by a cache-hit verification turn:

| Provider path in `opencode` `1.19.6`        | Bundled AI SDK package             | Upstream Bedrock endpoint                            | Auth with `AWS_BEARER_TOKEN_BEDROCK`                                                                                                                     | Prompt-cache accounting in `opencode`                                                                                                                                       | Caveats observed                                                                                                                                                                                                     |
| ------------------------------------------- | ---------------------------------- | ---------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Native `amazon-bedrock` (**recommended**)   | `@ai-sdk/amazon-bedrock` `4.0.166` | `POST /model/global.amazon.ergo-1.0/converse-stream` | **Works natively without SigV4.** Loader skips `fromNodeProviderChain` when `AWS_BEARER_TOKEN_BEDROCK` is set and sends `Authorization: Bearer <token>`. | Records `input`, `cache.write`, and `cache.read` accurately on every turn (`7,116` write → `7,116` read).                                                                   | Must set `models["global.amazon.ergo-1.0"]` and `small_model` (default `global.anthropic.claude-haiku-5-5` fails with `403 AccessDeniedException`). Reasoning tokens are not broken out separately (`reasoning: 0`). |
| OpenAI-compatible Chat                      | `@ai-sdk/openai-compatible`        | `POST /openai/v1/chat/completions`                   | Works via `"apiKey": "{env:AWS_BEARER_TOKEN_BEDROCK}"`.                                                                                                  | Bedrock caches upstream (`cached_tokens: 7,141` on Turn 2), and `cache.read` is recorded, but Turn 1 `cache_write_tokens` is folded into uncached `input` in `step_finish`. | Shares the same `/openai/v1` gateway and request-rate bucket.                                                                                                                                                        |
| OpenAI Responses (matches Codex `wire_api`) | `@ai-sdk/openai`                   | `POST /openai/v1/responses`                          | Works via `"apiKey": "{env:AWS_BEARER_TOKEN_BEDROCK}"`.                                                                                                  | Upstream caches (`cache_write_tokens: 6,794` → `cached_tokens: 6,794`) and surfaces `reasoning_tokens`.                                                                     | Shares the same `/openai/v1` gateway and request-rate bucket.                                                                                                                                                        |

### Qualified configuration (redacted)

Native `amazon-bedrock` was selected for the workload runs because it is `opencode`'s first-class Bedrock integration, requires no SigV4 credentials when `AWS_BEARER_TOKEN_BEDROCK` is set in the environment, and preserves exact `cache.write` and `cache.read` token breakdown in `opencode` events and exports.

Two operational settings are essential on this account:

- **Declare `global.amazon.ergo-1.0` and pin `small_model` to it.** `opencode` `1.19.6`'s bundled `models.dev` catalog does not yet list `global.amazon.ergo-1.0`, and `amazon-bedrock` defaults `small_model` to `global.anthropic.claude-haiku-5-5`, which is not enabled on this account (`HTTP 403 AccessDeniedException` on startup).
- **Pass `--title` on headless runs.** Without `--title`, `opencode run` fires a parallel `small=true` `agent=title` side request on Turn 1 (mirroring the parallel startup request seen in Codex CLI) that burns a burst-bucket slot immediately alongside the first agent turn. Passing `--title "<run-label>"` suppresses that startup side request completely.

```json
{
  "$schema": "https://opencode.ai/config.json",
  "model": "amazon-bedrock/global.amazon.ergo-1.0",
  "small_model": "amazon-bedrock/global.amazon.ergo-1.0",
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
        "global.amazon.ergo-1.0": {
          "name": "Amazon Ergo 1.0 (Global)",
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

Equivalent OpenAI-compatible `/openai/v1` provider entry (verified working if `/openai/v1/responses` parity with Codex is desired):

```json
{
  "$schema": "https://opencode.ai/config.json",
  "model": "bedrock-openai-responses/global.amazon.ergo-1.0",
  "small_model": "bedrock-openai-responses/global.amazon.ergo-1.0",
  "provider": {
    "bedrock-openai-responses": {
      "npm": "@ai-sdk/openai",
      "name": "Amazon Bedrock OpenAI Responses",
      "env": ["AWS_BEARER_TOKEN_BEDROCK"],
      "options": {
        "baseURL": "https://bedrock-runtime.us-east-2.amazonaws.com/openai/v1",
        "apiKey": "{env:AWS_BEARER_TOKEN_BEDROCK}"
      },
      "models": {
        "global.amazon.ergo-1.0": {
          "name": "Amazon Ergo 1.0 (Global)",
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

Headless invocation pattern (reading the key into the child environment only at launch):

```sh
AWS_REGION=us-east-2 \
OPENCODE_CONFIG=/path/to/opencode.json \
OPENCODE_DISABLE_AUTOUPDATE=1 \
OPENCODE_DISABLE_MODELS_FETCH=1 \
AWS_BEARER_TOKEN_BEDROCK="<read-at-runtime-from-0600-key-file>" \
opencode run --pure --auto --title "worker-run" --format json --dir /path/to/workspace "<prompt>"
```

## Workload method and per-run metrics

Each run executed inside a fresh APFS copy-on-write scratch clone of `mono` under `/tmp` (with `.jj` and `.agy` excluded and a local-only Git baseline with no remotes, so nothing could touch shared repository state or push). To match the initial `~35–44k` input-token footprint of a real Boss dispatch, every session loaded the repository's `AGENTS.md` (`22.7 KB`) plus a `~91 KB` reference and multi-milestone Rust implementation brief requiring codebase `grep`/`read` exploration, non-trivial feature and unit-test edits across 4 to 7 crates (`prose-vocabulary`, `unified-patch`, `transient-error`, `comment-classifier`, `conflict-diagnosis`, `jsonl-append`, `effort`, `transcript-markdown`, `single-flight`, `timer-wheel`, `pr-template`, and `checkleft`), `bazel test` verification, and Bazel `rust_clippy_aspect` builds.

A local streaming HTTP/1.1 pass-through telemetry relay on `127.0.0.1` forwarded traffic over TLS to `bedrock-runtime.us-east-2.amazonaws.com` using chunked streaming without buffering, recording millisecond timestamps, HTTP status codes, `x-amzn-requestid`, `x-amzn-errortype`, retry headers, ConverseStream/SSE token usage frames, and error bodies while refusing to log `Authorization` headers.

| Metric                                             | Run (a): 1 session (`run_a`)                                                  | Run (b): 2 concurrent (`aggregate`)          | Run (b) Session 1 (`run_b1`)                                                               | Run (b) Session 2 (`run_b2`)                                                               | Run (c): 1 extended session (`run_c`)                                                          |
| -------------------------------------------------- | ----------------------------------------------------------------------------- | -------------------------------------------- | ------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------ | ---------------------------------------------------------------------------------------------- |
| Wall clock / active LLM span                       | `660.1 s` (`11.0 m`) / `411.2 s`                                              | `660.3 s` (`11.0 m`) / `628.8 s`             | `623.4 s` (`10.4 m`) / `621.6 s`                                                           | `660.1 s` (`11.0 m`) / `628.8 s`                                                           | `1,320.1 s` (`22.0 m`) / `1,236.2 s`                                                           |
| Total HTTP requests                                | `52`                                                                          | `173`                                        | `87`                                                                                       | `86`                                                                                       | `152`                                                                                          |
| HTTP `200` / HTTP `429` (`429` share)              | `47` / `5` (`9.6%`)                                                           | `128` / `45` (`26.0%`)                       | `63` / `24` (`27.6%`)                                                                      | `65` / `21` (`24.4%`)                                                                      | `130` / `22` (`14.5%`)                                                                         |
| Avg RPM (all attempts / HTTP `200`)                | `7.59` / `6.86`                                                               | `16.51` / `12.21`                            | `8.40` / `6.08`                                                                            | `8.21` / `6.20`                                                                            | `7.38` / `6.31`                                                                                |
| Peak 60 s sliding RPM (all / HTTP `200`)           | `11` / `10`                                                                   | `25` / `23`                                  | `15` / `13`                                                                                | `14` / `11`                                                                                | `18` / `15`                                                                                    |
| Input tokens / req (first → mean → max)            | `34,094` → `137,810` → `186,590`                                              | `33,737` → `201,242` → `305,338`             | `33,737` → `233,812` → `305,338`                                                           | `33,810` → `169,674` → `243,238`                                                           | `33,944` → `175,368` → `336,436`                                                               |
| Output tokens / req (mean / max)                   | `1,288` / `11,817`                                                            | `1,243` / `16,766`                           | `1,217` / `14,895`                                                                         | `1,269` / `16,766`                                                                         | `1,034` / `14,038`                                                                             |
| Total input tokens (`uncached` + `write` + `read`) | `6,477,061`                                                                   | `25,758,960`                                 | `14,730,160`                                                                               | `11,028,800`                                                                               | `22,797,890`                                                                                   |
| Uncached input / Cache write tokens                | `188` / `186,586`                                                             | `512` / `548,568`                            | `252` / `305,334`                                                                          | `260` / `243,234`                                                                          | `520` / `336,432`                                                                              |
| Cache read tokens (% of total input)               | `6,290,287` (`97.1%`)                                                         | `25,209,880` (`97.9%`)                       | `14,424,574` (`97.9%`)                                                                     | `10,785,306` (`97.8%`)                                                                     | `22,460,938` (`98.5%`)                                                                         |
| Total output tokens                                | `60,524`                                                                      | `159,156`                                    | `76,661`                                                                                   | `82,495`                                                                                   | `134,477`                                                                                      |
| Avg / Peak 60 s total input TPM                    | `0.95M` / `1.57M`                                                             | `2.46M` / `4.01M`                            | `1.42M` / `2.89M`                                                                          | `1.05M` / `1.90M`                                                                          | `1.11M` / `3.89M`                                                                              |
| Avg non-cache-read input + output TPM              | `36.1K`                                                                       | `67.6K`                                      | `36.9K`                                                                                    | `31.1K`                                                                                    | `22.9K`                                                                                        |
| Consecutive-`429` streak distribution              | `5×1` (max 1 retry)                                                           | `23×1, 6×2, 2×3, 1×4` (max 4 retries)        | `14×1, 2×2, 2×3` (max 3 retries)                                                           | `9×1, 4×2, 1×4` (max 4 retries)                                                            | `20×1, 1×2` (max 2 retries)                                                                    |
| Session survival & error events                    | Survived (`0` fatal errors)                                                   | Both survived (`0` fatal errors)             | **Completed (`exit 0`)**                                                                   | Survived to 11 m cap (`0` errors)                                                          | Survived to 22 m cap (`0` errors)                                                              |
| Verified work produced (tools / code)              | `66` tools; `+858` lines across 3 crates (`bazel test` green on 3 milestones) | `207` tools; `+2,421` lines across 11 crates | `114` tools; `+1,503` lines across 4 crates (all 4 milestones `bazel test` + clippy green) | `93` tools; `+918` lines across 5 crates (`bazel test` green on 3 milestones, testing 4th) | `165` tools; `+2,273` lines across 6 crates (`bazel test` + clippy green on 6 of 7 milestones) |

## HTTP 429 evidence and quota limit identification

### Captured 429 payloads and headers

All `72` HTTP `429` responses across Runs (a), (b), and (c) on ConverseStream returned identical headers (modulo `date` and `x-amzn-requestid`) and the exact same JSON body, with **no `Retry-After`, `retry-after-ms`, or `x-ratelimit-*` headers**:

```json
{
  "status": 429,
  "path": "/model/global.amazon.ergo-1.0/converse-stream",
  "resp_headers": {
    "content-type": "application/json",
    "date": "Mon, 14 Dec 2026 04:50:38 GMT",
    "x-amzn-errortype": "ThrottlingException:http://internal.amazon.com/coral/com.amazon.bedrock/",
    "x-amzn-requestid": "02983019-c893-48ba-a1da-6d75e2a6a5c7"
  },
  "retry_after": null,
  "error_body": "{\"message\":\"Too many requests, please wait before trying again. You have sent too many requests.  Wait before trying again.\"}"
}
```

To verify the exact payload Codex CLI `0.169.0` hit without logging on `/openai/v1/responses`, an 18-request concurrent burst of minimal `129`-byte non-streaming prompts (`"Reply OK"`, `max_output_tokens: 16`) was sent to `POST /openai/v1/responses`. Requests 1–15 returned `200 OK` and requests 16–18 returned `429 Too Many Requests` (again with no `Retry-After` header) wrapping the identical Bedrock message in an OpenAI error envelope:

```json
{
  "status": 429,
  "path": "/openai/v1/responses",
  "resp_headers": {
    "content-type": "application/json",
    "date": "Mon, 14 Dec 2026 05:36:15 GMT",
    "x-amzn-requestid": "287f9d1e-b67e-4de4-90cd-1bbbf92d926d",
    "x-request-id": "287f9d1e-b67e-4de4-90cd-1bbbf92d926d"
  },
  "retry_after": null,
  "error_body": "{\"error\":{\"message\":\"Too many requests, please wait before trying again. You have sent too many requests.  Wait before trying again.\",\"type\":\"rate_limit_error\",\"param\":null,\"code\":\"rate_limit_exceeded\"}}"
}
```

Representative timestamped `429` events across all runs (every one recovered to `200 OK`):

| Run         | UTC timestamp                           | Request ID (`x-amzn-requestid`)                        | Endpoint                                        | Streak attempt  | Observed backoff before next attempt | Next attempt outcome |
| ----------- | --------------------------------------- | ------------------------------------------------------ | ----------------------------------------------- | --------------- | ------------------------------------ | -------------------- |
| `run_a`     | `2026-12-14T04:50:37.928Z`              | `02983019-c893-48ba-a1da-6d75e2a6a5c7`                 | `/model/global.amazon.ergo-1.0/converse-stream` | 1 of 1          | `2,160.0 ms`                         | `200 OK`             |
| `run_a`     | `2026-12-14T04:53:16.588Z`              | `b92bea58-456f-48e3-a7ec-684112304f82`                 | `/model/global.amazon.ergo-1.0/converse-stream` | 1 of 1          | `2,114.0 ms`                         | `200 OK`             |
| `run_a`     | `2026-12-14T04:54:12.523Z`              | `d3ca44b8-08fa-4b8b-9789-00c2abdad04d`                 | `/model/global.amazon.ergo-1.0/converse-stream` | 1 of 1          | `2,477.0 ms`                         | `200 OK`             |
| `run_b1`    | `2026-12-14T05:04:44.084Z` (`t+243.8s`) | `3`-attempt streak (`run_b1` contending with `run_b2`) | `/model/global.amazon.ergo-1.0/converse-stream` | 1–3 of 3        | `2,360 → 4,994 → 8,484 ms`           | `200 OK`             |
| `run_b2`    | `2026-12-14T05:10:38.220Z`              | `5cfa2bc4-cf98-4fdd-b426-8f50fc330698`                 | `/model/global.amazon.ergo-1.0/converse-stream` | 1 of 4          | `2,098.0 ms`                         | `429`                |
| `run_b2`    | `2026-12-14T05:10:40.810Z`              | `6a512e33-6cea-4250-b61e-7f4ae6747d03`                 | `/model/global.amazon.ergo-1.0/converse-stream` | 2 of 4          | `4,041.0 ms`                         | `429`                |
| `run_b2`    | `2026-12-14T05:10:45.276Z`              | `8555ed4e-2cec-4220-8d88-e206eea8bc03`                 | `/model/global.amazon.ergo-1.0/converse-stream` | 3 of 4          | `9,860.0 ms`                         | `429`                |
| `run_b2`    | `2026-12-14T05:10:55.587Z`              | `c025de2b-7fd5-403b-b6b1-3c2b3e091ff5`                 | `/model/global.amazon.ergo-1.0/converse-stream` | 4 of 4          | `18,155.0 ms`                        | `200 OK`             |
| `run_c`     | `2026-12-14T05:12:52.172Z`              | `9a312eaa-1929-4715-aca3-deb05587d63a`                 | `/model/global.amazon.ergo-1.0/converse-stream` | 1 of 1          | `2,138.0 ms`                         | `200 OK`             |
| `run_c`     | `2026-12-14T05:32:09.732Z`              | `c9c266d0-39c6-4547-9acc-9aecf40547f7`                 | `/model/global.amazon.ergo-1.0/converse-stream` | 1 of 1          | `2,055.0 ms`                         | `200 OK`             |
| `oai_probe` | `2026-12-14T05:36:15.459Z`              | `287f9d1e-b67e-4de4-90cd-1bbbf92d926d`                 | `/openai/v1/responses`                          | Micro-burst #16 | N/A (raw probe)                      | `429`                |

### Why the bottleneck is RPM (short-window request-rate token bucket), not TPM

Four independent lines of evidence establish that the throttling limit is an unlisted **short-window request-rate (RPM / burst) token bucket** rather than the account's TPM quota:

1. **Direct error message:** Bedrock distinguishes token-rate throttling (`"Too many tokens, please wait before trying again."`) from request-rate throttling (`"Too many requests, please wait before trying again. You have sent too many requests.  Wait before trying again."`). Every single `429` across `77` captured throttle events returned `"Too many requests..."`.
2. **Zero-token-pressure reproduction:** Firing 18 concurrent `/openai/v1/responses` requests carrying `< 500` total tokens across the entire batch admitted 15 requests and throttled requests 16–18 with the exact same `429` payload, establishing a cold burst capacity of **~15 requests**.
3. **CloudWatch `EstimatedTPMQuotaUsage` peaked below 4% of the account's 10M TPM quota:** AWS Service Quotas in `us-east-2` lists `L-A0973153` (_Global cross-region model inference tokens per minute for Amazon Ergo 1.0_) and `L-6DEC8A2E` (_Cross-region model inference tokens per minute for Amazon Ergo 1.0_) both at **`10,000,000` TPM**. Reconciling CloudWatch `EstimatedTPMQuotaUsage` against the four token metrics reveals Bedrock's exact integer TPM burndown formula for `global.amazon.ergo-1.0`:
   `EstimatedTPMQuotaUsage = InputTokenCount + CacheWriteInputTokenCount + 10 * OutputTokenCount` (`0 * CacheReadInputTokenCount`).
   Even during Run (b)'s continuous two-worker saturation (`4.01M` raw input TPM), peak 1-minute `EstimatedTPMQuotaUsage` was **`393,530` TPM (`3.94%` of `10,000,000`)**.
4. **Unlisted gateway-level RPM cap (~12–15 steady-state RPM):** Unlike `Amazon Nova 2 Lite` (`L-D5F39C2F = 20 RPM`) or `Anthropic Claude Sonnet 4.6` (`L-F6E116D7 = 10 RPM`), AWS Service Quotas exposes **no self-service RPM quota entry** for `Amazon Ergo 1.0` (`USE2-amazon.ergo-1.0-mantle-*`), and `AWS/Bedrock` `InvocationThrottles` remains `0` because `429`s are rejected at the request-rate front door ahead of model invocation metrics. Under continuous 2-session demand (`16.51` attempted RPM over 10.5 minutes), the bucket admitted **`12.21` steady-state RPM** (median `12` HTTP `200`/min, burst `19–23` early in the run, tightening to `9–12` RPM when `250k–336k`-token contexts overlapped in flight) and refilled continuously every ~`2–5 s`.

## How `opencode` handles 429s and retry/backoff configurability

### Built-in retry and backoff mechanics in `opencode` `1.19.6`

Inspection of the `opencode` `1.19.6` bundle and live telemetry confirms a two-layer architecture:

- **AI SDK transport retries are disabled (`maxRetries: 0`)** in `LLM.run` for primary agent turns (title-generation side requests pass `retries: 2`), delegating all turn-level retry state to `SessionProcessor`.
- **`SessionProcessor` retries HTTP `429`, `500`, `502`, `503`, `504`, `524`, `529`, and transient transport failures up to `5` retries (`6` total attempts per turn):**
  - If `retry-after-ms` or `retry-after` (numeric seconds or HTTP date) is present on the response, `opencode` honors that exact server-requested delay.
  - When `Retry-After` is absent (as on all Bedrock `429`s), `opencode` computes exponential backoff with `+0%` to `+25%` positive jitter: `ceil(2000 * 2^(attempt - 1) * (1 + 0.25 * rand()))` ms — yielding **`2.0–2.5 s`**, **`4.0–5.0 s`**, **`8.0–10.0 s`**, **`16.0–20.0 s`**, and **`32.0–40.0 s`** (`62.0–77.5 s` cumulative wait budget per turn before failing the session). Note that if a `429` body matched `/insufficient[-_\s]?quota|quota[-_\s]?exceeded/i`, `opencode` would classify it as non-retryable `QuotaExceeded`, whereas Bedrock's `"Too many requests..."` maps to retryable `RateLimit`.

### Retry/backoff configurability and plugin verification

`opencode.json` has **no declarative JSON fields** to tune the `5`-retry count or `2,000 ms` base delay in `SessionProcessor`. However, `opencode` `1.19.6`'s local plugin system (`"plugin": ["file:///.../bedrock-pacing-retry-plugin.mjs"]`) exposes two hooks that configure transport retry/pacing and secret hygiene cleanly without patching `opencode`:

- **`auth.loader` (`provider: "amazon-bedrock"`):** Returns options merged directly into `createAmazonBedrock(options)`, allowing a custom `fetch` wrapper to enforce a minimum inter-request interval (e.g. `4,500–5,000 ms` ≈ `12.0–13.3 RPM`) and perform `8+` transport-level full-jitter `429` retries underneath `SessionProcessor` (so transient `429`s never consume `SessionProcessor`'s 5-retry budget). Note that `opencode` invokes `auth.loader` only when `XDG_DATA_HOME/opencode/auth.json` contains a non-secret provider stub entry for `"amazon-bedrock"` while the actual bearer token remains exclusively in `process.env.AWS_BEARER_TOKEN_BEDROCK`.
- **`shell.env`:** Clears `output.env.AWS_BEARER_TOKEN_BEDROCK = ""` for child `bash` tool executions (matching Codex's `[shell_environment_policy] exclude = ["AWS_BEARER_TOKEN_BEDROCK"]`).

A live verification run with this 45-line plugin (`5,000 ms` pacing interval, `8` transport retries) right after the 18-request burst probe drained the bucket confirmed: (1) child `bash` subshells saw an empty `AWS_BEARER_TOKEN_BEDROCK` (`TOKEN_REDACTED_IN_SHELL`), (2) outbound request starts spaced at exact `5.0 s` intervals (`[5.0, 5.0, 5.0, 5.0, 5.0, 5.0, 5.0]` s), and (3) two residual post-burst `429`s were retried transparently inside `fetch` before settling into `[200, 200, 200, 200]` with zero `SessionProcessor` retry consumption.

## Comparison with Codex CLI `0.169.0` on Bedrock

| Dimension                         | Codex CLI `0.169.0` (2026-12-14 failure)                                                 | `opencode` `1.19.6` (this spike)                                                                                                                               |
| --------------------------------- | ---------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Bedrock API & model               | `/openai/v1/responses` (`wire_api = "responses"`), `global.amazon.ergo-1.0`, `us-east-2` | Native ConverseStream (`/model/global.amazon.ergo-1.0/converse-stream`) and `/openai/v1/{chat/completions,responses}` all work                                 |
| Auth mechanism                    | `AWS_BEARER_TOKEN_BEDROCK` via `env_key`                                                 | `AWS_BEARER_TOKEN_BEDROCK` read natively from environment (no SigV4 required)                                                                                  |
| Startup parallel side request     | Fired a parallel startup request on every run                                            | Fires a parallel `title` side request by default (which also `403`s on `claude-haiku-5-5` unless `small_model` is set), **completely suppressed by `--title`** |
| Initial & peak input tokens / req | `35k–44k` initial → `160k` before dying                                                  | `33.7k–34.1k` initial → **`336.4k`** sustained (`97.1%–98.5%` cache reads)                                                                                     |
| Request cadence                   | ~1 request every `4–5 s` (`~13 RPM`)                                                     | `6.1–6.9` admitted RPM per session (`12.2` admitted RPM across 2 concurrent sessions; bursts to `15–23` RPM)                                                   |
| Cumulative input tokens per run   | Died at `~2.1M` input tokens (`3–21` requests, `~114 s`)                                 | **`6.48M`** (11 m solo), **`25.76M`** (11 m 2× concurrent), **`22.80M`** (22 m solo)                                                                           |
| Behavior on first HTTP `429`      | **Fatal in `0 ms`** (`"exceeded retry limit"`, 0 retries configured on custom provider)  | **Automatic exponential backoff (`5` retries, `62–77.5 s` budget)**; `72/72` workload `429`s recovered, **`0` failed sessions**                                |
| Error diagnostic visibility       | Logged status `429` without response body                                                | Logs full `AI_APICallError` message (`"Too many requests, please wait before trying again..."`)                                                                |

## Cost summary and CloudWatch reconciliation

### Unit pricing (`us-east-2`, `global.amazon.ergo-1.0` `global-standard`)

`aws pricing get-products --region us-east-1 --service-code AmazonBedrock --filters Type=TERM_MATCH,Field=regionCode,Value=us-east-2` returns 24 `Amazon Ergo 1.0` SKUs across `global-standard`, `global-flex`, `global-batch`, `standard`, `flex`, and `batch`. Matching the `USE2-amazon.ergo-1.0-mantle-*-global-standard` usage types recorded by AWS Cost Explorer for `global.amazon.ergo-1.0`:

| Usage type (`us-east-2`, `global-standard`)                          | Price per `1K` tokens | Price per `1M` tokens | Multiplier vs base input   |
| -------------------------------------------------------------------- | --------------------- | --------------------- | -------------------------- |
| `USE2-amazon.ergo-1.0-mantle-input-tokens-global-standard`           | `$0.00100`            | `$1.00`               | `1.00×`                    |
| `USE2-amazon.ergo-1.0-mantle-cache-write-tokens-30m-global-standard` | `$0.00125`            | `$1.25`               | `1.25×` (30-minute TTL)    |
| `USE2-amazon.ergo-1.0-mantle-cache-read-tokens-global-standard`      | `$0.00003`            | `$0.03`               | **`0.03×` (97% discount)** |
| `USE2-amazon.ergo-1.0-mantle-output-tokens-global-standard`          | `$0.00300`            | `$3.00`               | `3.00×`                    |

_(Regional non-global `standard` SKUs are 10% higher: `$0.0011 / 1K` input, `$0.001375 / 1K` 30m cache-write, `$0.000033 / 1K` cache-read, `$0.0033 / 1K` output.)_

### CloudWatch vs proxy reconciliation and 429 billing check

Querying `AWS/Bedrock` (`Dimensions: Name=ModelId,Value=global.amazon.ergo-1.0`, `Period=60`, `Statistics=Sum`) in `us-east-2` matches our proxy's HTTP `200` usage counts **to the single integer invocation and token** in every run window, proving that **HTTP `429` throttled requests are not counted as invocations and incur zero billed tokens**:

| Window (UTC on `2026-12-14`)              | Proxy HTTP `200` / `429` | CloudWatch `Invocations` | `InputTokenCount` (uncached) | `CacheWriteInputTokenCount` | `CacheReadInputTokenCount` | `OutputTokenCount` | `EstimatedTPMQuotaUsage`      | `InvocationThrottles` |
| ----------------------------------------- | ------------------------ | ------------------------ | ---------------------------- | --------------------------- | -------------------------- | ------------------ | ----------------------------- | --------------------- |
| Run (a) (`04:49Z–05:00Z`)                 | `47` / `5`               | `47`                     | `188`                        | `186,586`                   | `6,290,287`                | `60,524`           | `792,014` (`max 201,121/m`)   | `0`                   |
| Run (b) (`05:00Z–05:12Z`)                 | `128` / `45`             | `128`                    | `512`                        | `548,568`                   | `25,209,880`               | `159,156`          | `2,140,640` (`max 393,530/m`) | `0`                   |
| Run (c) (`05:12Z–05:36Z`)                 | `130` / `22`             | `130`                    | `520`                        | `336,432`                   | `22,460,938`               | `134,477`          | `1,681,722` (`max 191,024/m`) | `0`                   |
| Full spike incl. probes (`04:40Z–05:40Z`) | `336` / `77`             | `336`                    | `3,486`                      | `1,114,860`                 | `54,057,497`               | `355,733`          | `4,675,676`                   | `0`                   |

### Estimated cost per run and per completed task

Arithmetic uses `cost = (uncached / 1K) * $0.001 + (cache_write / 1K) * $0.00125 + (cache_read / 1K) * $0.00003 + (output / 1K) * $0.003`:

| Scope                                                                                    | Token arithmetic (`1K` units × unit price)                                                                                       | Estimated list cost (USD)                  | Hypothetical uncached cost | Savings from 97% cache-read discount |
| ---------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------ | -------------------------- | ------------------------------------ |
| **Run (a)** (`11 m` solo, 3 crates implemented + 4th in test)                            | `0.188×$0.001` (`$0.0002`) + `186.586×$0.00125` (`$0.2332`) + `6,290.287×$0.00003` (`$0.1887`) + `60.524×$0.003` (`$0.1816`)     | **`$0.6037`**                              | `$6.6586`                  | `90.93%` (`97.12%` cache reads)      |
| **Run (b) aggregate** (`11 m`, 2 concurrent sessions)                                    | `0.512×$0.001` (`$0.0005`) + `548.568×$0.00125` (`$0.6857`) + `25,209.880×$0.00003` (`$0.7563`) + `159.156×$0.003` (`$0.4775`)   | **`$1.9200`**                              | `$26.2364`                 | `92.68%` (`97.87%` cache reads)      |
| **Run (`b1`) — completed 4-crate task (`exit 0`, `10m23s`, `63` turns, `+1,503` lines)** | `0.252×$0.001` (`$0.0003`) + `305.334×$0.00125` (`$0.3817`) + `14,424.574×$0.00003` (`$0.4327`) + `76.661×$0.003` (`$0.2300`)    | **`$1.0446`** (`~$0.26` / crate milestone) | `$14.9601`                 | `93.02%` (`97.93%` cache reads)      |
| **Run (`b2`)** (`11 m` concurrent sibling, `65` turns, `+918` lines)                     | `0.260×$0.001` (`$0.0003`) + `243.234×$0.00125` (`$0.3040`) + `10,785.306×$0.00003` (`$0.3236`) + `82.495×$0.003` (`$0.2475`)    | **`$0.8753`**                              | `$11.2763`                 | `92.24%` (`97.79%` cache reads)      |
| **Run (c)** (`22 m` extended solo, `130` turns, `+2,273` lines across 6 crates)          | `0.520×$0.001` (`$0.0005`) + `336.432×$0.00125` (`$0.4205`) + `22,460.938×$0.00003` (`$0.6738`) + `134.477×$0.003` (`$0.4034`)   | **`$1.4983`**                              | `$23.2013`                 | `93.54%` (`98.52%` cache reads)      |
| **Entire 1-hour spike (`04:40Z–05:40Z`, `336` invocations)**                             | `3.486×$0.001` (`$0.0035`) + `1,114.860×$0.00125` (`$1.3936`) + `54,057.497×$0.00003` (`$1.6217`) + `355.733×$0.003` (`$1.0672`) | **`$4.0860`**                              | `$56.2430`                 | `92.74%` (`97.97%` cache reads)      |

### Cost Explorer billed-so-far check

Querying `aws ce get-cost-and-usage` for `Amazon Bedrock` (`2026-12-12` to `2026-12-15`, `DAILY`, grouped by `USAGE_TYPE`) at `05:35Z` on `2026-12-14` shows **`$0.00` `UnblendedCost`** across all days (covered by account credits, with `2026-12-14` spike usage not yet posted due to Cost Explorer's ~24-hour ingestion lag):

- **`2026-12-12`:** `$0.00` (`526.751 K` cache-read, `112.199 K` 30m cache-write, `0.028 K` input, `1.886 K` output — `$0.1617` list-price equivalent from earlier Bedrock tests).
- **`2026-12-13`:** `$0.00` (`43.875 K` 30m cache-write, `0.020 K` input, `0.115 K` output — `$0.0552` list-price equivalent).
- **`2026-12-14` (partial, pre-lag):** `$0.00` (`0 K` posted as of `05:35Z`; `$4.0860` list-price equivalent recorded in CloudWatch from this spike).

## Recommendations

1. **Use `opencode`'s native `amazon-bedrock` provider with `small_model` pinned and `--title` (or ACP session title) supplied.** Set `model` and `small_model` to `"amazon-bedrock/global.amazon.ergo-1.0"` with `region: "us-east-2"`, `OPENCODE_DISABLE_AUTOUPDATE=1`, and `OPENCODE_DISABLE_MODELS_FETCH=1`. Always supply an explicit session title so `opencode` neither calls an unentitled default Haiku model (`403`) nor wastes a startup request slot on parallel title generation.
2. **Add a thin local `opencode` plugin for `shell.env` token scrubbing and transport-level retry headroom.** While `opencode`'s built-in 5-retry exponential backoff (`62–77.5 s` window) survived 100% of single- and dual-session throttles, two concurrent sessions with `300k`-token contexts reached Retry #4 of 5. Bundling a ~40-line `opencode` plugin that (a) clears `AWS_BEARER_TOKEN_BEDROCK` in `shell.env` so worker tool subshells never inherit the bearer token and (b) wraps `amazon-bedrock` `fetch` via `auth.loader` with `8` full-jitter retries (`2.5 s` base, `30 s` cap, ~3-minute survival budget) and optional `4.0–4.5 s` per-worker minimum request spacing removes both the secret-inheritance gap and the 5-retry cliff. _(Note: Codex CLI on Bedrock could also avoid immediate `429` death if Codex exposes a provider retry setting, though that is separate from an `opencode` integration.)_
3. **Cap Bedrock concurrency at `1` worker by default (`2` maximum) at the current account quota.** A single worker runs at `6.3–6.9` RPM (`10–14%` transient `429`s, virtually all resolved in `~2.2 s` on Retry #1, `< 3%` wall-clock overhead). Two concurrent workers saturate the ~`12.2` RPM steady-state ceiling (`26%` `429` rate) and still complete work reliably, but a third concurrent worker (`~19–25` demanded RPM) would experience sustained queuing and risk exceeding 5 retries without transport-plugin retries.
4. **Request an AWS Support RPM quota increase for `global.amazon.ergo-1.0` in `us-east-2` before scaling past 2 concurrent workers (no TPM increase needed yet):**
   - **RPM (via AWS Support case, since no self-service RPM quota code is published in Service Quotas for `Amazon Ergo 1.0`):** Request **`60 RPM`** to support **3–5 concurrent Boss workers** cleanly (each worker averages `~6.5–7.5` RPM and bursts to `~12–15` RPM during rapid `read`/`grep`/`edit` sequences), or **`120 RPM`** for **8–10 concurrent workers**.
   - **TPM (`L-A0973153` Global cross-region TPM, currently `10,000,000` TPM):** **No increase required now.** Because prompt-cache reads carry a `0×` `EstimatedTPMQuotaUsage` weight and cache hits represent ~98% of input tokens, each active worker consumes only `~100k–200k` `EstimatedTPMQuotaUsage` per minute (`< 2%` of `10M` TPM per worker), leaving headroom for ~25+ concurrent workers before `L-A0973153` needs an increase.
