# Boss asset upload investigation, 2026-12-15

Large uploads reproduced the slowdown through gh's default transport and
curl HTTP/2, while initial HTTP/1.1 controls on the same machine, repository,
draft and payload completed quickly. A later HTTP/1.1 connection was also
slow, then its retry completed quickly: protocol selection alone is not a
cure. Release uploads now report byte/rate/phase progress, reconnect slow
connections, retain a progressing final attempt and remove hidden partial
assets. HTTP/1.1 remains an explicit transport choice supported by the fast
controls. The five historical 300-second failures were spread across
`zakalwe.local-2` and `killingtime-2`, not confined to one host.

The historical logs alone cannot establish which transfer phase stalled or
identify a faulty GitHub edge. The live controls demonstrate
connection-dependent transfer performance, not a universal repository/account
bandwidth cap or an HTTP/2-only failure; they cannot distinguish GitHub's
internal edge behavior from the network path. Both directions now retain a slow final connection
as long as it makes progress, rather than exhausting every attempt against
the same fixed throughput floor. No host configuration or real release was
changed; live probes used an isolated temporary draft.

## Live protocol controls

On December 15, upload the same random file to different names on one
temporary draft, using the same credentials and network. The slow controls
remained running while the HTTP/1.1 controls completed, ruling out a universal
repository/account bandwidth limit during the comparison. Curl was 8.7.1;
gh was 2.92.0. `GODEBUG=http2client=0` was scoped to one diagnostic subprocess,
not set in CI or host configuration.

| Client                         | Payload bytes | Completion time | Average payload rate |
| ------------------------------ | ------------: | --------------: | -------------------: |
| gh api, default transport      |    10,000,000 |          1.702s |            5.87 MB/s |
| curl HTTP/1.1                  |   100,000,000 |          8.365s |           11.95 MB/s |
| gh api, HTTP/2 disabled        |   100,000,000 |          7.287s |           13.72 MB/s |
| new reqwest uploader, HTTP/1.1 |   100,000,000 |            6.4s |           15.72 MB/s |
| new reqwest uploader, HTTP/1.1 |   377,745,256 |           27.9s |           13.54 MB/s |

The 100 MB default `gh api` control failed after 728.398s with
`Upload body timed out due to inactivity (HTTP 408)`. Its achieved byte rate
is unknown because gh does not report bytes sent. This error comes from
GitHub, rather than the release tool's 300s subprocess timer. The draft's
release response omitted the failed asset, but its dedicated assets endpoint
still listed `gh-api-100mb.bin` as `starter`, with a declared size of 100 MB.
The in-flight curl HTTP/2 upload likewise appeared only in the assets list.
The size field is not a count of bytes received: it already reports the
declared payload length while the upload is incomplete.

The release-sized probe used random bytes of the same length as the ZIP,
not a rebuilt or published Boss release. At 10s, the uploader reported
322,961,408 bytes sent; at 20s, it reported all 377,745,256 bytes sent and
`awaiting server response`; GitHub then returned HTTP/1.1 201. The checksum
sidecar also uploaded successfully. This demonstrates the production path
and its progress output, not only a standalone curl workaround.

The final cleanup probe exercised a real reconnect: after removing the
failed gh upload's hidden starter, the first HTTP/1.1 attempt handed off
1,769,472 bytes in 30s (58,978 B/s) and hit the speed floor. The second
attempt removed that new starter and completed all 100 MB in 7.5s
(13,358,512 B/s), followed by its checksum sidecar in 1.1s. This confirms
both the connection variability and recovery without duplicate-name errors.

The HTTP/1.1 download control received 94,371,840 of 100,000,000 bytes in
1,904.958s (49,540 B/s) from `release-assets.githubusercontent.com`, remote
address `185.199.109.133`. Curl exited 18 because the peer closed with
5,628,160 bytes still missing. This is a measured partial transfer, not a
successful download; accepting an incomplete body would be incorrect.

## Asset size

GitHub release-asset REST metadata, captured on December 15:

| Version  |   ZIP bytes | Decimal MB | Uploaded at (UTC) |
| -------- | ----------: | ---------: | ----------------- |
| 1.0.1415 | 132,357,687 |     132.36 | Dec 14 07:45      |
| 1.0.1416 | 306,664,796 |     306.66 | Dec 14 08:16      |
| 1.0.1446 | 310,696,932 |     310.70 | Dec 15 03:40      |
| 1.0.1447 | 375,227,118 |     375.23 | Dec 15 03:56      |
| 1.0.1459 | 376,693,991 |     376.69 | Dec 15 18:14      |
| 1.0.1461 | 377,579,493 |     377.58 | Dec 15 19:10      |
| 1.0.1462 | 377,745,256 |     377.75 | Dec 15 22:41      |

