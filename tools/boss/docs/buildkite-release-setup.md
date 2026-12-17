# Buildkite: Boss release setup

This document is the operator checklist for the **Boss release step** — the `boss-release` step in the existing `mono` pipeline that builds `Boss.app`, ships `Boss-1.0.N.zip` to Cloudflare R2 (`boss/latest.json`), and queues the non-blocking `boss-release-github-mirror` step to copy the shipped bytes to the `spinyfin/mono` GitHub Release tagged `boss-v1.0.N`. Unlike checkleft, Boss is **not** a separately registered pipeline: `boss-release` lives in [`.buildkite/pipeline-verify.yml`](../../../.buildkite/pipeline-verify.yml), gated on `main` and the three verification steps going green. The release warm build is best-effort and does not gate it. Ordinary builds declare verification in `pipeline.yml`. Main schedule/UI/API builds run `boss-release-decide` first, which checks for R2-shipped releases still waiting as GitHub drafts (queuing `boss-release-github-mirror` when needed) and then uploads `pipeline-verify.yml` only when HEAD is not a confirmed no-op (already released on GitHub or R2, or no release-affecting changes).

Version resolution, skip/idempotency, notes, the draft GitHub Release, the `.sha256` sidecar, R2 shipping, retention, and GitHub mirroring are owned by the shared `//tools/release` tool. This step keeps only what is unique to Boss: loading `BOSS_SHAKE_*` compile secrets, the GhosttyKit stub, `bazel build --config=release -c opt --define=...`, build-event `.zip` discovery, signing and notarizing the app before it is shipped, and scoping R2 credentials to `bin/release ship`. The parallel warm step uses the same shared build flags, builds only the inputs that do not depend on the release stamp, and never signs or ships. The two bundle-dependent installer tests run in `mac-app-build`. See [pipeline shape](../../../.buildkite/README.md#pipeline-shape).

The pipeline also needs the shake credentials (for embedding GitHub App credentials into the release binary). Those are documented separately in [`buildkite-shake-secrets-setup.md`](buildkite-shake-secrets-setup.md).

The published app is signed with a Developer ID Application certificate, notarized and stapled. The step runs on whichever Mac of the `macos-arm64` pool picks it up, so the signing identity is not installed on any of them: it is kept in the Buildkite secrets and imported for the length of each job. What has to be set up once, how the step does it, and how to rotate the certificate are in [`boss-app-signing.md`](boss-app-signing.md).

- Pipeline steps: [`.buildkite/pipeline-verify.yml`](../../../.buildkite/pipeline-verify.yml) (`boss-release`) and [`.buildkite/pipeline-boss-release-mirror.yml`](../../../.buildkite/pipeline-boss-release-mirror.yml) (`boss-release-github-mirror`)
- Release scripts: [`.buildkite/steps/boss-release.sh`](../../../.buildkite/steps/boss-release.sh), [`.buildkite/steps/boss-release-mirror.sh`](../../../.buildkite/steps/boss-release-mirror.sh), [`.buildkite/steps/boss-release-r2-env.sh`](../../../.buildkite/steps/boss-release-r2-env.sh)
- Signer: [`../installer/sign-boss-app.sh`](../installer/sign-boss-app.sh)
- Product record: [`../release.toml`](../release.toml)
- Shared tool: [`../../release/`](../../release/) (invoked as `bin/release` via [REPOBIN.toml](../../../REPOBIN.toml))

---

## How releases are triggered

The `boss-release` step in `.buildkite/pipeline-verify.yml` only fires when
`BUILDKITE_SOURCE` is `schedule`, `ui`, or `api`. It does **not** fire on every
merge to main. There are two normal trigger paths:

| Trigger                           | When              | Change-detection                                            |
| --------------------------------- | ----------------- | ----------------------------------------------------------- |
| Hourly cron schedule              | Every hour at :00 | Skips if no Boss-affecting changes since last `boss-v*` tag |
| `boss release` CLI (or BK UI/API) | On demand         | Always releases (skips change-detection)                    |

A push or pull-request build never reaches this step (`boss-release-decide` in `pipeline.yml` and the step's `if:` in `pipeline-verify.yml`), and the shared tool also refuses those trigger sources as defence in depth.

---

## Shared release tool

Inside mono the tool is always **built from source** and never consumed as a prebuilt. `ci-env.sh` runs `repobin install`, which puts `bin/release` on the step's path as a shim for `//tools/release:release`. There is no chicken-and-egg: the tool at HEAD releases Boss at HEAD. A broken published `release-v*` tag cannot block a Boss release.

`tools/boss/release.toml` is the only per-product input. It names the repo, the `boss-v` tag prefix, the `1.0` patch-counter, changelog notes from `tools/boss/PROJECT.yaml`, the change-detection paths, the required asset `Boss-{version}.zip` (`{version}` expands to the version encoded in the tag, so the published name stays `Boss-1.0.N.zip`), and the `[recovery]` limits described under [Recovering from a partial release](#recovering-from-a-partial-release).

With R2 enabled (default), the release step makes two `bin/release` calls and queues the asynchronous mirror step:

1. `release prepare` — read both GitHub releases and `boss/latest.json` (from R2's public origin, without credentials), skip or proceed using the higher of the newest published GitHub release and R2's `releases[0]`, compute `boss-v1.0.N`, tag HEAD, generate notes, create the GitHub Release as a **draft**, print the tag. Drafts whose version is already listed in `boss/latest.json` are never resumed, rebuilt, or deleted by `prepare`.
2. `release ship` — stage `Boss-1.0.N.zip` plus `Boss-1.0.N.zip.sha256` from the signed, notarized zip `sign-boss-app.sh` wrote, upload both to immutable R2 keys with a single streaming PUT, verify size and whole-file checksums via S3 HEAD and public HEAD, atomically commit `boss/latest.json` (the ship point), and prune older unlisted objects (retaining the newest 20 plus up to 10 older releases whose GitHub release is still a draft). An R2 failure fails `boss-release`.
3. `boss-release-github-mirror` (`release mirror`) — queued after `ship` succeeds (when `BOSS_RELEASE_GITHUB_MIRROR` is on) and by `boss-release-decide.sh` whenever any manifest entry is still a GitHub draft. Runs in its own non-blocking (`soft_fail: true`), 60-minute, concurrency-1 step with no signing or R2 credentials. For each manifest entry still in draft on GitHub (newest first), it downloads the already-shipped zip from R2's public origin, checks its size and SHA-256 against the manifest, uploads zip and sidecar to the draft (replacing any incomplete `starter` assets), checks GitHub's reported `state`, `size` and `digest` against the manifest, and publishes the draft (marking GitHub "latest" only for the newest release). Failure emits a Buildkite warning annotation naming the versions not yet on GitHub, and later scheduled builds retry until GitHub catches up.

When `BOSS_RELEASE_R2=0` is set, `boss-release.sh` restores the direct GitHub flow (`release upload` followed by `release publish`) without requiring R2 credentials. Even then, `prepare` still reads `boss/latest.json` if reachable so it never deletes a draft already shipped on R2; if the manifest cannot be read while `BOSS_RELEASE_R2=0`, it cannot tell which drafts have shipped, so it warns, leaves every existing draft alone (no resume, rebuild or delete) and releases under a new version. During such an outage each failed attempt leaves another draft and uses another version; a later run that can read the manifest abandons the unshipped ones as usual. Setting `BOSS_RELEASE_GITHUB_MIRROR=0` ships to R2 only and leaves drafts waiting on GitHub (and retention keeps 20 with no extra waiting-mirror buffer). Setting both `BOSS_RELEASE_R2=0` and `BOSS_RELEASE_GITHUB_MIRROR=0` refuses to start before building. Missing R2 credentials fail loudly when R2 is on and never silently fall back to GitHub.

A shipped release means "listed in `boss/latest.json` with verified immutable objects in R2" (or "published on GitHub" when `BOSS_RELEASE_R2=0`), and a published GitHub release still means "the zip is present and checksum-correct". The asset name `Boss-1.0.N.zip` and the `boss-v1.0.N` tag scheme are unchanged, so [`automatic-boss-updates.md`](designs/automatic-boss-updates.md)'s resolution logic is unaffected. The `Boss-1.0.N.zip.sha256` sidecar is uploaded to both R2 and GitHub.

---

## One-time setup

The `boss-release` step is already registered as part of the `mono` pipeline. The remaining operator setup is the hourly schedule, the `boss release` CLI token, the shake secrets, and the signing identity and notary credentials.

### 1. Configure the hourly cron schedule in Buildkite

This is a one-time setup in the Buildkite web UI.

1. Go to the `spinyfin/mono` pipeline in the Buildkite dashboard.
2. Click **Settings** → **Schedules** → **New Schedule**.
3. Fill in the fields:
   - **Description:** `Boss hourly release`
   - **Cron interval:** `0 * * * *` (every hour on the hour)
   - **Branch:** `main`
   - **Message:** `Hourly Boss release check` (shown in the BK build list)
   - **Commit:** `HEAD`
4. Click **Create Schedule**.

The schedule fires every hour. If HEAD is already the latest published `boss-v1.0.N` commit, the step logs `release skipped: HEAD is already …` and exits 0 before building the release tool. A HEAD pinned to an older published `boss-v*` tag, or a draft, falls through to `release prepare`. Every run that gets past that first skip checks the signing identity and the notary credentials before `release prepare`, so a run that cannot sign or notarize fails here, with nothing tagged and nothing built, even on a run that would have had nothing to release. If HEAD is untagged and no Boss-affecting files have changed since the last published `boss-v*` tag, `release prepare` logs `release skipped: ...` and the step exits 0 without creating a release.

### 2. Provision `BK_API_TOKEN` for `boss release`

The `boss release` CLI subcommand calls the Buildkite REST API to trigger a
build. It reads the token from the `BK_API_TOKEN` environment variable.

#### Create an API token

1. In the Buildkite dashboard, go to your **Personal Settings** → **API Access
   Tokens** → **New API Access Token**.
2. Give it a description: `boss release CLI`.
3. Grant the **Write Builds** scope on the `spinyfin` organization (or
   narrower: just the `mono` pipeline if Buildkite supports pipeline-scoped
   tokens in your plan).
4. Click **Create Token** and copy the value — it is only shown once.

#### Set the env var

Add it to your shell profile (e.g. `~/.zshrc` or `~/.bashrc`):

```sh
export BK_API_TOKEN="your-token-here"
```

Reload your shell or run `source ~/.zshrc`.

### 3. Shake credentials

Required for embedding GitHub App credentials into the release binary. Follow [`buildkite-shake-secrets-setup.md`](buildkite-shake-secrets-setup.md). `BOSS_SHAKE_*` stay in this step; the shared tool never sees them.

### 4. GitHub authentication — nothing to provision

No release token is needed. The tool pushes the tag with `git push origin` and creates/uploads/publishes the GitHub Release with `gh`, both authenticating via the CI agents' **ambient credentials**. Every CI worker already has push-capable git auth and `gh` access to `spinyfin/mono`.

No branch-protection bypass is involved: the release only pushes a **tag** (which protected branches permit) and never a commit to `main`.

### 5. Signing identity and notary credentials

Required. The step refuses to release without a Developer ID Application identity it can sign with and notary credentials Apple accepts; there is no ad-hoc or unsigned fallback. Any Mac in the pool can run the step, so everything is provided as Buildkite secrets and nothing is installed on a Mac. Follow "One-time setup" in [`boss-app-signing.md`](boss-app-signing.md): create the certificate once on any Mac, export the identity as a password-protected `.p12`, and store it as `BOSS_DEVELOPER_ID_P12_BASE64` with `BOSS_DEVELOPER_ID_P12_PASSWORD`, alongside `BOSS_DEVELOPER_ID_APPLICATION`, `BOSS_DEVELOPER_TEAM_ID` and the three `APP_STORE_CONNECT_*` notary secrets. Confirm with a build that runs only the signing check on the pool and cannot release: `bk build create -p mono -b main -e BOSS_SIGNING_PREFLIGHT=1`.

---

## Triggering a release manually

```sh
boss release
```

Expected output (on success):

```
triggered release build #42: https://buildkite.com/flunge/mono/builds/42
```

Open the URL and confirm the `boss-release` step appears and runs.

If `BK_API_TOKEN` is missing:

```
error: BK_API_TOKEN is not set. See tools/boss/docs/buildkite-release-setup.md ...
```

You can also trigger a release directly from the Buildkite UI:

1. Go to the `spinyfin/mono` pipeline.
2. Click **New Build**.
3. Set **Branch** to `main` and add a message, then click **Create Build**.

Because `BUILDKITE_SOURCE` will be `ui`/`api`, change-detection is skipped and a release is always cut (unless `HEAD` is already the latest published `boss-v*` commit — that path is a no-op on every trigger).

---

## Verifying the setup

1. Trigger a manual build (above) and open the build URL.
2. The step first logs `imported the signing identity into a temporary keychain for this run`, `signing identity ok: …` and `notary credentials ok (…)`. `release prepare` should then compute the next `boss-v1.0.N`, push the tag, and create the GitHub Release as a **draft**.
3. The same step then builds `Boss.app`, signs every binary in it and the bundle, has Apple notarize it and staples the ticket. The log lists the designated requirement of each signed object and ends the signing section with `notarized, stapled and accepted by Gatekeeper: …`.
4. `release ship` uploads `Boss-1.0.N.zip` and `Boss-1.0.N.zip.sha256` to R2, verifies them with an S3 HEAD and through the public origin, and writes `boss/latest.json`. The release has shipped once that write succeeds. Check that `releases[0]` names the new version, and that its `commit` is the commit the build released:

```sh
curl -fsS https://downloads.dubh.dev/boss/latest.json | jq '.releases[0] | {version, tag, commit}'
```

5. The step then queues `boss-release-github-mirror`, which copies the shipped bytes from R2 to the draft, verifies GitHub's digest and publishes it. A failure there does not fail the build, and a later build retries. Once it has run, confirm the release and its assets:

```sh
gh release view boss-v1.0.N --repo spinyfin/mono
```

Expected assets:

- `Boss-1.0.N.zip` — **required**; the name UpdateChecker resolves by exact string. The app in it is Developer ID signed, notarized and stapled; [`boss-app-signing.md`](boss-app-signing.md) lists the `codesign` and `spctl` commands that check it
- `Boss-1.0.N.zip.sha256` — **required**; `sha256sum -c` sidecar

With `BOSS_RELEASE_R2=0`, steps 4 and 5 are replaced by `release upload`, which puts both assets on the draft and reads each back to verify its size and digest, and `release publish`, which verifies the zip's digest against the sidecar and publishes the draft. A missing or checksum-mismatched required asset fails `release publish` and leaves the release as an unpublished draft. So does an asset GitHub reports without a valid digest, or a sidecar whose size or digest does not match what was read. [Recovering from a partial release](#recovering-from-a-partial-release) covers what happens to that draft.

After the next top-of-hour fires, check the BK builds list for a build with message `Hourly Boss release check`. If Boss-affecting files changed since the last shipped release, a new `boss-v1.0.N` release will ship to R2 and then appear on GitHub. If not, the build will show a line like:

```
release skipped: no release-affecting changes since boss-v1.0.N
```

---

## Recovering from a partial release

`prepare` creates the tag and the GitHub Release as a **draft** before the zip is built. With R2 enabled (default), `ship` uploads and verifies the zip and sidecar in R2 and atomically commits `boss/latest.json` (the ship point), then `boss-release-github-mirror` copies those bytes from R2 to the GitHub draft and publishes it asynchronously. With `BOSS_RELEASE_R2=0`, `upload` and `publish` run directly against GitHub instead.

The R2 manifest cleanly divides ownership of GitHub drafts:

- **Unshipped drafts** (not listed in `boss/latest.json`): the build, signing, notarization, or `ship` failed before `latest.json` was written (or `upload`/`publish` failed under `BOSS_RELEASE_R2=0`). When `ship`, `upload`, or `publish` fails, it adds an error annotation to the build page with the error, whether the release is still a draft, and how many scheduled attempts it has left. `prepare` owns recovery (resume, replace, or abandon) as described below.
- **Shipped drafts** (listed in `boss/latest.json`): the release is already live on R2 and only waiting for `boss-release-github-mirror` to copy its zip to GitHub and publish the draft. `prepare`, draft cleanup, and `boss-release-skip.sh` treat listed versions as released and **never** resume, rebuild, edit, or delete their drafts. `boss-release-decide.sh` checks for waiting drafts before the skip logic runs, so every scheduled build keeps queuing `boss-release-github-mirror` until GitHub catches up.

A draft left behind in either state is handled by the next run. Nobody has to notice it first.

### What the next run does

**Unshipped draft and `main` has not moved: the draft is resumed.** A scheduled run that finds an unshipped draft for the commit it is releasing picks it up. It keeps the tag, rebuilds the zip, signs it, and runs `ship` (writing to a new sha256-prefixed R2 key, so a failed attempt never collides with an earlier key) or `upload` + `publish` when `BOSS_RELEASE_R2=0`. The run adds a warning annotation naming the draft, the attempt number, and the run that left the draft behind.

**Shipped draft waiting for GitHub mirror:** `boss-release-skip.sh` and `prepare` count HEAD as already released (`releases[0].commit`) and do not rebuild. `boss-release-decide.sh` queues `boss-release-github-mirror`, which copies the already-shipped bytes from R2 to the draft, verifies GitHub's digest, and publishes. R2 retention preserves up to 10 older releases beyond the newest 20 while their GitHub releases remain drafts (and skips pruning altogether if GitHub cannot be queried). A release dropped beyond that limit is no longer mirrored or counted as shipped: the next run that cuts a newer release deletes its GitHub draft and git tag. With `BOSS_RELEASE_GITHUB_MIRROR=0` the same applies to anything older than the newest 20, without a warning.

**The attempts are limited.** Scheduled runs resume one unshipped draft at most three times (`scheduled_resume_attempts` in `tools/boss/release.toml`, default 3). After the third, the next scheduled run whose draft claim has lapsed does not resume it again: it replaces it. It cuts a fresh release for the same commit (a new counter, so a new tag), and only once the new tag exists deletes the exhausted draft and its tag, with a warning annotation saying so. A draft that another run claimed in the meantime is left alone. The replacement still goes through the normal skip rules: if the commit is already released (on GitHub or R2), or a scheduled run would skip it for lack of relevant changes, no new release is cut and the exhausted draft stays. This is what stops a release that cannot be shipped from being retried on every schedule tick forever, without leaving `boss-release` red until a person acts. To keep resuming the same unshipped draft instead, use a manual run or `RELEASE_RESUME_DRAFT=1` (see [Recovering by hand](#recovering-by-hand)).

**Unshipped draft and `main` has moved: the draft is abandoned.** A run only ever resumes an unshipped draft for its own commit, so an unshipped draft for an older commit would otherwise sit there for good. The run that cuts the release for the newer commit deletes each older unshipped draft and its tag, and adds a warning annotation listing what it deleted. It does this after creating its own tag and draft, and the new release takes the next number, so abandoning a draft never frees its number for a different commit. A draft is only deleted if it is not listed in `boss/latest.json`, its commit is an ancestor of the commit being released, no published release uses its tag, and GitHub still reports it as a draft when it is read again just before the delete. If `boss/latest.json` cannot be read while R2 is on, `prepare` fails before touching any draft so it never guesses and deletes a shipped draft. A draft that could not be deleted is listed in the same annotation with the reason, and a later run tries again. If a draft is deleted but its tag is not, the annotation gives the command that deletes the tag.

A run that skips (nothing to release) does not look at older unshipped drafts. They wait for the next run that cuts or resumes a release.

### The claim on a draft

Each run records a claim in the notes of the draft it is working on, as one HTML comment that the release page does not render:

```
<!-- release-tool: claimed-at=1795059287 scheduled-resumes=1 build=https://buildkite.com/flunge/mono/builds/27488 -->
```

`claimed-at` is when a run last started `prepare`, `upload` or `publish` on the draft, `scheduled-resumes` counts the scheduled resumes so far, and `build` is the run that created or resumed it. Because the count is stored on the draft, it holds across builds and agents. A run that cannot write its claim does not resume the draft, whether it was scheduled or started by hand. `publish` removes the comment in the same edit that publishes, so it never reaches published notes.

### Drafts that are still being built

A draft is not always a failure: it also exists while a release is in progress. `in_flight_minutes` says how long after a run last worked on a draft other runs must assume it is still at it. During that time a scheduled run leaves a draft for its commit alone, says so in an info annotation and exits 0, and no run abandons the draft. A draft with no claim at all, such as one created before claims existed, has an unknown age: the first run to see it records the time and waits out the same period before anything is done to it.

Boss sets `in_flight_minutes = 0`. The whole release is one `boss-release` job, and that step has `concurrency: 1` in `mono-boss-release`, so a second release job cannot start until the first has ended. Any draft a job finds was left behind, and the next scheduled run can resume or abandon it at once. Pipelines that run `prepare`, the builds and `publish` as separate jobs keep the default of 60 minutes, because there a second build's `prepare` can start while the first build is still compiling. If `boss-release` is ever split across jobs, raise the value above the longest gap between two phases, which is the slowest build including time spent waiting for an agent.

Two checks back this up for pipelines where runs can overlap. `upload` refuses a release that is already published, so a second run cannot replace verified assets. `publish` reads the release again after verifying and stops if any configured asset — required or optional, including one that appeared during verification — changed identity or presence, so what it publishes is exactly the set it verified.

### Recovering by hand

- **Catch up lagging GitHub mirrors** (releases already listed in `boss/latest.json` whose GitHub releases are still drafts): wait for the next hourly build, trigger a Buildkite build, or run the mirror directly with `gh` auth (no signing or R2 credentials needed):

  ```sh
  bin/release mirror --config tools/boss/release.toml
  ```

- **Start a build by hand** on the same commit (`boss release`, or New Build in the Buildkite UI). A manual run (`BUILDKITE_SOURCE` is `ui`/`api`) always resumes an unshipped draft for its commit, whatever the claim says, and does not use up a scheduled attempt.
- **Force a scheduled build to resume** an unshipped draft by setting `RELEASE_RESUME_DRAFT=1` on it. This also ignores the claim and the attempts already used (it still never resumes a draft already listed in `boss/latest.json`).
- **Retry the failed `boss-release` job** (`bk job retry <job-id>`). In a scheduled build this counts as one of the scheduled attempts.
- **Fall back to GitHub-gated releases during an R2 outage:** set `BOSS_RELEASE_R2=0` in the pipeline environment or on one build (`bk build create -p mono -b main -e BOSS_RELEASE_R2=0`). To ship to R2 without queuing GitHub mirrors, set `BOSS_RELEASE_GITHUB_MIRROR=0`. Setting both to `0` refuses to start before building.
- **Upload manually** (when shipping directly to GitHub under `BOSS_RELEASE_R2=0`) from a macOS agent checked out at the tag, after building the zip with the same `-c opt --define=BOSS_SHAKE_*` flags. Sign and notarize it first, with the signing settings from [`boss-app-signing.md`](boss-app-signing.md) exported in that shell (the two `.p12` settings included, unless that Mac has the identity installed); never upload the zip Bazel built:

  ```sh
  tools/boss/installer/sign-boss-app.sh release-zip <path-to-built-zip> <path-to-signed-zip>
  bin/release upload --config tools/boss/release.toml --tag boss-v1.0.N \
    --asset "Boss-1.0.N.zip=<path-to-signed-zip>"
  bin/release publish --config tools/boss/release.toml --tag boss-v1.0.N
  ```

(If `prepare` itself fails before the Release is created, the tool deletes any tag it pushed, so a fresh run starts clean. A run that fails the signing identity, notary credentials, or R2 credentials check never reaches `prepare`, so it leaves nothing to recover.)

### November 2026 unpublished drafts

Four Boss drafts were left unpublished on 2026-11-18/19. Scheduled runs then failed at `prepare` ("scheduled runs do not resume drafts automatically") until a person resumed one by hand. The table is from those job logs (`bk job log`).

| Draft            | Build / agent            | Job (UTC)               | Failed phase                                             | Error                                                                                                                                                                                                                                                          |
| ---------------- | ------------------------ | ----------------------- | -------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `boss-v1.0.1051` | 27411, `determinist-1`   | 11-18 23:19:04–23:19:30 | build (`bazel build -c opt //tools/boss/app-macos:Boss`) | `Lost inputs no longer available remotely` for cargo build-script outputs. Bazel retried the build five times (`Found transient remote cache error, retrying the build...`), each time hitting another lost input, then `Build did NOT complete successfully`. |
| `boss-v1.0.1054` | 27470, `skaffen.local-2` | 11-19 02:15:56–02:51:12 | publish (verification download)                          | `gh release download … failed: stream error: stream ID 3; PROTOCOL_ERROR; received from peer`, 1,908 s after the download started                                                                                                                              |
| `boss-v1.0.1055` | 27485, `skaffen.local-2` | 11-19 02:51:13–03:34:23 | publish (verification download)                          | same `PROTOCOL_ERROR`, stream ID 1, after 2,416 s                                                                                                                                                                                                              |
| `boss-v1.0.1056` | 27488, `skaffen.local-2` | 11-19 03:34:23–04:08:12 | publish (verification download)                          | same `PROTOCOL_ERROR`, stream ID 1, after 1,860 s                                                                                                                                                                                                              |

1054, 1055 and 1056 had already built and uploaded; both assets were on each draft. The failure was the download `publish` uses to verify the upload. Manual resume build 27498 ran on the same agent (`skaffen.local-2`) and published `boss-v1.0.1056` at 05:46 UTC; its publish phase took 258 s. Downloading those still-draft assets from another machine took 104 s, and the zip SHA-256 (`3b07f18b…7665`) matched its sidecar.

The tool bug for 1054–1056: the verification download ran once, with no time limit. One stalled HTTP/2 stream held the `mono-boss-release` concurrency group for 31–40 minutes and then failed the release. `publish` now gives that download three attempts, each limited to two minutes plus the time the asset needs at 1 Mbit/s.

1051 failed in the Bazel build, before any asset was uploaded: the remote cache no longer held outputs the build expected to fetch. That is a cache condition, not a release-tool or step bug, so the build flags and the Bazel invocation were left alone. Resume of that draft rebuilds from the same commit.

Once 1056 existed and `main` did not move, every later scheduled run failed at `prepare` (builds 27489 and 27491–27497); that was the behaviour at the time, and a scheduled run now replaces an exhausted draft instead. 1051, 1054 and 1055 were no longer blocking a new version, because `main` had moved, but nothing cleaned them up.

**Cleanup of those leftovers is the automatic abandon path**, not a one-off script:

- `boss-v1.0.877` (2026-10-31), `1051`, `1054` and `1055` are older drafts behind `main`. Boss sets `in_flight_minutes = 0`, so the first Boss release cut after this change merges deletes them and lists them in the abandonment annotation. `1056` is already published.
- `checkleft-v0.1.0-alpha.138` (2026-08-14) has no claim, and checkleft keeps the 60 minute period, so the next checkleft release dates it and the one after abandons it.
- Appoint's leftover `v0.1.139` lives in `brianduff/appoint`, a different GitHub repository. This pipeline cannot delete it. Appoint's next release after it is running this tool abandons drafts behind its own `main` the same way; until then that draft is deleted by hand with `gh release delete` in that repository.

## Abandoning a draft release

Unshipped drafts for commits that `main` has moved past are abandoned automatically, as described above. Before abandoning any draft by hand, check `https://downloads.dubh.dev/boss/latest.json` first: if the version is already listed there, it has shipped on R2 and is waiting for the GitHub mirror, not a failed release — withdrawing a shipped release requires removing it from both R2 and GitHub (see [`buildkite-r2-secrets-setup.md`](buildkite-r2-secrets-setup.md)). To abandon an **unshipped** draft for the current commit instead of resuming it (for example a persistent agent or secrets problem keeps failing the build), delete the draft and its tag:

```sh
gh release delete boss-v1.0.N --repo spinyfin/mono --yes
git push origin :refs/tags/boss-v1.0.N
```

The next run, scheduled or manual, then finds no draft and computes a version as usual.

Deleting the newest tag by hand frees its number, which the automatic path never does. If `main` moves before the next release, that number goes to a different commit, and an agent checkout that still holds the old tag then fails the tool's `git fetch --tags` with `would clobber existing tag` until the stale tag is removed there (`git tag -d boss-v1.0.N`). Abandon by hand while `main` is still at the draft's commit, or leave the draft for the next release to abandon.

---

## How it works (summary)

- **Version:** `patch-counter` with literal `major_minor = "1.0"`. The next N is `highest published, shipped (or tagged) boss-v1.0.* + 1`, starting at `boss-v1.0.0` when none exist. The bump is never committed to `main`; it lives only in the tag and the GitHub Release. The release **commit** (`HEAD`) is tagged `boss-v1.0.N` _before_ Bazel runs, so `workspace-status.sh` can `git describe --exact-match` and stamp the binary with `1.0.N`. A commit can carry more than one `boss-v*` tag (for example after a failed R2 attempt followed by a `BOSS_RELEASE_R2=0` run); the script stamps the highest of them.
- **Build tool:** `bazel build --config=release -c opt --define=BOSS_SHAKE_*=... //tools/boss/app-macos:Boss`. `--config=release` turns on `--stamp` so the tag-derived version is compiled into `--version`, About, and the zip; check builds (`bazel-build-test`, `mac-app-build`, `checks`) stay unstamped and keep a constant `0.0.0-dev` placeholder. The `.zip` path comes from the successful build event stream and must name an opt output; no `cquery` or potentially stale `bazel-bin` symlink is used. The private build-event file is deleted and never uploaded because it contains credential defines. `BOSS_SHAKE_*` are compile inputs and never enter the shared tool.
- **Structure:** one Buildkite step: signing and R2 credential checks → `prepare` → build → sign and notarize → `ship`, followed by the non-blocking `boss-release-github-mirror` step, which runs `mirror`. `prepare`, `ship` and `mirror` are calls of the shared tool. `ship` writing `boss/latest.json` is the release gate, and `releases[0].commit` there records the released commit. The GitHub release is created as a **draft** and published by `mirror` once GitHub's digest of the copied zip is verified. With `BOSS_RELEASE_R2=0`, `upload` → `publish` replace `ship` and `mirror`.
- **Draft recovery:** a run that fails after `prepare` leaves a draft. The next scheduled run on the same commit resumes it, at most three times, and counts the attempts on the draft; after that a scheduled run replaces the draft with a fresh release (the old draft and tag are deleted only after the new tag exists). A run on a newer commit deletes the older draft and its tag once its own exist. Each of these is reported in a build annotation.
- **Signing:** `tools/boss/installer/sign-boss-app.sh` signs every Mach-O in the built app and then the bundle with the Developer ID Application identity under the hardened runtime, has Apple notarize it, staples the ticket, and writes the zip that is uploaded only after `codesign --verify --deep --strict` and Gatekeeper accept the app extracted from it. The identity is imported from the Buildkite secrets into a keychain that exists only for the job, so any Mac in the pool can run the step. A missing identity or missing notary credentials fails the step; nothing falls back to the ad-hoc signature Bazel leaves on the build output. See [`boss-app-signing.md`](boss-app-signing.md).
- **Loop prevention:** `pipeline.yml` only schedules the step on `main` + schedule/ui/api; the tool also refuses any other `BUILDKITE_SOURCE`; no commit is pushed to `main` (only a tag); and the idempotency guard no-ops any run whose `HEAD` is already the latest released commit: the latest published GitHub release, or `releases[0].commit` in `boss/latest.json`.

---

## How the version is stamped

`tools/boss/installer/workspace-status.sh` is the workspace-status command for every Bazel invocation (`.bazelrc`). It prints `STABLE_BOSS_VERSION` / `STABLE_BOSS_BASE_VERSION` from the nearest `boss-v*` tag, plus the commit sha. Bazel always runs the script; what changes between a check build and a release is **whether rules consume those keys**.

| Build                                                                  | Flag                           | Version compiled into the `boss_build_info` leaf crate / `boss --version` / About                                                                                                                                                                                                                                                                                   |
| ---------------------------------------------------------------------- | ------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `bazel-build-test`, `checks`, `mac-app-build`, developer `bazel build` | `--nostamp` (default)          | Constant placeholder `0.0.0-dev` (About: `0.0.0-dev-unstamped`). `build_info_rs` and the version plist do not read `stable-status.txt`, so a new `boss-v*` tag does not change their action keys or rebuild the leaf crate, engine libraries, or tests. `UpdateChecker` treats `-dev-unstamped` as up-to-date so local builds do not show a permanent update badge. |
| `boss-release` CI step, `bazel run //tools/boss/installer:release`     | `--config=release` (`--stamp`) | Tag-derived `1.0.N` (or `1.0.N-dev-<sha>` off a tag). The published zip, `boss --version` / `bossctl --version`, and the app About panel report this value. A new tag recompiles the leaf crate and relinks the binaries; `engine_lib` / `runtime` / `app` stay cached.                                                                                             |

The engine binary still links a separate leaf crate (`boss-build-provenance`) that always embeds the commit sha, dirty flag, and build time, while its `VERSION` field is also gated on `--stamp` (`0.0.0-dev` when unstamped, `STABLE_BOSS_VERSION` when stamped). Neither leaf crate is a dependency of `engine_lib`, `boss_lib`, `bossctl_lib`, or their library tests, so a new commit or a new release tag only recompiles the leaf and relinks the `engine`, `boss`, and `bossctl` binaries.

`--stamp` is scoped to `build:release` because rules_rust's `rust_binary` defaults to `stamp = -1`: with `--stamp` on, every rust_binary that still follows that default takes `stable-status.txt` as an input and recompiles. `boss`, `bossctl`, `engine`, `cube`, `repobin`, `boss-event`, and `boss-agent-host` all set `stamp = 0` so their rustc action keys do not take `stable-status.txt` (for `boss`, `bossctl`, and `engine`, their keys follow the leaf crates instead). That remaining cost is accepted for a one-off release build and must not be paid on every PR.

PR CI is `fastbuild` (and unstamped). The release step is `-c opt --config=release` plus `--define=BOSS_SHAKE_APP_ID/INSTALLATION_ID/PRIVATE_KEY_PEM=<secrets>`. `compilation_mode` already means PR `fastbuild` and release `opt` do not share rustc action keys, so a first-time opt compile of the Boss graph is the bulk of a cold release.

The shake credentials split the opt cache in two independent ways.

`--define=BOSS_SHAKE_*` is the rustc_env split. `//tools/boss/github` compiles those three values into `rustc_env`, and `runtime`, `app`, `boss_lib`, and `bossctl_lib` all depend on it. Every other build uses the empty `.bazelrc` defaults, so a credential-free `-c opt` of `//tools/boss/app-macos:Boss` misses on those crates.

`--action_env=BOSS_SHAKE_*` is a wider split. `.bazelrc` inherits those names from the client environment into every action's `default_shell_env`. `.buildkite/steps/boss-release.sh` exports the secrets before `bazel build`. Pinned rules_rust 0.70.0 copies `ctx.configuration.default_shell_env` into every Rustc action (`rust/private/rustc.bzl`), so the set values are part of every Rust compile's cache key — including crates that never read the credentials. Confirmed with `bazel aquery` on `//lib/rust/git_utils:git_utils` (no shake `rustc_env`): `--action_env=BOSS_SHAKE_APP_ID=<value>` appears in `Environment` and changes `ActionKey`.

A warm-up job therefore has to match both the `--define` values and the `--action_env` values. That means running the release secrets on a non-release agent, not only passing the same defines.

Warming opt on every PR would also roughly double `mac-app-build` / `bazel-build-test`; that cost is why it is not in the PR pipeline. A scheduled main-branch opt job is a different trade-off: it would help the next release only if it carried the same shake defines _and_ the same inherited action_env values. Consecutive releases of unchanged sources already reuse the opt `rust_library` cache (only the version leaf, provenance leaf, plist, and links re-run) because they share both.

Moving the three `BOSS_SHAKE_*` values out of `boss_github`'s `rustc_env` into a leaf crate (the same pattern as `boss_build_provenance`) would remove the define split. It would not by itself let a credential-free scheduled `-c opt` warm the release: the `build --action_env=BOSS_SHAKE_*` lines would also have to be dropped, or the release step would have to unexport the vars and pass them only via `--define`.

## Related

- [`.buildkite/pipeline.yml`](../../../.buildkite/pipeline.yml) — `boss-release` step definition
- [`.buildkite/steps/boss-release.sh`](../../../.buildkite/steps/boss-release.sh) — secrets, signing check, stub, build, cquery, sign and notarize, and the three `bin/release` calls
- [`boss-app-signing.md`](boss-app-signing.md) — Developer ID signing and notarization: why, one-time setup in the Buildkite secrets, checking the pool, verification, certificate rotation
- [`.buildkite/steps/boss-signing-preflight.sh`](../../../.buildkite/steps/boss-signing-preflight.sh) — the on-demand signing check (`BOSS_SIGNING_PREFLIGHT=1`)
- [`../installer/sign-boss-app.sh`](../installer/sign-boss-app.sh) — the signer the step runs
- [`../release.toml`](../release.toml) — Boss's product record for `//tools/release`
- [`../../release/`](../../release/) — shared prepare / upload / publish tool
- [`buildkite-shake-secrets-setup.md`](buildkite-shake-secrets-setup.md) — shake credential setup (required for embedding GitHub App credentials into the release binary)
- [`designs/automatic-boss-updates.md`](designs/automatic-boss-updates.md) — consumes `boss-v1.0.N` + `Boss-1.0.N.zip` by exact name
- [`../../checkleft/docs/buildkite-release-setup.md`](../../checkleft/docs/buildkite-release-setup.md) — sibling product on the same shared tool, as a separately registered pipeline

## R2 ship gate and GitHub mirror

Boss ships to Cloudflare R2 first (`bin/release ship`), and `boss-release-github-mirror` (`bin/release mirror`) copies the shipped bytes to the GitHub draft and publishes it asynchronously as a non-blocking (`soft_fail: true`) step. Provision the bucket, public domain and scoped secrets using [the R2 runbook](buildkite-r2-secrets-setup.md), and confirm `bk build create -p mono -b main -e BOSS_R2_PREFLIGHT=1` passes on CI before relying on R2.

| Switch                       | Default  | Off (`0`) means                                                                                                                                                                           |
| ---------------------------- | -------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `BOSS_RELEASE_R2`            | `1` (on) | Restores the direct GitHub `upload` + `publish` flow; stops R2 writes. Manifest reads continue so shipped drafts stay protected; if a read fails, all existing drafts are left untouched. |
| `BOSS_RELEASE_GITHUB_MIRROR` | `1` (on) | Ships to R2 only; drafts wait on GitHub and retention keeps the newest 20 releases with no extra waiting-mirror buffer.                                                                   |

Setting both switches to `0` refuses to start the release before building. Missing R2 credentials fail the step before `prepare` when `BOSS_RELEASE_R2` is on and never fall back to GitHub.
