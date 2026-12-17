# Design: Ship Boss releases from Cloudflare R2, with GitHub as the mirror

- Date: 2026-12-15
- Status: proposed, nothing implemented
- Related: [`automatic-boss-updates.md`](automatic-boss-updates.md), [`buildkite-release-setup.md`](../buildkite-release-setup.md), [`buildkite-shake-secrets-setup.md`](../buildkite-shake-secrets-setup.md), [`update-attempt-log.md`](../update-attempt-log.md)
- Overlapping open changes: mono#5056 (slow transfer recovery), mono#5057 (digest verification at publish)

The contested property is **what makes a Boss release "shipped"**. Today it is a published GitHub release, so slow GitHub asset transfers stop both releasing and updating. This design makes it "the R2 manifest lists the version", turns GitHub into a mirror that catches up, and lets the app download from whichever source is faster.

## Summary

- **Shipped means listed in `boss/latest.json` on R2.** The manifest is written only after the zip and its checksum are verified in the bucket.
- **The GitHub mirror runs as its own CI step** that copies the already shipped bytes from R2. It can fail, stall or wait for days without holding up a release.
- **The app asks both sources for the newest version, then races the first 4 MiB** and downloads from the winner. A stall or a slow spell triggers another race from the same offset.
- **Bytes from two sources are combined only when both sources independently report the same size and sha256.** The sha256, codesign and Team ID checks apply to every download.
- **Three pull requests, not two.** Publishing to R2 is additive and safe to land first. Changing what "shipped" means is a separate step that must wait until the R2 credentials are known to work.

## Background

### The failure

On 2026-12-15 every Boss release failed. The zip is about 378 MB, and transfers to and from `release-assets.githubusercontent.com` ran at 20–80 KB/s, intermittently. The same CI hosts reached Cloudflare at 36–98 MB/s in both directions. At 50 KB/s one transfer takes over two hours, and the release job is limited to 90 minutes.