The first jump coincides with bundling the coordinator's Codex runtime
([#4844](https://github.com/spinyfin/mono/pull/4844)); the second with bundling
the OpenCode Bedrock runtime
([#4965](https://github.com/spinyfin/mono/pull/4965)). These are new shipped
capabilities, not accidental upload copies. Tag comparisons identify those
packaging changes; the compressed contribution of each individual executable
was not measured. The larger ZIP still uploaded in 12–20 seconds on many runs.

## Buildkite evidence and throughput

Read 61 release-job logs with `bk job log`, selected from `bk build list` and
`bk api /pipelines/mono/builds` on main. The sample spans versions 1.0.1402
through 1.0.1462 (December 14–15). Agent suffixes denote slots, not separate
hosts: the sample covers six physical hosts.

The table below summarizes the 59 completed upload phases without retries.
Phase duration is the timestamp difference between `uploading Boss-…zip`
and `publishing boss-v…`; it includes staging, API calls and the tiny checksum
sidecar. Rate is ZIP bytes / phase duration, a conservative end-to-end rate,
not a network-interface measurement. MB means 1,000,000 bytes.

| Host          | Runs | Phase min / median / max (s) | Rate min–max (MB/s) |
| ------------- | ---: | ---------------------------: | ------------------: |
| arbitrary     |    7 |           10.6 / 21.2 / 26.7 |         11.62–19.67 |
| gravitas      |   16 |          10.5 / 24.1 / 145.4 |          2.12–18.86 |
| killingtime   |   15 |           11.4 / 18.1 / 35.0 |          8.17–20.74 |
| rascal        |   11 |           10.3 / 18.5 / 42.7 |          5.69–20.38 |
| skaffen.local |    4 |           14.3 / 17.2 / 23.0 |          9.23–19.13 |
| zakalwe.local |    6 |          16.3 / 20.3 / 208.2 |          1.81–18.87 |

For individual completed POSTs, GitHub's asset `created_at` to `updated_at`
interval gives a second, approximate transfer measurement (one-second
timestamp resolution, including server processing). This excludes staging
and the checksum upload:

| Build                                                   | Agent           | Version             | POST interval (s) | Approx. MB/s |
| ------------------------------------------------------- | --------------- | ------------------- | ----------------: | -----------: |
| [36218](https://buildkite.com/flunge/mono/builds/36218) | killingtime-2   | 1.0.1415            |                 6 |        22.06 |
| [36236](https://buildkite.com/flunge/mono/builds/36236) | killingtime-2   | 1.0.1416            |                13 |        23.59 |
| [36524](https://buildkite.com/flunge/mono/builds/36524) | gravitas-6      | 1.0.1430            |                72 |         4.27 |
| [36557](https://buildkite.com/flunge/mono/builds/36557) | gravitas-6      | 1.0.1432            |               139 |         2.21 |
| [36571](https://buildkite.com/flunge/mono/builds/36571) | gravitas-6      | 1.0.1433            |               103 |         2.99 |
| [36869](https://buildkite.com/flunge/mono/builds/36869) | arbitrary-2     | 1.0.1446            |                12 |        25.89 |
| [36883](https://buildkite.com/flunge/mono/builds/36883) | gravitas-5      | 1.0.1447            |                35 |        10.72 |
| [37048](https://buildkite.com/flunge/mono/builds/37048) | gravitas-2      | 1.0.1453            |                44 |         8.55 |
| [37225](https://buildkite.com/flunge/mono/builds/37225) | killingtime-2   | 1.0.1459            |                15 |        25.11 |
| [37259](https://buildkite.com/flunge/mono/builds/37259) | zakalwe.local-2 | 1.0.1461            |               198 |         1.91 |
| [37309](https://buildkite.com/flunge/mono/builds/37309) | killingtime-2   | 1.0.1462, attempt 3 |                14 |        26.98 |

Failures, recorded separately rather than assigning invented throughput:

| Build                                                   | Agent           | Attempts | Observed result                                             |
| ------------------------------------------------------- | --------------- | -------- | ----------------------------------------------------------- |
| [37245](https://buildkite.com/flunge/mono/builds/37245) | zakalwe.local-2 | 1, 2, 3  | Each POST hit 300s; whole phase failed after 956.2s         |
| [37309](https://buildkite.com/flunge/mono/builds/37309) | killingtime-2   | 1, 2     | Each POST hit 300s; attempt 3 succeeded; whole phase 675.6s |

Failed-attempt byte counts and rates are **unknown**: the old command emitted
none and its temporary assets were subsequently removed. A timeout proves
only that the request had not completed, not how many bytes reached GitHub.
The draft for 1.0.1462 held one completed 377,745,256-byte ZIP after attempt 3.
The failed 1.0.1460 draft was no longer available when queried (HTTP 404).

The earliest sampled slow cluster is on gravitas on December 14 around
19:15–20:18 UTC, followed by fast uploads again. The five timeouts occur on
December 15. This is intermittent across connections and hosts, not a clean
permanent regression at either packaging change. The logs also record
verification downloads on build 37309 at 80,611 and 71,361 B/s before retry;
that is independent evidence of poor connections, not upload throughput.

## What gh does, and partial uploads

The inspected CLI version is 2.92.0; the historical job logs do not print
their installed gh version. In that version,
[`apiRun` / `openUserFile`](https://github.com/cli/cli/blob/v2.92.0/pkg/cmd/api/api.go)
open the input file and supply its stat size as Content-Length.
[`httpRequest`](https://github.com/cli/cli/blob/v2.92.0/pkg/cmd/api/http.go)
passes the file reader to Go's HTTP client. The
[`go-gh` transport](https://github.com/cli/go-gh/blob/v2.13.0/pkg/api/http_client.go)
uses the default HTTP transport, with no POST retry loop or upload-progress
reporter. The ZIP is streamed, not read wholly into memory. The release tool
posts to `https://uploads.github.com/repos/spinyfin/mono/releases/<id>/assets?name=…`.
The 300s kill and three attempts come from the release tool, not gh.

[GitHub's upload contract](https://docs.github.com/en/rest/releases/assets#upload-a-release-asset)
documents empty `starter` assets after upstream failures and HTTP 422 on
duplicate names. The old retry loop used the release response's embedded
assets, which the live probe showed omits starters. Querying
`GET /repos/spinyfin/mono/releases/<id>/assets` exposed the failed gh upload
that the release response hid. Cleanup now uses that dedicated, paginated
endpoint before each POST, logs asset id/state/declared size, and removes
every same-named starter or completed upload with a lost response. No sampled
historical log reports a duplicate-name error, so this is a demonstrated
cleanup defect rather than proof of the historical stalls' cause.
Regression tests hide assets from the release response and put them on a
later assets-list page, verifying deletion before a fresh complete body is
sent. Each attempt also rechecks that the release is still draft before
deleting anything.

## Transfer policy and validation

Use the existing reqwest/Tokio/TLS stack and credential resolution. Stream
64 KiB chunks; report cumulative bytes, elapsed time, rolling rate and phase
every 10s, and a summary on success or failure. Counts mean bytes handed to
the HTTP transport, not TCP acknowledgments; a 201 response confirms server
acceptance. Redirects are refused, and the unused response body is not awaited.

Keep three attempts. The first two uploads retain the 300s ceiling and
reconnect after 30s below 1 MB/s. That ceiling is over ten times the measured
27.9s release-sized HTTP/1.1 probe and over six times the 44s slowest healthy
historical 377 MB POST; it also exceeds the degraded 198s completed POST.
On the last upload or verification download, remove the overall deadline
and speed floor, retaining connect and no-progress timeouts. A slow transfer
can finish even beyond the first attempts' deadline, while a dead connection
still fails. After the body is handed off, allow 120s for draining socket
buffers and receiving confirmation, separately from the 30s body window.
The release-sized probe spent roughly 16s in that phase, leaving over seven
times that measured wait. Progress logs continue throughout. Earlier download attempts
retain their existing size-based deadline and reconnect policy.

This distinction matters at the observed 71–81 kB/s CI CDN rates: a 377.7 MB
download takes roughly 78–88 minutes, so repeated 30s minimum-rate aborts
cannot deliver it. The longer HTTP/1.1 control averaged only 49,540 B/s,
which projects to 127 minutes for the full ZIP. Set Buildkite's outer
release-job limit to 210 minutes: 127 minutes, about 6 minutes for building,
signing and a healthy upload, plus 50% margin is about 200 minutes. The
margin covers rate variability and earlier reconnection attempts.
The warm-build limit stays at 90 minutes. This outer bound still protects
against an indefinitely hung job; no host setting changes.

Validation runs through `bazel test //tools/release:release_lib_test` against
local fake HTTP endpoints and stateful release fixtures. Coverage includes
exact bytes and headers, socket backpressure, the speed floor, a missing
server response, the overall deadline, redirects and error responses,
successful headers with a stalled unused response body, cleanup on retry,
and a release published between attempts. Additional tests prove a slow last
download finishes beyond the earlier deadline and a progressing last upload
survives multiple windows, while final attempts still abort without data.
Live draft uploads validate the protocol fix; production release performance
remains an expectation until deployment.