Asset transfer failed, not the GitHub API or git. That distinction sets the limits of this design (see [Non-goals](#non-goals)).

### Decisions already approved by the repo owner

1. Every release goes to both GitHub releases and R2.
2. A release ships if the R2 upload succeeds, even when the GitHub upload fails.
3. R2 keeps the last 20 releases. The release tool deletes older ones; R2 lifecycle rules are not used, because they expire by age.
4. The updater tries both sources and uses the one that works, or the faster one. Every download is verified against the release sha256.

### What the code does today

| Area                   | Today                                                                                                                                      | Consequence here                                                                                               |
| ---------------------- | ------------------------------------------------------------------------------------------------------------------------------------------ | -------------------------------------------------------------------------------------------------------------- |
| `bin/release prepare`  | Treats only published GitHub releases as released. Deletes superseded drafts and their tags (`draft_recovery.rs`, `abandon_stale_drafts`). | A version shipped on R2 but still a GitHub draft would be deleted or built again.                              |
| Resuming a draft       | Rebuilds, re-signs and uploads again.                                                                                                      | The same version can have different bytes on each attempt, so a key made from the version alone is not stable. |
| `boss-release-skip.sh` | Skips when HEAD is the highest version published on GitHub.                                                                                | It must also recognise versions shipped on R2.                                                                 |
| `UpdateChecker`        | Reads the GitHub releases API only.                                                                                                        | It needs a second way to discover a release.                                                                   |
| `PartialDownloadStore` | Discards a partial file when the URL changes.                                                                                              | Switching sources would restart the download.                                                                  |
| `ResumableTransfer`    | Gives up on a connection after 30 s without bytes, or 30 s below 64 KiB/s.                                                                 | GitHub at 70 KB/s passes this check and takes 90 minutes, so a stall check alone is not enough.                |

### R2 behaviour this relies on

| Behaviour                                                                                                                                                                                                  | Status                                                |
| ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------- |
| A single PUT may be [up to 5 GiB](https://developers.cloudflare.com/r2/platform/limits/)                                                                                                                   | Documented                                            |
| PUT accepts a sha256 checksum ([release notes](https://developers.cloudflare.com/r2/platform/release-notes/), 2023-06-16)                                                                                  | Documented                                            |
| PUT supports `If-Match` and `If-None-Match: *`, returning 412 ([conditional operations](https://developers.cloudflare.com/r2/api/s3/conditional-operations/))                                              | Documented                                            |
| Reads, lists and deletes through the S3 endpoint are [strongly consistent](https://developers.cloudflare.com/r2/reference/consistency/). The custom domain's cache can serve old bytes after an overwrite. | Documented                                            |
| HEAD returns the stored sha256 through the S3 endpoint                                                                                                                                                     | **Not documented.** The preflight measures it.        |
| A PUT whose checksum does not match is rejected                                                                                                                                                            | **Not documented.** The preflight measures it.        |
| The ETag of a single PUT is the MD5 of the object                                                                                                                                                          | **Not documented for S3.** The preflight measures it. |
| "Object Read & Write" tokens can delete                                                                                                                                                                    | **Not stated explicitly.** The preflight measures it. |

## Goals

- A Boss release ships, and installed apps can fetch it, while GitHub asset transfers are slow or failing.
- The app can discover, download and verify a release with GitHub unreachable.
- A broken R2 bucket or domain leaves the app updating from GitHub.
- Every release reaches GitHub eventually, with the same bytes, without a person stepping in.
- Either source can be turned off on the release side and in the app without a code change.

## Non-goals

- **Releasing while the GitHub API or git is down.** The version tag, the draft and the release notes still come from GitHub. Removing that dependency would mean a second version allocator.
- **Moving other products.** Checkleft and other users of `//tools/release` keep their current behaviour. R2 is an optional section in a product's `release.toml`.
- **A withdrawal command.** Recalling a release is covered under [Risks](#risks--open-questions).
- **Delta updates or a smaller zip.**

## Chosen approach

### Invariants

1. **Listed implies downloadable.** Every release in the manifest has a zip and sidecar in the bucket. Objects are added before the manifest names them and deleted only after it stops naming them.
2. **A key never changes its bytes.** The zip and sidecar keys include part of the zip's sha256 and are created once. Only `latest.json` is ever overwritten.
3. **One version has one set of shipped bytes.** The GitHub mirror copies the zip from R2 and never rebuilds it. "Same" here means equal size and equal full sha256 of the zip.
4. **The manifest divides ownership.** The release step changes only GitHub drafts whose version is _not_ in the manifest. The mirror step changes only those whose version _is_ in it. The two steps can therefore run at the same time.

### Key layout

```text
boss/latest.json
boss/v1.0.1466/3f9a0c51d27be846/Boss-1.0.1466.zip
boss/v1.0.1466/3f9a0c51d27be846/Boss-1.0.1466.zip.sha256
```

The directory under the version is the first 16 hex digits of the zip's sha256. A failed attempt followed by a rebuild gets a new directory instead of colliding with the old one or with a cached copy. The last path component stays `Boss-X.Y.Z.zip`, which the updater's filename and sidecar checks require. The sidecar keeps today's `<hex>  Boss-X.Y.Z.zip` format.

| Object             | `Cache-Control`                       | Reason                                                                           |
| ------------------ | ------------------------------------- | -------------------------------------------------------------------------------- |
| zip, sidecar       | `public, max-age=31536000, immutable` | The key never changes its bytes.                                                 |
| `boss/latest.json` | `no-cache`                            | Cloudflare does not cache JSON by default; the header makes the intent explicit. |

### Manifest

`boss/latest.json` lists every retained release, newest first. `releases[0]` is the latest.

```json
{
  "schema_version": 1,
  "product": "boss",
  "generated_at": "2026-12-15T21:04:11Z",
  "releases": [
    {
      "version": "1.0.1466",
      "tag": "boss-v1.0.1466",
      "commit": "<40 hex digits>",
      "published_at": "2026-12-15T21:04:09Z",
      "zip_key": "boss/v1.0.1466/3f9a0c51d27be846/Boss-1.0.1466.zip",
      "sha256_key": "boss/v1.0.1466/3f9a0c51d27be846/Boss-1.0.1466.zip.sha256",
      "size": 378082338,
      "sha256": "<64 hex digits>",
      "notes_url": "https://github.com/spinyfin/mono/releases/tag/boss-v1.0.1466",
      "notes": "<release notes, Markdown>"
    }
  ]
}
```

- **One file, not a pointer plus one record per release.** The same object answers "what is latest", "what has shipped", "what may be deleted" and "what changed since my version". There is no second file to disagree with.
- **`notes` is included** because the app shows the changes between the installed and latest versions, and `notes_url` returns 404 to the public while the GitHub release is still a draft. The text is the draft body with the release tool's internal claim comment removed.
- **`commit` is included** so the skip check can tell that HEAD has already shipped.
- **Keys, not URLs.** The app joins keys to a base URL compiled into it and rejects any key that does not match the layout above. A manifest cannot send the app to another host.
- **Compatibility.** Readers ignore unknown fields. A reader that sees a higher `schema_version` treats R2 as unavailable and uses GitHub. Breaking changes need a new object name, so older apps keep working.

### Release flow

```mermaid
flowchart TD
  P[prepare: tag and GitHub draft] --> B[build, sign, notarize]
  B --> U[PUT zip and sidecar to R2]
  U --> V[verify size and checksum]
  V --> M[write latest.json]
  M --> S((shipped))
  S --> D[prune to 20 releases]
  S --> G[mirror step: R2 zip to GitHub draft]
  G --> F[publish GitHub release]
  G -. fails or too slow .-> L[later build retries]
  L --> G
```

#### `bin/release ship`

A new subcommand replaces `upload` and `publish` in the `boss-release` step when R2 is on.

1. **Stage** the zip and sidecar exactly as `stage_assets` does now.
2. **Upload** each with one PUT, sending `If-None-Match: *` and `x-amz-checksum-sha256`. Do not also send `Content-MD5`: R2 refuses a PUT that carries more than one integrity checksum with `400 InvalidRequest`. The MD5 ETag still serves as the second whole-file checksum at verification. A single PUT is required: R2's sha256 for a multipart upload is a checksum of part checksums and cannot be compared with the file's. A partial PUT never becomes visible. Retry up to five times with the stall detection the release tool already uses. A 412 means an earlier try succeeded, so go on to verification.
3. **Verify** with HEAD on the S3 endpoint, without downloading. The size must match. Every checksum returned must match. At least one whole-file checksum must be returned: the sha256, or the MD5 as ETag. Otherwise the release does not ship.
4. **Check the public path** with HEAD on `https://downloads.dubh.dev/<zip_key>`, requiring 200 and the right `Content-Length`. A bucket the app cannot reach is not a shipped release. This never runs before the upload, because Cloudflare can cache a 404.
5. **Write the manifest.** See below. This is the ship point.
6. **Prune.** Failure here is a warning.
7. **Queue the mirror step** for this build.

#### Writing the manifest

- Read `latest.json` and its ETag through the S3 endpoint, which bypasses the cache.
- List the bucket once and drop any carried-over entry whose zip is missing or the wrong size, with a warning.
- Insert the new release, sort by version and apply retention.
- Refuse to write if the new version is lower than the current latest, or if it is already listed with a different sha256.
- PUT with `If-Match: <etag>`, or `If-None-Match: *` the first time. An S3 PUT replaces the object as a whole, so readers see the old or the new manifest and never a mixture.
- On 412, or an unclear result such as a timeout, read again. If the new release is listed with the same sha256, it succeeded. Otherwise merge and retry, three times at most.

#### What "released" means elsewhere

| Place                                                               | Change                                                                             |
| ------------------------------------------------------------------- | ---------------------------------------------------------------------------------- |
| `prepare`: last released version and commit, start of release notes | Use the higher of the newest GitHub-published release and `releases[0]`.           |
| `prepare`: draft resume and cleanup                                 | Never resume, rebuild, replace or delete a draft whose version is in the manifest. |
| `boss-release-skip.sh`                                              | HEAD counts as released if its commit is `releases[0].commit`.                     |
| Version numbers                                                     | No change. They still come from the highest tag.                                   |

These readers use the public URL and need no credentials. A 404 means "nothing shipped yet". Any other read error stops `prepare`, because guessing could delete a shipped draft. The skip script falls through to `prepare` on error, as it does now for GitHub errors.

If the job dies before step 5, nothing shipped. The next run resumes the draft, rebuilds and uses a new key. If it dies after step 5, the release has shipped and only the mirror and pruning remain, both of which later runs repeat.

### GitHub mirror

`bin/release mirror` runs in a new Buildkite step, `boss-release-github-mirror`.

For each release in the manifest whose GitHub release is still a draft, newest first:

1. Download the zip from R2 and check its size and sha256 against the manifest.
2. Upload the zip and sidecar to the draft, replacing incomplete assets.
3. Check GitHub's reported `state`, `size` and `digest` against the manifest, as mono#5057 does.
4. Publish the draft. Mark it as GitHub's "latest" only if it is the newest release.

**When it runs.** A shipped release queues it. `boss-release-decide.sh` also queues it when a listed release is still a draft. That check must come before the skip logic, which exits the script when there is nothing to release. Scheduled builds therefore retry until GitHub catches up.

**It never blocks.** The step has its own concurrency group with a limit of one, `soft_fail: true`, and a 60-minute limit. It holds no signing or R2 credentials, because it reads R2 through the public URL. GitHub has no resumable asset upload, so each attempt starts again. Below roughly 105 KB/s an attempt cannot finish within the limit. That is intended: it is better to free the Mac and try later than to hold it for hours.

**It is the only GitHub upload path while R2 is on.** Every normal release uses it, so the recovery path is exercised daily instead of only during an outage.

A failure adds a Buildkite warning annotation naming the versions not yet on GitHub.

### Retention

After the manifest is written, the tool deletes objects that the manifest does not name.

- **Keep** the newest 20 releases by version.
- **Also keep** older releases whose GitHub release is still a draft, because the mirror step needs those bytes. At most 10 extra are kept. Beyond that the oldest is dropped, with a warning: it is no longer mirrored or counted as shipped, so the next release that is newer deletes its GitHub draft and git tag.
- **Order.** The manifest stops listing a release first, and its objects are deleted second.
- **Delete only** keys that fully match `boss/v<version>/<16 hex>/Boss-<version>.zip` or its `.sha256`, are not named by the manifest just written, and have a version no higher than its latest. This also removes leftovers from failed attempts. Unknown keys are left alone and logged.
- **If GitHub cannot be asked** which releases are drafts, skip pruning for this run. If the mirror is switched off, keep 20 and no extras.

Published GitHub releases hold their own assets and do not link to R2, so deleting from R2 cannot break them.

### Credentials

**There is no GitHub token secret to copy.** [`buildkite-release-setup.md`](../buildkite-release-setup.md) records that the release step uses the CI agent's own `gh` and git login. A login that lives on each host does not suit an R2 key. The step does have a mechanism for real secrets, used for code signing: `_read_secret` in `boss-signing-env.sh` takes an environment variable if set, and otherwise runs `buildkite-agent secret get`. R2 uses the same one.

| Name                                                                                        | Where                               | Secret |
| ------------------------------------------------------------------------------------------- | ----------------------------------- | ------ |
| `BOSS_R2_ACCESS_KEY_ID`                                                                     | Buildkite secrets                   | yes    |
| `BOSS_R2_SECRET_ACCESS_KEY`                                                                 | Buildkite secrets                   | yes    |
| bucket `boss-downloads`, region `auto`, endpoint, `https://downloads.dubh.dev`, `keep = 20` | `[r2]` in `tools/boss/release.toml` | no     |

The endpoint contains the Cloudflare account id, which identifies the account but grants no access.

A new `.buildkite/steps/boss-release-r2-env.sh` follows `with_signing_env`: the values sit in an unexported shell variable, and `with_r2_env <command>` exports them only for that one command. They must not follow the `BOSS_SHAKE_*` pattern, which exports values to the whole step on purpose so that Bazel compiles them into the app.

#### What the repo owner does by hand

1. In Buildkite, open **Organization Settings → Secrets → New Secret**.
2. Create `BOSS_R2_ACCESS_KEY_ID` with the token's Access Key ID.
3. Create `BOSS_R2_SECRET_ACCESS_KEY` with its Secret Access Key.
4. Scope both to the `mono` pipeline, as for the existing `BOSS_SHAKE_*` secrets.
5. After the first implementation change merges, run the preflight and confirm it passes:

   ```sh
   bk build create -p mono -b main -e BOSS_R2_PREFLIGHT=1
   ```

6. Only then approve the second implementation change, which makes releases depend on R2.

Nothing needs to be installed on the CI hosts. To rotate, create a new token in Cloudflare, replace both secret values, run the preflight, then revoke the old token. If the secret key has been lost, a new token is the only option, because Cloudflare shows it once.

**The preflight** (`bin/release r2-check`) writes, reads, lists and deletes one small object under `boss/preflight/`. It releases nothing. It also reports the four undocumented behaviours listed above, so they are measured against the real bucket before a release depends on them.

### Updater: discovery

The checker asks R2 (`latest.json`) and the GitHub releases API at the same time. When one has answered, it waits at most five more seconds for the other. It then offers **the highest version that any enabled source offers**.

| Situation                                                         | Result                                                                                 |
| ----------------------------------------------------------------- | -------------------------------------------------------------------------------------- |
| Same version, equal size and sha256                               | Both sources can serve it.                                                             |
| R2 is newer                                                       | R2 only. This is normal while the mirror catches up.                                   |
| GitHub is newer                                                   | GitHub only. This happens if R2 was switched off for a release.                        |
| Same version, different size or sha256                            | R2 only, because R2 is where releases ship. Log `source_mismatch`. Never combine them. |
| One source fails, is rate limited, or returns an invalid manifest | Use the other.                                                                         |
| Both fail                                                         | The existing network error.                                                            |

GitHub's side of the comparison is the `digest` and `size` in its API response, which GitHub computes from the bytes it stores. If `digest` is missing, the sidecar is fetched from GitHub and used instead. If neither is available, the sources are treated as different.

Release notes come from the manifest. GitHub release bodies fill in versions older than the manifest covers.

### Updater: choosing a source

**Race a short sample, then commit.** Both sources are asked for the same 4 MiB range, starting at the current offset. The first to deliver all of it wins, its bytes are kept, and the other request is cancelled. The rest of the file comes from the winner.

```mermaid
stateDiagram-v2
  [*] --> Race
  Race --> Download: one source wins
  Race --> Backoff: neither sends bytes
  Backoff --> Race
  Download --> Race: stall, slow spell or error
  Download --> Verify: all bytes received
  Verify --> Race: hash wrong, restart from zero
  Verify --> [*]: verified
```

| Rule                                      | Value                                                                  |
| ----------------------------------------- | ---------------------------------------------------------------------- |
| Sample size                               | 4 MiB, or what remains if less                                         |
| Race limit                                | 10 s. Then the source with more bytes wins.                            |
| Only one usable source                    | No race. Download directly, as today.                                  |
| Stall                                     | 30 s without bytes, as today, then race again                          |
| Slow spell, two sources                   | Below 1 MiB/s for 30 s, then race again. At most twice per download.   |
| Slow floor afterwards, or with one source | 64 KiB/s, as today                                                     |
| 404, 403, wrong size or wrong range       | Drop that source for this attempt                                      |
| Retry limits                              | The existing `DownloadRetryPolicy` limits, counted across both sources |

The race is the only switching mechanism. Every interruption leads back to it, so there is no separate failover path to test. It wastes at most 4 MiB per race, about 1% of the zip. The 1 MiB/s rule catches a source that slows down after winning. The limit of two stops a user on a slow connection from racing repeatedly for no gain.

A race measures the user's own path to each source, which no fixed order can know. On 2026-12-15 it would have picked R2 within seconds. A user whose network handles Cloudflare badly would get GitHub.

### Updater: resuming across sources

- A partial file is identified by **version, size and sha256** instead of by URL. It can continue from either source when both agree on all three.
- `ETag` and `Last-Modified` are stored per source and compared only with the source that issued them.
- A partial file with no known sha256 keeps today's rule and is tied to its URL.
- If a completed file fails its hash, it is deleted and the download restarts from zero from a single source. If that file also fails its hash, the other source gets the next restart; a restart whose transfer fails keeps its partial. The existing limit of two restarts applies.

### Updater: verification

| Check             | R2 only           | GitHub only              | Both                                                     |
| ----------------- | ----------------- | ------------------------ | -------------------------------------------------------- |
| Size              | manifest          | API                      | must be equal                                            |
| sha256            | manifest `sha256` | GitHub sidecar, as today | manifest, after it was found equal to GitHub's own value |
| codesign, Team ID | always            | always                   | always                                                   |

A source's checksum never vouches for the other source's bytes until the two checksums have been compared and found equal. A download that used only R2 makes no request to GitHub, so a GitHub outage cannot fail it at the last step.

The existing `boss.update.checksumVerification` switch continues to cover only the GitHub sidecar check. It does not turn off the R2 check, which needs no extra request and so has no outage to work around.

### Kill switches

| Side    | Switch                              | Default | Off means                                                    |
| ------- | ----------------------------------- | ------- | ------------------------------------------------------------ |
| Release | `BOSS_RELEASE_R2=0`                 | on      | Today's flow: `upload`, then `publish`, with GitHub deciding |
| Release | `BOSS_RELEASE_GITHUB_MIRROR=0`      | on      | Ship to R2 only; drafts wait                                 |
| App     | `boss.update.source.r2` = false     | on      | Today's behaviour                                            |
| App     | `boss.update.source.github` = false | on      | R2 only                                                      |

- The release switches are Buildkite environment variables. They can be set for the pipeline in its settings or for one build with `bk build create -e`.
- The release step refuses to start, before building, when both are off.
- `BOSS_RELEASE_R2=0` stops writes, not reads. `prepare` still reads the manifest if it can, so it does not delete a draft that R2 already shipped. If the read fails while R2 is off, it warns and continues, so a dead R2 cannot block the fallback.
- Missing R2 credentials are an error when R2 is on. They never silently select the GitHub flow.
- The app switches are `UserDefaults` values read at each check, like `boss.update.checksumVerification`. With both off, a check reports that all update sources are turned off.

### Security

- **What is uploaded.** Only the signed zip, its checksum, the manifest and a short-lived preflight object. `ship` builds keys from the fixed layout and has no option to upload any other file.
- **Nothing new becomes public.** `spinyfin/mono` is a public repository and the same zip is a public GitHub release asset. The manifest holds only public release data. The zip does contain the `boss shake` GitHub App credentials, compiled in today and documented in [`buildkite-shake-secrets-setup.md`](../buildkite-shake-secrets-setup.md). They are already public through GitHub, and R2 does not change who can read them.
- **Shorter private window.** A shipped version is public on R2 while its GitHub release may still be a draft. Drafts are not used to hold back releases, so nothing depends on that.
- **Credentials.** The key is limited to this bucket. It reaches one command, never Bazel, and never a command line. The client does not log request headers, since `Authorization` carries the key id and a signature.
- **A stolen R2 key** could replace the manifest and zip. The app would still reject a zip that fails codesign or has another Team ID. The manifest's sha256 protects against corruption, not against someone who can write to the bucket.

## Alternatives considered

| Alternative                                          | Why not                                                                                                                                                                                                                       |
| ---------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **Updater: R2 first, GitHub as fallback**            | Simplest, but it does not pick the faster source, which is an approved requirement. It also never leaves a slow source that stays above the stall floor: 70 KB/s passes today's 64 KiB/s check and takes 90 minutes.          |
| **Updater: download the whole file from both**       | Always finds the faster source, but costs every user up to another 378 MB per update.                                                                                                                                         |
| **Updater: remember the last winner**                | Saves a 4 MiB sample. The failure was intermittent, so a remembered answer would be wrong exactly when it matters.                                                                                                            |
| **Discovery: GitHub API only, R2 for bytes**         | No second source of truth, but a release still on GitHub as a draft would be invisible, which defeats "R2 success ships".                                                                                                     |
| **Upload to GitHub inside the release step**         | One step fewer. It would hold the release step, limited to one at a time, for up to its full time limit during a slowdown, and so delay the next release.                                                                     |
| **Version-only keys (`boss/vX.Y.Z/Boss-X.Y.Z.zip`)** | Nicer URLs. A resumed release rebuilds different bytes for the same version, which would mean overwriting a key that Cloudflare caches.                                                                                       |
| **A pointer file plus one record per release**       | Smaller `latest.json`. Pruning and the changelog would then read up to 20 files that can disagree with the pointer.                                                                                                           |
| **`aws` or `rclone` on the CI hosts**                | No client code. It adds an unpinned tool to each host, while the release tool is built by Bazel from this repository.                                                                                                         |
| **The `aws-sdk-s3` crate**                           | Supported and complete. Five requests with one signing scheme do not justify its dependency tree. Signing and `Content-MD5` need only `hmac`, `sha2` and `md-5`, all already in `Cargo.lock`, and AWS publishes test vectors. |
| **A separate crate for the R2 client**               | Smaller rebuilds. It would have one consumer and share that consumer's HTTP code, so a module in `//tools/release` does the same job without new build files. Move it out when a second tool needs it.                        |

`automatic-boss-updates.md` rejected Sparkle's appcast because it would be a second source of truth. That objection applies here too. This design accepts a second source because one source is the problem, and settles disagreements with fixed rules: R2 decides what has shipped, and the app takes the highest version offered.

`//tools/release` has no existing S3 client to reuse, and a search of `tools/` and `third_party/` found none.

## Risks / open questions

- **Apps already installed know only GitHub.** They cannot see a release until its mirror finishes. Each must update once through GitHub to gain the R2 path. Nothing on the server side can avoid this.
- **R2 becomes a single gate for shipping.** If R2 is down, releases stop until it recovers or someone sets `BOSS_RELEASE_R2=0`. This follows from approved decision 2.
- **Undocumented R2 behaviour.** If the preflight finds that HEAD returns neither a sha256 nor an MD5 ETag, verification has nothing to compare and releases must not move to R2. The verification rule would then need a new decision.
- **20 releases may be only a few days.** Boss often ships several times a day. Users further behind still update normally, because only the latest zip is downloaded. Their changelog needs GitHub for the older entries.
- **Withdrawing a release takes two actions.** Deleting the GitHub release no longer hides it, because the manifest still lists it. The preferred remedy is to ship a fixed version. The runbook should describe removing the entry from `latest.json` for the case where that is not possible.
- **First ranged request on a cold cache.** Cloudflare fetches the whole object from R2 on a miss, so R2 can be slow to send a resumed range the first time. The race then picks GitHub, or waits up to 10 s.
- **Two open changes conflict with each other.** mono#5057 removes the HTTP code that mono#5056 extends. The R2 upload needs a streaming HTTP client. Build on mono#5056's uploader if it lands; otherwise keep the `reqwest` dependency.

### Validation

The unit and local-server tests in each change cover the rules above. They cannot show that R2, the custom domain, Buildkite secrets and an installed app work together. Three checks must be run against the real system:

1. The preflight build passes, before the second change merges.
2. One real release ships with the mirror switched off, and an app with the new updater installs it with GitHub switched off.
3. The mirror is switched back on, and the waiting draft is published with the same sha256.

## Proposed implementation task breakdown

Breakdown size: 3 entries (3 in-scope, 0 deferred) — The expected split was two pieces: the release side and the updater. The release side has a real seam inside it. Publishing to R2 is additive and can land before credentials exist, while making R2 the ship gate stops all releases if the credentials or R2's undocumented checksum behaviour turn out wrong, so it must wait for a passing preflight. Together they would also be about 2,600 lines, over the 1,500-line limit for one change. After the first entry lands, the other two can run in parallel because they share no files. The first two both overlap the open mono#5056 and mono#5057 in `tools/release`; start from whichever has landed. Provisioning the two Buildkite secrets is a manual step for the repo owner and is not an entry.

### Publish every Boss release to Cloudflare R2 with verification, a manifest and 20-release retention

Add an R2 client module and a `bin/release ship` subcommand that uploads the zip and sidecar, verifies them by size and checksum without downloading, writes `boss/latest.json` conditionally, and prunes to 20 releases. In this change `ship` runs after the GitHub release is published, and a failure is a warning, so GitHub still decides what has shipped and the change is safe to land before the credentials exist. It includes the `BOSS_RELEASE_R2` switch (on by default), the `with_r2_env` secret scoping, the `BOSS_R2_PREFLIGHT` check and the operator runbook. Put the signing code and the five S3 requests (PUT, GET, HEAD, LIST, DELETE) in a `tools/release/src/r2/` module of the existing release crate, tested with AWS's published signature vectors. The only dependency change is declaring `hmac` 0.12.1 in the workspace; that version is already in `Cargo.lock`, so `MODULE.bazel.lock` should not change. Build on mono#5056's streaming uploader if it has landed. Other products' `release.toml` files must behave as before.

Task kind: project_task

Major deliverables:

1. R2 client module in the release crate: request signing, single-PUT streaming upload, conditional PUT, HEAD, LIST and DELETE, with no header logging
2. `bin/release ship`: create-once keys, verification, atomic manifest write and retention
3. Pipeline wiring: scoped credentials, `BOSS_RELEASE_R2` switch, `bin/release r2-check` preflight and the provisioning runbook

Likely changed files:

- `Cargo.toml`
- `Cargo.lock`
- `tools/release/Cargo.toml`
- `tools/release/src/config.rs`
- `tools/release/src/lib.rs`
- `tools/release/src/main.rs`
- `tools/release/src/r2/mod.rs`
- `tools/release/src/r2/sigv4.rs`
- `tools/release/src/r2/client.rs`
- `tools/release/src/r2/manifest.rs`
- `tools/release/src/r2/ship.rs`
- `tools/release/src/r2/retention.rs`
- `tools/boss/release.toml`
- `.buildkite/pipeline.yml`
- `.buildkite/pipeline-verify.yml`
- `.buildkite/steps/boss-release.sh`
- `.buildkite/steps/boss-release-r2-env.sh`
- `.buildkite/steps/tests/BUILD.bazel`
- `.buildkite/steps/tests/boss_release_r2_env_test.sh`
- `tools/boss/docs/buildkite-r2-secrets-setup.md`
- `tools/boss/docs/buildkite-release-setup.md`

Estimated size: ~21 files / ~1400 changed lines

Reasoning: The client is a module in the existing release crate, so there is no new build plumbing. The client, manifest and retention code with tests come to about 1,100 lines; pipeline, config and docs make up the rest.

Scope: in-scope

Effort: large

Dependencies: none

### Ship a Boss release when its R2 copy is live and finish the GitHub mirror later

Move the ship point. With R2 on, the release step runs `bin/release ship` in place of `upload` and `publish`, and an R2 failure fails the release. `prepare`, draft cleanup and the skip script count versions in the manifest as released and never resume, rebuild or delete their drafts. A new non-blocking Buildkite step runs `bin/release mirror`, which copies the shipped zip from R2 to the GitHub draft, checks GitHub's digest and publishes; later builds retry until it succeeds. Retention starts keeping releases that still wait for their mirror. `BOSS_RELEASE_GITHUB_MIRROR` is on by default, and `BOSS_RELEASE_R2=0` restores the current GitHub flow. Merge only after the R2 preflight has passed on CI.

Task kind: project_task

Major deliverables:

1. Released state taken from the manifest as well as GitHub in `prepare`, draft recovery and the skip script
2. `bin/release mirror` and its soft-failing Buildkite step, queued after a release and whenever a listed release is still a draft
3. Release step switched to R2 as the gate, with both kill switches and the updated recovery runbook

Likely changed files:

- `tools/release/src/commands.rs`
- `tools/release/src/decision.rs`
- `tools/release/src/draft_recovery.rs`
- `tools/release/src/release_state.rs`
- `tools/release/src/github_mirror.rs`
- `tools/release/src/r2/ship.rs`
- `tools/release/src/r2/retention.rs`
- `tools/release/src/fake_github.rs`
- `tools/release/src/lib.rs`
- `tools/release/src/main.rs`
- `tools/boss/release.toml`
- `.buildkite/pipeline-boss-release-mirror.yml`
- `.buildkite/steps/boss-release.sh`
- `.buildkite/steps/boss-release-mirror.sh`
- `.buildkite/steps/boss-release-decide.sh`
- `.buildkite/steps/boss-release-skip.sh`
- `.buildkite/steps/boss-head-release-tag.sh`
- `.buildkite/steps/tests/boss_head_release_tag_test.sh`
- `.buildkite/steps/tests/boss_release_signing_flow_test.sh`
- `tools/boss/docs/buildkite-release-setup.md`

Estimated size: ~20 files / ~1200 changed lines

Reasoning: Most of the change is in release state and draft recovery, where a mistake deletes a shipped draft, so tests are a large share. The mirror reuses the existing GitHub upload, verify and publish code.

Scope: in-scope

Effort: large

Dependencies: Publish every Boss release to Cloudflare R2 with verification, a manifest and 20-release retention

### Update the Boss app from R2 or GitHub, whichever is faster

Teach `UpdateCore` to discover releases from the R2 manifest and the GitHub API together, offer the highest version, race a 4 MiB sample from each source and download from the winner. Stalls, slow spells and errors race again from the same offset. Partial files are identified by version, size and sha256, with validators kept per source, and two sources are combined only when their independently reported size and sha256 are equal. The sha256, codesign and Team ID checks stay mandatory for both. Add the `boss.update.source.r2` and `boss.update.source.github` switches, both on by default, and log the source, race result and any mismatch. Cover the rules with two local `RangeTestServer` instances.

Task kind: project_task

Major deliverables:

1. Manifest reader and two-source discovery with the disagreement rules and per-source switches
2. Race, mid-download switching and cross-source resume
3. Verification rules for R2, GitHub and combined downloads, with end-to-end tests and updated update docs

Likely changed files:

- `tools/boss/app-macos/Sources/UpdateCore/UpdateSource.swift`
- `tools/boss/app-macos/Sources/UpdateCore/ReleaseManifest.swift`
- `tools/boss/app-macos/Sources/UpdateCore/SourceRace.swift`
- `tools/boss/app-macos/Sources/UpdateCore/UpdateChecker.swift`
- `tools/boss/app-macos/Sources/UpdateCore/UpdateDownloader.swift`
- `tools/boss/app-macos/Sources/UpdateCore/ResumableDownload.swift`
- `tools/boss/app-macos/Sources/UpdateCore/RangeTransfer.swift`
- `tools/boss/app-macos/Sources/UpdateCore/UpdateModel.swift`
- `tools/boss/app-macos/Tests/UpdateCore/ReleaseManifestTests.swift`
- `tools/boss/app-macos/Tests/UpdateCore/SourceRaceTests.swift`
- `tools/boss/app-macos/Tests/UpdateCore/DualSourceUpdateTests.swift`
- `tools/boss/app-macos/Tests/UpdateCore/UpdateCheckerTests.swift`
- `tools/boss/app-macos/Tests/UpdateCore/UpdateDownloaderTests.swift`
- `tools/boss/app-macos/Tests/UpdateCore/ResumableDownloadTests.swift`
- `tools/boss/app-macos/Tests/UpdateCore/RangeTestServer.swift`
- `tools/boss/docs/designs/automatic-boss-updates.md`
- `tools/boss/docs/update-attempt-log.md`

Estimated size: ~17 files / ~1450 changed lines

Reasoning: Three new source files and changes to the checker, downloader and partial store, with about half the lines in tests. The existing transfer, retry and signing checks are reused.

Scope: in-scope

Effort: large

Dependencies: Publish every Boss release to Cloudflare R2 with verification, a manifest and 20-release retention
