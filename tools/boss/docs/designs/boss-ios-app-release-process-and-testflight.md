# Boss iOS app: automated release process and TestFlight delivery

- Date: 2026-12-26, revised 2026-12-28
- Status: Proposed
- Source baseline: `30d05c4b` on `spinyfin/mono` `main` (the release tool, changelog, repobin and installer directories are unchanged at `a8b1af5e`); prior art read at `32ba8338` on `brianduff/flunge` `main`
- Related docs: [Boss.app code signing and notarization](../boss-app-signing.md), [Buildkite: Boss release setup](../buildkite-release-setup.md), [iOS Tailscale setup and device install](../runbooks/ios-tailscale-setup-and-device-install.md), [Boss client protocol](../../protocol-client/README.md)

Today the Boss iOS app is installed by plugging an iPhone into a Mac, using development signing credentials on that Mac, and running `install-on-iphone.sh`. The installed app reports version `0.0.0`. This design adds a Buildkite pipeline that builds the app with Bazel, signs it in a temporary keychain, uploads it to TestFlight, and waits until Apple accepts it.

**Summary verdict:** Release code is written once and shared. A new tool in mono, `//tools/testflight`, holds the App Store Connect calls, upload, validation and release notes, with nothing specific to Boss in it. The Boss iOS app uses it first. `brianduff/flunge` then moves onto it and deletes about 1,000 lines of its own copy. The Mac and iOS signers share one keychain library. The tool reaches flunge as one more file on the GitHub releases that mono's existing `mono-release` pipeline already publishes, so no new release pipeline is needed. The first version of the Boss pipeline is one Buildkite step with one skip check and an off switch that needs no code change.

| Repository         | Lines added or edited | Lines moved, unchanged | Lines deleted | Net        |
| ------------------ | --------------------- | ---------------------- | ------------- | ---------- |
| `spinyfin/mono`    | ~2,180                | ~760                   | 0             | +2,180     |
| `brianduff/flunge` | ~130                  | 0                      | ~1,000        | −870       |
| **Total**          | **~2,310**            | **~760**               | **~1,000**    | **+1,310** |
| Previous draft     | ~4,050                | 0                      | 0             | +4,050     |

These are estimates. The flunge deletions are counted from its current files; section 1 lists them.

## Scope vs. the ask

1. **What was asked** — Project goal: _"Boss iOS builds reach TestFlight through a repeatable, automated release process, sharing implementation with flunge's iOS releases where that is worthwhile."_ Owner brief (2026-12-26, verbatim): _"Also as a separate project, we need to kick off a proper release process for the boss iOS app and TestFlight. There's a bunch of prior art in flunge. We should look at possibly sharing impl between the two repos either in the release tool or in a new tool in mono."_ Owner decision on the first draft (2026-12-28, verbatim): _"I want to share release code as much as possible"_ and _"I want to avoid replicating stuff."_
2. **What this design solves** — The path from a merged `spinyfin/mono` commit to a TestFlight build that Apple marks `VALID`, with release notes and a real version; one shared TestFlight tool used by both repositories; and one shared keychain library used by both of mono's Apple signers. Success is measured by the three criteria under [Goals](#goals).
3. **Scope changes** —
   - **Decision S1 (add the app metadata TestFlight requires):** Add an app icon and `ITSAppUsesNonExemptEncryption = false` to `tools/boss/app-ios`. No other app or UI change is in scope. App Store Connect rejects an upload without a compiled icon (`ITMS-90022`, `ITMS-90704`), and holds each internal build behind a manual export-compliance question unless the encryption key is declared. `tools/boss/app-macos` has no icon to reuse, so v1 checks in one opaque `1024x1024` PNG: a white bold rounded `B` on dark slate (`#141923`), with no alpha channel because Apple rejects one (`ITMS-90717`). Better artwork can replace the file later without a build change.
   - **Decision S2 (share the release code and move flunge onto it in this project):** The first draft kept flunge's implementation and wrote a second one in mono. The repo owner reversed that on 2026-12-28. Moving flunge is now a planned entry in the breakdown, after the first working Boss build, and it deletes flunge's copy. flunge keeps only what is specific to flunge.
   - **Decision S3 (internal TestFlight testers only):** Builds go to internal App Store Connect team testers (up to 100 people, automatic distribution, no Apple review). External testers and a public App Store release are out of scope.
4. **Not delivered** — External TestFlight groups, public App Store submission, features of the Boss iOS app itself, and any change to how flunge builds, signs, tags or numbers its app.

## Account-owner setup in Apple's portals

Only the Apple Developer **Account Holder** (or **Admin** where noted) for team `6ZYE3S7J62` can perform these one-time portal actions before turning on automated uploads. No step installs state onto any Buildkite Mac.

1. **Clear any pending Program License Agreement (Account Holder)** — Sign in to `developer.apple.com/account` and accept any pending Apple Developer Program License Agreement or App Store Connect schedule update.
   - _Produces:_ Unblocked portal provisioning and App Store Connect upload state (`flunge` builds `#220`–`#224` failed with `PLA Update available` when an agreement was pending).
2. **Confirm Explicit Bundle ID and capabilities (`developer.apple.com` → Certificates, Identifiers & Profiles → Identifiers)** — Verify that Explicit App ID `dev.spinyfin.bossios` exists under team `6ZYE3S7J62` (create it under **App IDs → App → Explicit** if local device installs have not already registered it). Leave all optional portal capabilities at Apple's defaults: [BossIOS.entitlements](../../app-ios/entitlements/BossIOS.entitlements) is intentionally empty (`<dict/>`), camera access for QR pairing uses `NSCameraUsageDescription` in [Info.plist](../../app-ios/Info.plist) rather than an entitlement, pairing secrets use the default per-app Keychain access group (`6ZYE3S7J62.dev.spinyfin.bossios`), and Tailscale connectivity uses ordinary POSIX TLS sockets with no Network Extension, Push Notifications, iCloud, or Associated Domains capability.
   - _Produces:_ Registered Explicit App ID `6ZYE3S7J62.dev.spinyfin.bossios`.
3. **Export the `Apple Distribution` identity (`.p12`) and create the App Store provisioning profile** —
   - _Certificate:_ Reuse the team's existing `Apple Distribution: <Name> (6ZYE3S7J62)` identity from the maintainer's login keychain (avoiding burning an extra account distribution-certificate slot and changing nothing about how flunge signs), or create a new **Apple Distribution** certificate in `developer.apple.com` → **Certificates → + → Apple Distribution**. Export the certificate and private key from Keychain Access as a password-protected `.p12` with a fresh random password, base64-encode it, and delete the `.p12` file after storing the secret.
   - _Provisioning profile:_ In `developer.apple.com` → **Profiles → + → Distribution → App Store Connect**, choose App ID `dev.spinyfin.bossios`, select that `Apple Distribution` certificate, name the profile `Boss iOS App Store`, and download `Boss_iOS_App_Store.mobileprovision` (valid for 1 year; contains no device UDIDs).
   - _Produces and destination:_ Four new Buildkite cluster secrets readable by `mono-boss-ios-release` (reusing existing `BOSS_DEVELOPER_TEAM_ID`):
     - `BOSS_IOS_DISTRIBUTION_IDENTITY` → full certificate Common Name (`Apple Distribution: <Name> (6ZYE3S7J62)`)
     - `BOSS_IOS_DISTRIBUTION_P12_BASE64` → single-line base64 of the exported `.p12`
     - `BOSS_IOS_DISTRIBUTION_P12_PASSWORD` → export password of that `.p12`
     - `BOSS_IOS_PROVISIONING_PROFILE_BASE64` → single-line base64 of `Boss_iOS_App_Store.mobileprovision`
4. **Create the App Record in App Store Connect (`appstoreconnect.apple.com` → Apps → + → New App)** — Select platform **iOS**, primary language **English (U.S.)**, bundle ID `dev.spinyfin.bossios`, SKU `boss-ios`, and an App Store Connect record name (for example `Boss` or `Spinyfin Boss` if `Boss` is already reserved globally on the App Store; the iPhone home-screen label still comes from `CFBundleDisplayName = "Boss"` in `Info.plist`). Grant **Full Access** (or ensure the API key and internal testers are included).
   - _Produces and destination:_ App Store Connect app record resolvable dynamically via `GET /v1/apps?filter[bundleId]=dev.spinyfin.bossios` (no numeric app ID needs to be hardcoded in repo config).
5. **Confirm App Store Connect API key and role (`appstoreconnect.apple.com` → Users and Access → Integrations → App Store Connect API)** — Verify that the team API key already stored in Buildkite secrets (`APP_STORE_CONNECT_KEY_ID`, `APP_STORE_CONNECT_ISSUER_ID`, `APP_STORE_CONNECT_PRIVATE_KEY`, shared with macOS notarization in [boss-app-signing.md](../boss-app-signing.md)) carries **App Manager** or **Admin** role (or **Developer** with All-Apps access; this team key already uploads builds and writes `betaBuildLocalizations` in `flunge`). If minting a dedicated key instead, assign **App Manager**.
   - _Produces and destination:_ Existing `APP_STORE_CONNECT_KEY_ID`, `APP_STORE_CONNECT_ISSUER_ID`, and `APP_STORE_CONNECT_PRIVATE_KEY` Buildkite cluster secrets exposed to `mono-boss-ios-release`.
6. **Create the Internal Tester Group and enable automatic distribution (`appstoreconnect.apple.com` → Apps → Boss → TestFlight → Internal Testing → +)** — Create group `Boss Internal`, leave **Enable automatic distribution** checked, and add team users (Account Holder, Admin, App Manager, Developer, or Marketing roles). Then set `BOSS_IOS_TESTFLIGHT_ENABLED=1` in the environment variables of the `mono-boss-ios-release` pipeline and start the first build with `bk build create -p mono-boss-ios-release -b main`. If signing is set up wrongly, that build fails before it uploads anything.
   - _Produces and destination:_ Automatic TestFlight delivery to internal testers as soon as each uploaded build finishes processing (`processingState == VALID`), with zero group-ID secret or CI group-assignment API call.

> **Verification against current Apple documentation:**
>
> - _Verified directly against local Xcode 27.2 (`xcrun altool` 27.10.4), macOS `SystemRootCertificates.keychain`, repo entitlements, and `flunge`'s live App Store Connect v1 client:_ `altool` flags (`--validate-app`, `--upload-app`, `--upload-package`, `--build-status`, `--list-apps`, `--generate-jwt` stderr output contract, `--p8-file-path`), App Store Connect REST v1 endpoints (`/v1/apps`, `/v1/builds`, `/v1/betaBuildLocalizations`), empty `BossIOS.entitlements`, and the absence of Apple's Worldwide Developer Relations (WWDR) intermediate CA from `/System/Library/Keychains/SystemRootCertificates.keychain`.
> - _Not verifiable live against `developer.apple.com` web pages from this sandboxed worker session (web search is disabled in the worker harness):_ (a) exact late-2026 portal menu labels if Apple renamed a navigation tab; (b) the exact per-team cap on active `Apple Distribution` certificates (historically 3 for standard Apple Developer Program teams, mitigated by exporting the existing certificate in step 3); (c) whether a **Developer**-role team key can `POST /v1/betaBuildLocalizations` on an app configured with Limited User Access (step 4 specifies Full Access / **App Manager** to avoid ambiguity); and (d) whether newly issued late-2026 `Apple Distribution` certificates chain to **Apple WWDR G3** (`OU=G3`) or **Apple WWDR G6** (`OU=G6`) — the signer checks in both published Apple WWDR G3 and G6 `.cer` files with pinned SHA-256 digests and names any unrecognized issuer when it signs.

## Goals

- Deliver `//tools/boss/app-ios:BossIOS` to internal TestFlight testers automatically when iOS code lands on `main`, and on demand from Buildkite.
- Keep one copy of each piece of release code: TestFlight calls in `//tools/testflight`, release notes in `//tools/changelog`, keychain signing in one shell library, and one skip check.
- Give every TestFlight build a real version and an increasing build number.
- Run on any Mac in the `macos-arm64` pool with no certificate, profile or keychain setup on the machine. This avoids flunge's two signing outages: builds `#220`–`#224`, where new Macs had no identity, and build `#315`, which hung on a keychain prompt.
- Keep Bazel as the only build path for Boss: no `.xcodeproj`, no `xcodebuild archive`, no Fastlane.
- Stop releases at once without a code change, with `BOSS_IOS_TESTFLIGHT_ENABLED`.
- Keep `brianduff/flunge` releasing throughout. Its pipeline changes in one PR, and reverting that PR restores today's behaviour.

**How success is measured.** None of these is true today.

1. A merged change under the iOS paths produces a build that App Store Connect marks `VALID`, that reports version `1.0.0` or later with an integer build number, and that has `en-US` release notes. The Mac that built it had no signing setup.
2. flunge's next iOS release reaches TestFlight through `bin/testflight`, and a search of `brianduff/flunge` finds no App Store Connect API code.
3. A scheduled run with nothing to release ends in under 30 seconds.

## Non-goals

- Public App Store submission, store metadata or screenshots, and external Beta App Review.
- Functional or UI changes to the Boss iOS app beyond the icon and the encryption key.
- Replacing flunge's `xcodebuild archive` and export, its release orchestrator, its keychain setup on each Mac, or its own rule for when to release. Those are specific to flunge, and mono has no second copy of them.
- Distributing `.ipa` files on GitHub Releases or Cloudflare R2. An App Store-signed `.ipa` cannot be installed outside TestFlight.
- Running tests on a physical phone in CI.

## Alternatives considered

### Alternative A: Put the TestFlight commands in `//tools/release`

[`//tools/release`](../../../release/BUILD.bazel) handles versions, drafts, R2 and GitHub Releases for `Boss.app`, `checkleft`, `repobin` and others. Adding TestFlight to it was rejected for two reasons:

1. **It models a different thing.** Its configuration (`tools/release/src/config.rs`) describes products that ship as a GitHub Release or an R2 manifest. TestFlight has neither, so each subcommand would need a second path.
2. **It would grow a large crate.** The repository's rule is _"Design new functionality as focused crates, not additions to large ones"_.

What we do reuse is its release pipeline: the new tool is published as a second file on the same GitHub releases (section 1). A `release testflight …` subcommand would have saved no lines compared with that, because both need about the same wiring.

### Alternative B: Keep two copies

This was the first draft's choice: leave flunge's code in place and write a second implementation in mono. It is rejected by the owner's decision of 2026-12-28, and its cost argument does not hold up either. The draft said sharing needed about 450 lines of plumbing to save about 320. Checked item by item in section 1, the plumbing is about 32 lines, because both ends already exist, and moving flunge deletes about 1,000 lines.

### Alternative C: Use `xcodebuild archive` as flunge does

flunge's CI archives a checked-in `Flunge.xcodeproj` and exports it with `xcodebuild … -allowProvisioningUpdates`. This was rejected for Boss:

1. **It adds a second build system.** `tools/boss/app-ios` has no `.xcodeproj`, and Bazel is a hard requirement. A parallel project for `BossIOS`, `BossClientKit`, the generated protobuf code and `lib/swift/*` would drift.
2. **It repeats flunge's signing outages.** `-allowProvisioningUpdates` still needs an `Apple Distribution` key in each Mac's own keychain, and it contacts Apple during the build, which fails while a licence agreement is pending. The Mac app's pipeline ([boss-app-signing.md](../boss-app-signing.md)) already shows that a temporary keychain filled from Buildkite secrets avoids both.

flunge can keep this approach and still share the rest, because the shared tool starts from a finished `.ipa` and does not care how it was built.

### Alternative D: Add an iOS step to mono's main pipeline

Mac releases run inside `.buildkite/pipeline-verify.yml`. Putting iOS there was rejected in favour of a separate `mono-boss-ios-release` pipeline, as for the spoke, checkleft and changelog releases:

1. **Manual releases would collide.** `boss release` starts a `mono` build that deliberately ignores which files changed. Sharing the pipeline would upload an identical iOS build with every manual Mac release.
2. **Failures would spread.** An App Store Connect outage or an expired iOS profile would turn mono's main status red. A separate pipeline also has its own schedule, its own switch and its own access to the iOS secrets.

## Chosen approach

### End-to-end release flow

```mermaid
flowchart TD
    A["Hourly schedule, or New Build in Buildkite"] --> B{"Switch on?"}
    B -->|no| Z1["Exit 0"]
    B -->|yes| C{"Scheduled, and no iOS change since the last tag?"}
    C -->|yes| Z2["Exit 0"]
    C -->|no| D["testflight notes"]
    D --> E["bazel test, then bazel build"]
    E --> F["sign-boss-ios.sh: set version, sign with the shared keychain library"]
    F --> G["testflight upload --validate"]
    G --> H["testflight finish --wait-valid"]
    H -->|VALID| I["Push tag boss-ios-v1.0.0-b42"]
    H -->|"INVALID or timed out"| X["Fail, push no tag"]
```

Everything after the trigger is one Buildkite step, `boss-ios-release.sh`, on a `macos-arm64` agent. The step has concurrency 1, so two releases never overlap.

### 1. Sharing with flunge

**Recommendation:** Put the generic TestFlight code in a new mono crate, `//tools/testflight`. The Boss iOS pipeline calls it first. flunge moves onto it once the first Boss build is `VALID`, and deletes its copy in the same PR. Publish the tool as one more file on mono's existing `release-v*` GitHub releases.

#### What the tool does

The tool has three commands. They share no state, so a caller can do its own work between them. Everything specific to a product is a flag, and credentials come from the three `APP_STORE_CONNECT_*` variables that both repositories already use.

| Command             | What it does                                                                                                                                                                                                                      | Main flags                                                               |
| ------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------ |
| `testflight notes`  | Prints release notes for a commit range, limited to 3,500 characters. It uses the `//tools/changelog` library, and fetches full history first if the checkout is shallow.                                                         | `--from`, `--to`, `--path` (repeatable), `--github-repo`, `--empty-text` |
| `testflight upload` | Uploads a finished `.ipa` with `xcrun altool --upload-app`. With `--validate` it runs Apple's `--validate-app` first.                                                                                                             | `--ipa`, `--validate`                                                    |
| `testflight finish` | Waits for the build to appear in App Store Connect and writes its `en-US` "What to Test" text. With `--wait-valid` it also waits for `processingState` and fails unless it is `VALID`. It is safe to run again on the same build. | `--bundle-id`, `--build-number`, `--notes-file`, `--wait-valid`          |

The tool never decides whether to release, builds an app, signs, tags or picks a build number. That is what lets flunge call it without adopting anything of Boss's.

The code is ported from flunge's `asc.rs` and `notes.rs`, including what flunge learned in production: `altool --generate-jwt` prints the token on stderr, which must never be logged; the token goes to `curl` through a `0600` file; and a second write must update the existing `en-US` text instead of adding another. One thing is added. Apple limits these tokens to 20 minutes, and flunge requests one and can then wait 30 minutes, so `finish` requests a fresh token during a long wait.

#### What flunge deletes and what it keeps

Counted in `cli/release_orchestrator/src` at `32ba8338`.

| Code in flunge                                                                                                                                                                                                                                               | Decision   | Replaced by, or why it stays                                                               |
| ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | ---------- | ------------------------------------------------------------------------------------------ |
| `ios/asc.rs`, all 579 lines: `write_curl_config`, `extract_jwt_from_altool_stderr`, `validate_jwt`, `asc_get`, `asc_mutate`, `resolve_app_id`, `wait_for_build_id`, `upsert_en_us_localization`, `publish_beta_build_release_notes` and their tests          | **Delete** | `testflight finish`. The one constant, `org.flunge.Flunge`, becomes `--bundle-id`.         |
| `ios/notes.rs`, all 208 lines: `ensure_full_history`, `generate_ios_release_notes`, `truncate_whats_new` and their tests                                                                                                                                     | **Delete** | `testflight notes`. flunge's path globs and its "no changes" text become flags.            |
| `ios.rs`: the `xcrun altool --upload-app` call in `run_ios_archive_export_upload`, and the fields of `IosArchiveUpload` used only by `asc.rs`                                                                                                                | **Delete** | `testflight upload`                                                                        |
| `main.rs`: `capture_command_stderr` and its implementation, fake and test                                                                                                                                                                                    | **Delete** | Its only production caller is `asc.rs`.                                                    |
| `testutil.rs` and `ios/tests.rs`: the App Store Connect fakes and the tests that use them                                                                                                                                                                    | **Delete** | Tests in `//tools/testflight`. Two orchestration tests are rewritten to fake the new tool. |
| `ios.rs`: the archive and export part of `run_ios_archive_export_upload`, `find_exported_ipa`, `ios_release_root`, `plist_set_or_add_cf_bundle_version`, `plist_read_key`; `ios/signing.rs`: `write_export_options_plist`, `xml_escape`                      | Keep       | Specific to flunge's Xcode project and automatic signing.                                  |
| `ios.rs`: `format_app_store_connect_private_key` and the key file it writes                                                                                                                                                                                  | Keep       | `xcodebuild` reads that file through `-authenticationKeyPath`.                             |
| `ios.rs`: `ios_testflight_preflight`, `ios_testflight_mutate`, `resolve_ios_target_sha`, `resolve_ios_testflight_tag_sha`, `report_ios_base_tag_drift`, `validate_ios_mutate_target_sha`, `validate_ios_build_number`, `should_skip_ios_mutation_for_branch` | Keep       | flunge's release rule, order of steps and `ios-release-*` pipeline metadata.               |
| `ios.rs`: `ios_testflight_durable_tag`, `ios_testflight_comment_body`, `post_ios_testflight_comment_best_effort`                                                                                                                                             | Keep       | flunge's tag names and PR comment.                                                         |

The deletions add up to about 1,000 lines: 579 and 208 for the two files, about 88 in `testutil.rs`, 60 in `ios/tests.rs`, 40 for `capture_command_stderr` and 25 in `ios.rs`. About 130 lines are added or edited.

#### How the tool reaches flunge

Both ends of this already exist. flunge's `bin/changelog` is a 5-line script that runs a 124-line downloader, which reads a version and a SHA-256 checksum for each platform from a 27-line lock file, and refuses to run anything that does not match. Its only caller is `ios/notes.rs`, which this change deletes, so the downloader can be renamed and pointed at the new tool. On mono's side, `mono-release` already builds the `release` tool for `aarch64-apple-darwin` and publishes it with a checksum.

| Option                                                           | New lines in mono | Lines in flunge            | Upkeep and risk                                                                                                                                               |
| ---------------------------------------------------------------- | ----------------- | -------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **(a) Extra file on the `mono-release` pipeline (chosen)**       | ~12               | ~20 edited                 | No new pipeline, registration or downloader. flunge moves to a newer version by changing two values in the lock file. A change to either tool publishes both. |
| (b) Source pin: flunge's `repobin` builds mono at a fixed commit | 0                 | ~8, and 156 can be deleted | Fewest lines. But after every version change, each release Mac clones mono (about 110 MB) and builds the tool with Bazel during a live flunge release.        |
| (c) Extra file on the changelog release pipeline                 | More than (a)     | ~20 edited                 | Its script is 890 lines written for one fixed target, and would first have to be made general.                                                                |
| (d) New release pipeline for this tool                           | ~170–200          | ~20 edited                 | Two pipeline files (~63), a step script (~78), a release config (~21), setup docs (~20–40), and registering the pipeline by hand.                             |

**Option (a) is recommended.** Option (b) is shorter, and we should be plain about that. It loses on upkeep. mono's own [pipeline-changelog-release.yml](../../../../.buildkite/pipeline-changelog-release.yml) calls source builds _"unworkable for a consumer that wants a pinned, checksum-verified binary with no cold Bazel/mono checkout"_, and flunge's `.buildkite/scripts/lib.sh` already carries a workaround because its Bazel settings leak into the build of the pinned mono checkout. We did not measure how long a cold build takes on a release Mac.

The 12 lines in mono are one `required_assets` entry and one `change_paths` entry in `tools/release/release.toml`, one path in `tools/release/PROJECT.yaml`, a second build target and `--asset` in `release-release.sh`, one visibility line in `tools/changelog/BUILD.bazel`, and two lines in `REPOBIN.toml`.

**The first draft's estimate of about 450 lines does not hold.** Item by item:

| Part of the estimate               | First draft assumed      | What is needed                                                                                             |
| ---------------------------------- | ------------------------ | ---------------------------------------------------------------------------------------------------------- |
| Publishing the tool from mono      | A new pipeline, ~170–200 | ~12, on the existing pipeline                                                                              |
| Downloading it in flunge           | A new downloader         | ~20 edited, in the existing downloader                                                                     |
| Calling it from flunge, with tests | ~100–150                 | ~110. This is needed however the tool is delivered, and it is what allows about 1,000 lines to be deleted. |

#### Switching flunge without breaking its releases

1. **Nothing in flunge changes until its own PR merges.** The Boss work adds a tool to mono and edits nothing that flunge uses. flunge keeps releasing with its current code.
2. **The version is pinned.** flunge runs one exact version, checked by SHA-256. A later mono release cannot change a flunge release.
3. **Behaviour stays the same.** The order of steps stays: check out, notes, archive and export, upload, push tags, publish notes, comment on the PR. flunge passes neither `--validate` nor `--wait-valid` at first. Each is one flag to add later, and `--wait-valid` would give flunge a check it does not have today, since it only waits for the build to appear.
4. **It is tried on the real account before the merge.** Run `testflight finish` by hand against flunge's newest TestFlight build with that build's existing notes. This rewrites the same text, and proves the credentials, the app lookup and the notes.
5. **The first release after the merge is watched** until the build appears in TestFlight with its notes.
6. **To go back, revert the PR.** The old code and the old `changelog-v0.1.1` pin return together. Tags, secrets, build numbers and pipelines are not changed, and that older download stays published.

### 2. Signing in CI

**Recommendation:** Store the `Apple Distribution` identity (`.p12` + password) and explicit `iOS App Store` provisioning profile (`.mobileprovision`) in Buildkite secrets, reuse `BOSS_DEVELOPER_TEAM_ID` and the three `APP_STORE_CONNECT_*` secrets from macOS notarization, check Apple's WWDR G3 and G6 intermediate CA `.cer` files into `tools/boss/installer/certs/` with pinned SHA-256 fingerprints, and sign inside a per-job temporary keychain on any `macos-arm64` agent.

#### Secret inventory and agent model

| Buildkite secret                       | Source / reuse                   | Purpose                                                                                                                                                                                        |
| -------------------------------------- | -------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `BOSS_DEVELOPER_TEAM_ID`               | **Reused** from Mac signing      | Expected 10-character Apple team ID (`6ZYE3S7J62`); validated against both certificate `OU` and profile `TeamIdentifier`.                                                                      |
| `APP_STORE_CONNECT_KEY_ID`             | **Reused** from Mac notarization | App Store Connect API key ID for `altool` validation, upload, and JWT minting.                                                                                                                 |
| `APP_STORE_CONNECT_ISSUER_ID`          | **Reused** from Mac notarization | Issuer UUID for that App Store Connect team key.                                                                                                                                               |
| `APP_STORE_CONNECT_PRIVATE_KEY`        | **Reused** from Mac notarization | `.p8` private key text; staged only to a `0700` per-job temp directory (`--p8-file-path`) and deleted on exit.                                                                                 |
| `BOSS_IOS_DISTRIBUTION_IDENTITY`       | **New**                          | Full Common Name (`Apple Distribution: <Name> (6ZYE3S7J62)`); matched by name so certificate rotation keeps the secret unchanged.                                                              |
| `BOSS_IOS_DISTRIBUTION_P12_BASE64`     | **New**                          | Base64-encoded password-protected `.p12` holding the `Apple Distribution` certificate and private key (`Boss.app`'s `Developer ID Application` certificate cannot sign iOS/TestFlight builds). |
| `BOSS_IOS_DISTRIBUTION_P12_PASSWORD`   | **New**                          | Export password for `BOSS_IOS_DISTRIBUTION_P12_BASE64`.                                                                                                                                        |
| `BOSS_IOS_PROVISIONING_PROFILE_BASE64` | **New**                          | Base64-encoded `iOS App Store` `.mobileprovision` for `6ZYE3S7J62.dev.spinyfin.bossios`.                                                                                                       |

`boss-ios-release.sh` loads these with the same loader that the Mac release uses, [boss-signing-env.sh](../../../../.buildkite/steps/boss-signing-env.sh), which today has a fixed list of names and will take the list as an argument. The values stay in a shell array that is not exported, and reach only `sign-boss-ios.sh` and `bin/testflight`. They never reach `bazel build`, so they cannot affect its cache.

#### One keychain library for Mac and iOS

The hard part of signing on a shared Mac is the same for both apps: create a temporary keychain, import the certificate, let `codesign` use it without a prompt, add it to the user's search list, and remove all of it on exit. That code exists once today, in [sign-boss-app.sh](../../installer/sign-boss-app.sh). It moves to `tools/boss/installer/signing-keychain.sh`, and both signers source it. [sign-standalone-tool.sh](../../installer/sign-standalone-tool.sh) already works this way, for the same reason.

| Shared, in `signing-keychain.sh` (~760 lines moved)                                        | Only in `sign-boss-app.sh`                            | Only in `sign-boss-ios.sh`                                       |
| ------------------------------------------------------------------------------------------ | ----------------------------------------------------- | ---------------------------------------------------------------- |
| Scratch directory, cleanup on exit and on signals                                          | Notarization and stapling                             | Setting the version keys                                         |
| Creating and unlocking the temporary keychain, importing the `.p12`, access for `codesign` | Finding and signing nested Mac code, Gatekeeper check | Decoding and checking the provisioning profile, and embedding it |
| Adding to and removing from the keychain search list                                       | Developer ID settings and subcommands                 | iOS entitlements                                                 |
| Finding the right Apple intermediate certificate and checking its digest                   |                                                       | Unpacking and packing the `.ipa`                                 |
| Finding the identity, explaining a failure, and test-signing a small file                  |                                                       |                                                                  |

Each signer sets a few variables before sourcing the library: its log prefix, the names of its settings, the expected certificate name prefix, the names of its scratch directory and keychain, and its table of Apple intermediate certificates.

The iOS table has two certificates, Apple's Worldwide Developer Relations (WWDR) G3 and G6. Neither is built into macOS, so a clean Mac cannot check the certificate chain without them. We cannot see from here which one issued the owner's certificate, so both `.cer` files are checked in under `tools/boss/installer/certs/` with pinned SHA-256 digests.

The steps to unpack an `.ipa`, decode a profile and fill in entitlements already exist in [install-on-iphone.sh](../../app-ios/scripts/install-on-iphone.sh). They move to `tools/boss/app-ios/scripts/ipa-signing.sh`, and both iOS scripts use them.

`sign-boss-ios.sh` then works in this order:

1. Unpack the `.ipa` that Bazel built, and set the version keys (section 4).
2. Decode the profile and stop unless all of these hold: the team is `BOSS_DEVELOPER_TEAM_ID`; the app ID is `<TEAM>.dev.spinyfin.bossios`; `get-task-allow` is false; it lists no devices; it has not expired; and it contains the signing certificate. This catches a development, ad hoc or outdated profile before anything is uploaded.
3. Embed the profile, sign nested code first and the app last, and check the result with `codesign --verify --deep --strict`.
4. Pack the signed `.ipa` with `ditto`, without extended attributes, so that no stray `._*` files end up in the bundle.

#### Protecting the Mac app's releases during the move

The Mac app releases many times a day, so this move gets its own PR, before any iOS code uses the library.

- **It only moves code.** `sign_boss_app_test` runs the signer about 90 times against fake Apple tools. It must pass with no edited assertion, as must `sign_boss_app_plan_test`, `boss_release_signing_flow_test` and `macos_worker_signing_test`.
- **It is tried with real credentials before the merge.** `bk build create -p mono -b <branch> -e BOSS_SIGNING_PREFLIGHT=1` starts the existing check, which signs and contacts Apple without releasing. If the secrets turn out not to be readable from a branch, run it on `main` straight after the merge.
- **A mistake stops before anything ships.** `boss-release.sh` already runs `sign-boss-app.sh preflight --notary` before it creates a release. A broken library fails there, and users keep the version they have.
- **Every place that lists the signer's files gets the new one.** The signer is also shipped to the NativeLink worker Macs: `tools/remote-execution/nativelink/release/bundle.py` copies it by name, and `.buildkite/steps/nativelink-release.sh` watches it for changes. Missing either would break those Macs, not the app. Merging this PR also starts a NativeLink worker release, which should be checked.
- **To go back, revert that one PR.** Once the iOS signer uses the library, prefer a fix, because a revert would then need the iOS PR reverted too.

#### Expiry and rotation

The `Apple Distribution` certificate and the provisioning profile each last one year. App Store Connect API keys do not expire unless revoked. An expired certificate or profile fails the build with a message naming it, before any upload. Apple also emails the account owner before a certificate expires.

To rotate: export a new `Apple Distribution` `.p12` from team `6ZYE3S7J62`, edit the `Boss iOS App Store` profile to select the new certificate, and update `BOSS_IOS_DISTRIBUTION_P12_BASE64`, `BOSS_IOS_DISTRIBUTION_P12_PASSWORD` and `BOSS_IOS_PROVISIONING_PROFILE_BASE64`. `BOSS_IOS_DISTRIBUTION_IDENTITY` stays the same if the certificate name does. Then start a build to check it. Do not revoke the old certificate unless its private key leaked, because flunge uses it too.

### 3. Trigger, skip check and off switch

**Recommendation:** A separate Buildkite pipeline, `mono-boss-ios-release`, with one step on `macos-arm64`. It runs every hour on `main`, and on demand from Buildkite's **New Build** button or `bk build create -p mono-boss-ios-release -b main`. Pushes and pull requests do not start it. The pipeline and its hourly schedule are registered once, by hand, in Buildkite; the runbook gives the steps.

`.buildkite/steps/boss-ios-release.sh` does everything in this order:

1. **Off switch.** Exit 0 unless `BOSS_IOS_TESTFLIGHT_ENABLED` is `1`. It is unset when this merges, so nothing is released until the account owner turns it on. After that, setting it to `0` in the pipeline's settings stops scheduled and manual releases without a code change. Turning off the schedule in Buildkite stops only the hourly runs.
2. **Branch check.** Stop with an error on any branch other than `main`.
3. **Skip check, for scheduled runs only.** Fetch the `boss-ios-v*` tags, take the one with the highest build number, and exit 0 if `git diff --quiet <tag> HEAD -- <paths>` finds no change. If the fetch fails, the step fails instead of trusting old tags. A manual build always releases.
4. **Release.** Run `bin/testflight notes`, `bazel test` and `bazel build`, then `sign-boss-ios.sh`, `bin/testflight upload --validate` and `bin/testflight finish --wait-valid`, and push the tag.

The paths are the app's own sources and the first-party code it links, plus the release script itself:

- `tools/boss/app-ios`
- `tools/boss/protocol-client`
- `lib/swift/chat-image`, `lib/swift/flow-layout`, `lib/swift/friendly-date`
- `.buildkite/steps/boss-ios-release.sh`

The iOS app is not released together with the Mac app. The Mac app ships 10–20 times a day as engine changes merge, and the iOS app links no engine code, so most of those iOS builds would be identical.

#### Why the skip check is a few lines of shell, and what that costs

The first draft made this decision twice: in shell, to be fast, and again in Rust after waiting for the release lock, with a shared test file to keep the two in step. The second decision existed because the first ran in a separate step, before the lock. With one step, the check already runs while holding the lock (`concurrency: 1`), so one check is enough.

It is shell because mono builds its Rust tools from source on first use, which is slow for a run that then does nothing. Times from recent Buildkite runs:

| Existing step                                                     | Runs | Time for a run that does nothing useful |
| ----------------------------------------------------------------- | ---- | --------------------------------------- |
| flunge's iOS release, skipped in shell on `macos-arm64`           | 10   | 2–9 s, median 3 s                       |
| `mono-release` prepare, which builds a Rust tool and then decides | 40   | 20–36 s, median 22 s                    |
| mono's Mac release decision, in shell with GitHub and R2 lookups  | 57   | 21–30 s, median 25 s                    |

**Cost of this choice.** We expect an unchanged scheduled run to take 5–10 seconds. That is an estimate from the first row, to be checked on the first runs; the target is under 30 seconds. It uses one Mac agent for that time, once an hour. The other cost is that the path list is written by hand. If the app starts to link a new first-party library and nobody adds its path, a change there waits for the next iOS change or a manual build. The same is true, on purpose, of dependency and toolchain updates. A shell test runs the check against a throwaway Git repository.

A Rust check inside `//tools/testflight` was the alternative. It would take about 20 seconds longer each hour and would put a product's release rule into the shared tool. flunge has its own rule, in its `release_rules.yaml`, and keeps it.

### 4. Version, build number and engine compatibility

**Recommendation:** People choose the marketing version, Buildkite supplies the build number, and the signer writes both into the app just before it signs.

| Key                          | Value        | Where it comes from                                                                                                                   |
| ---------------------------- | ------------ | ------------------------------------------------------------------------------------------------------------------------------------- |
| `CFBundleShortVersionString` | `1.0.0`      | `MARKETING_VERSION` in `boss-ios-release.sh`. Raise it by hand when a release deserves a new number.                                  |
| `CFBundleVersion`            | `42`         | `BUILDKITE_BUILD_NUMBER`. It rises with every build of the pipeline, so Apple never sees the same number twice. flunge does the same. |
| `BossFullVersion`            | `1.0.0 (42)` | Both together. The app shows this in its session sheet and sends it to the engine.                                                    |

- **Why not stamp in Bazel?** The app reports `0.0.0` today because `boss_short_version_plist` ([pkg.bzl](../../installer/pkg.bzl)) writes that value in an unstamped build. In a stamped build it uses the Mac app's version. Teaching it about iOS would mean a new rule and changes to `workspace-status.sh`, which every stamped build runs. Signing already unpacks the `.ipa`, so three `plutil -replace` calls there do the same job. The app reads these keys when it runs, so nothing is compiled again.
- **Build numbers have gaps**, because skipped and failed runs use numbers too. Apple only needs them to rise.
- **Job retry is turned off on the step.** A retried Buildkite job keeps its build number, which Apple would reject as a duplicate. Start a new build instead.
- **Tag:** `boss-ios-v1.0.0-b42` is pushed only after Apple marks the build `VALID`. The tag therefore means "Apple accepted this commit", and the next build's notes start from the right place.
- **Installing by cable** with `install-on-iphone.sh` is unchanged and still reports `0.0.0-dev-unstamped`. That makes it easy to tell from a TestFlight build.

#### App icon and encryption key

`tools/boss/app-macos` has no icon to reuse. The icon is one PNG, checked in at `tools/boss/app-ios/Resources/Assets.xcassets/AppIcon.appiconset/BossIOSIcon-1024.png`: `1024x1024`, opaque, a white bold rounded `B` centered on `#141923`. iOS rounds the corners itself. The asset folder is declared in `CHECKS.yaml` under `boss-ism/committed-screenshots`, which otherwise rejects committed images. That is the setting the check provides for files an app ships, not a bypass. `Info.plist` gains `ITSAppUsesNonExemptEncryption = false`.

#### Independent phone and engine releases

TestFlight updates the phone and `Boss.app` updates the laptop at different times, so an older app will meet a newer engine, and the reverse. The code already covers most of this:

1. **Breaking wire-epoch skew (`SessionService.Handshake`):** Every newly dialed connection calls `SessionService.Handshake` (`min_wire_epoch = 1, max_wire_epoch = 1`, `client_version = BossFullVersion`) before any other RPC and sends `x-boss-wire-epoch: 1` metadata on every call (`BossChannelManager.swift:120-156, 218-235`). If a future engine or app drops Epoch 1, `negotiate::handshake` (`tools/boss/protocol-client/src/negotiate.rs:11-36`) returns `HandshakeReject` with a human-readable `upgrade_message`, which `BossIOS` renders cleanly as `"Update required"` (`DeviceSessionSheet.swift:66`).
2. **Old iOS app → New engine (within Epoch 1):** Root `CHECKS.yaml` gates `tools/boss/protocol-client/proto/**/*.proto` with `proto/breaking` (forbidding tag reuse, type changes, or unreserved removals), bootstrap tags 1–15 are frozen across epochs, and Swift decoders treat unknown protobuf fields, `.UNRECOGNIZED(_)` enum values, and unknown timeline `oneof` variants as non-fatal. Additive engine releases remain compatible with already-installed TestFlight phones.
3. **New iOS app → Old engine (current-state finding on `server_capabilities`):** `HandshakeAccepted` carries `server_capabilities: [String]`, exposed on `BossChannelManager.serverInfo`. Today `Sessions::handshake` (`tools/boss/engine/client-grpc/src/session_service.rs:119`) passes an empty `&[]` slice and `BossIOS` gates no UI affordances on capabilities because all initial `SessionService`, `CoordinatorService`, and `BoardService` RPCs shipped together in Epoch 1. **Load-bearing invariant for future additive RPCs:** any new iOS feature that invokes an RPC or field semantics added after the first TestFlight tag must require an explicit capability token in `HandshakeAccepted.server_capabilities` and hide or disable that affordance when connected to an older engine that omits it, rather than failing mid-gesture with gRPC `UNIMPLEMENTED`.

### 5. Testers

**Recommendation:** Use **internal TestFlight testers only** in an App Store Connect internal group (`Boss Internal`) with automatic build distribution enabled, and set `<key>ITSAppUsesNonExemptEncryption</key><false/>` in `tools/boss/app-ios/Info.plist`.

- **Internal testing mechanics:** Up to 100 team members in App Store Connect (Account Holder, Admin, App Manager, Developer, or Marketing roles) receive builds immediately after Apple's automated binary processing reaches `VALID` (typically 2–10 minutes), with **no human Beta App Review**. Because `BossIOS` uses only standard TLS/HTTPS and OS crypto for paired gRPC connections (no proprietary or non-exempt encryption algorithms), `ITSAppUsesNonExemptEncryption = false` satisfies Apple's export-compliance check automatically so internal builds never stall in App Store Connect awaiting a manual compliance click.
- **What external testing would add (out of scope):** External TestFlight groups support up to 10,000 email or public-link testers outside the App Store Connect team, at the cost of Apple's **Beta App Review** (24–48 hours on the first build of each `CFBundleShortVersionString` train), explicit API submission (`betaAppReviewSubmissions` and `betaGroups` build linkage), and a review-access solution — because `BossIOS` pairs exclusively over a private Tailscale tailnet to the user's own laptop engine, an Apple human reviewer would stay on the pairing screen unless a demo/sandbox mode or review bypass fixture were added to the app.

### 6. Failures and recovery

**Recommendation:** Push the tag only after Apple marks the build `VALID`, and make a new build the recovery for almost everything. A failed run leaves no tag, so the next hourly run tries again with a new build number.

| What went wrong                                                                              | What the pipeline does                                                                                            | What to do                                                                                                                                                                                                                                    |
| -------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **Signing fails**: missing secret, expired or wrong certificate or profile                   | Fails before anything is uploaded, naming the setting.                                                            | Rotate it as described in section 2, then start a build.                                                                                                                                                                                      |
| **Apple rejects the upload**: bad plist, icon or entitlement, or a pending licence agreement | `--validate` or the upload fails with Apple's message.                                                            | Fix the code, or accept the agreement at `developer.apple.com/account`. The next hourly run releases it.                                                                                                                                      |
| **Apple marks the build `INVALID`**                                                          | `finish --wait-valid` fails. No tag.                                                                              | Read Apple's email or the build page, and fix it on `main`.                                                                                                                                                                                   |
| **Processing is slow, or the job dies after the upload**                                     | `finish` gives up after 30 minutes. No tag. The next hourly run uploads the same commit again under a new number. | Usually nothing. Testers may get two identical builds.                                                                                                                                                                                        |
| **A fault lasts for hours**                                                                  | Every hourly run fails. If the fault comes after the upload, each run uploads another build.                      | Set `BOSS_IOS_TESTFLIGHT_ENABLED=0` until it is fixed.                                                                                                                                                                                        |
| **A TestFlight build reaches 90 days old** with no newer one, and stops opening              | Nothing. Apple warns testers by email first.                                                                      | Start a build by hand.                                                                                                                                                                                                                        |
| **A bad build is already on phones**                                                         | iOS cannot go back to a lower build number without deleting the app, which also deletes its pairing.              | In App Store Connect, open the build under TestFlight and choose **Expire Build**. `bossctl flags set client_network_api off` or `bossctl devices revoke` cuts off engine access at once. Then revert the commit on `main` and start a build. |

A failure shows as a red build in `mono-boss-ios-release`, with the reason on the last line of the log.

### 7. Checks before and after the upload

**Recommendation:** Use the tests that already run, Apple's own validator before the upload, and Apple's processing result after it.

1. **Tests.** Mono's CI already builds and tests `//tools/boss/app-ios/...` and `//lib/swift/...` on every pull request and on `main`, including the tests that pair with a real engine and talk to it over gRPC. The release step runs `bazel test //tools/boss/app-ios/... //lib/swift/...` again on the exact commit; cached results make that short.
2. **After signing.** `sign-boss-ios.sh` reads back the bundle ID, the three version keys and the signed entitlements, and runs `codesign --verify --deep --strict`.
3. **Before the upload.** `testflight upload --validate` runs Apple's `altool --validate-app`, which checks the icon, SDK, entitlements and bundle layout.
4. **After the upload.** `testflight finish --wait-valid` requires `processingState == VALID`.

The signed app cannot be started in the iOS Simulator, because it is built for a device. The first real launch is on a tester's phone.

### 8. What the first draft had, and what happens to it

Each extra was tested with one question: does the first working TestFlight build need it?

| Part of the first draft                                             | Decision     | Reason                                                                                                                                                                                        |
| ------------------------------------------------------------------- | ------------ | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Off switch without a code change                                    | **Keep**     | Required. One variable, checked first.                                                                                                                                                        |
| Waiting for Apple to mark the build `VALID`, and tagging only then  | **Keep**     | Required. An upload can succeed and still be rejected later.                                                                                                                                  |
| Real version and rising build number                                | **Keep**     | Required.                                                                                                                                                                                     |
| Apple's `--validate-app` before the upload                          | **Keep**     | One extra command. It finds mistakes before a build number is used at Apple.                                                                                                                  |
| Hourly schedule                                                     | **Keep**     | A Buildkite setting, with no code.                                                                                                                                                            |
| Profile and certificate checks, WWDR G3 and G6                      | **Keep**     | A few lines each. Without them the first failure comes from Apple and is hard to read.                                                                                                        |
| Skip decision in shell and in Rust                                  | **Simplify** | Written once, in shell (section 3).                                                                                                                                                           |
| Separate decision, verification and release steps                   | **Simplify** | One step. This is what makes one skip check enough.                                                                                                                                           |
| Build number computed from tags and App Store Connect               | **Simplify** | Buildkite's build number, as in flunge.                                                                                                                                                       |
| Bazel rule that stamps the iOS version                              | **Simplify** | Three `plutil` calls while signing.                                                                                                                                                           |
| Script that draws the icon                                          | **Simplify** | The PNG is checked in.                                                                                                                                                                        |
| Checks on the binary's architecture, asset catalog and zip entries  | **Simplify** | Apple checks the package itself before accepting it.                                                                                                                                          |
| Error annotations in Buildkite                                      | **Simplify** | A red build with a clear last line.                                                                                                                                                           |
| Warnings 30 days before a certificate or profile expires            | **Defer**    | An expired one fails before the upload with a clear message, and Apple emails the owner first.                                                                                                |
| `boss release --ios` command                                        | **Defer**    | **New Build** in Buildkite does the same.                                                                                                                                                     |
| Lock around the keychain search list                                | **Defer**    | The existing code reads the list back and fails loudly if another job changed it. If that ever happens, there is now one place to add a lock.                                                 |
| Finding an uploaded build again by its commit (four recovery cases) | **Drop**     | A new build is the recovery. The cost is an occasional duplicate in TestFlight.                                                                                                               |
| `BOSS_IOS_FORCE_REBUILD`                                            | **Drop**     | A manual build always releases.                                                                                                                                                               |
| iOS signing check across the pool, and its weekly schedule          | **Drop**     | It was modelled on outages caused by certificates installed on each Mac. The temporary keychain removes that cause. The first real build is the check, and a signing failure uploads nothing. |
| Automatic refresh of a build after 75 days                          | **Drop**     | Apple emails before the 90-day limit, and one manual build fixes it.                                                                                                                          |
| Check that a wire-protocol change comes with a new major version    | **Drop**     | `proto/breaking` and the handshake's "Update required" screen already cover it.                                                                                                               |
| Version stamping for cable installs, and local signing overrides    | **Drop**     | Not part of TestFlight.                                                                                                                                                                       |
| `testflight.toml`                                                   | **Drop**     | Its values are flags or lines in one script.                                                                                                                                                  |

## Risks / open questions

- **First transition from USB development install to TestFlight on the owner's iPhone:** Switching an existing phone from an `Apple Development`-signed `install-on-iphone.sh` build to an App Store/TestFlight-signed build of `dev.spinyfin.bossios` may prompt iOS to overwrite or require deleting the development-signed copy first. Deleting the app clears its iPhone Keychain item, requiring one fresh `bossctl devices pair` QR scan (and `bossctl devices revoke` of the old device entry on the Mac). From the first TestFlight build onward, all TestFlight updates preserve Keychain pairing in place.
- **App Store Connect global app-name uniqueness:** Even for an internal-only TestFlight app that never submits to the public App Store, App Store Connect requires the portal App Name (Step 4 of the portal checklist) to be globally unique across the App Store. If `"Boss"` is already claimed, pick any distinct portal record name (such as `"Spinyfin Boss"`); the label under the icon on testers' iPhones still comes from `CFBundleDisplayName` (`"Boss"`) in `Info.plist`.
- **Shared `Apple Distribution` certificate lifecycle with `flunge`:** Exporting the existing `Apple Distribution: <Name> (6ZYE3S7J62)` certificate for Buildkite secrets avoids Apple's limit on distribution certificates per team, and it means both repositories' iOS pipelines share that 1-year certificate's expiry date. When rotating it next year, avoid revoking the previous certificate until the Macs that sign flunge also hold the replacement.
- **Future additive engine RPCs must populate `server_capabilities`:** As noted in Section 4, `Sessions::handshake` currently sends `server_capabilities: &[]`. That is safe for v1 because every current iOS screen uses baseline Epoch 1 RPCs, and becomes a bug the first time an iOS PR calls a newly added engine RPC against an older laptop engine unless that PR also advertises and checks a capability string in `HandshakeAccepted.server_capabilities`.
- **Moving the keychain code could break Mac signing:** The Mac app, and the tools signed for remote worker Macs, run the moved code. Section 2 describes the protection: a PR that only moves code, unchanged signer tests, a check with real credentials, a preflight that stops the release first, and a one-PR revert.
- **flunge's switch could break a live release:** It is one PR with a pinned version, tried against the real account first. The first release is watched, and reverting the PR restores today's code (section 1).
- **Repeated uploads while Apple is failing:** With no recovery of earlier uploads, a fault after the upload adds one build to TestFlight each hour until someone fixes it or turns the switch off. We accept this for the first version. If it turns out to be common, `finish` can be run by hand on the uploaded build and the tag pushed for it.
- **Two signing jobs on one Mac:** A Mac app release and an iOS release can run on the same host and both edit the keychain search list. The shared code detects a lost entry and fails instead of signing wrongly. A new build fixes it.

## Proposed implementation task breakdown

Breakdown size: 4 entries (4 in-scope, 0 deferred) — Four PRs: three in mono and one in brianduff/flunge. Fewer would mix the Mac app's release signing with new iOS code, or put about 2,000 lines in one review. Line counts: 2,310 lines added or edited (130 + 1,200 + 850 in mono, 130 in flunge), about 760 lines moved unchanged inside mono, and about 1,000 lines deleted from flunge, so the two repositories grow by about 1,310 lines. The previous draft added about 4,050 lines to mono and deleted none. Success is measured by three things that are not true today: a merged change under the iOS paths produces a VALID TestFlight build that reports version 1.0.0 or later with release notes; flunge's next release reaches TestFlight through the same tool and its repository no longer contains App Store Connect code; and a scheduled run with nothing to release ends in under 30 seconds. Boss waits only for entries 1 and 2, never for flunge.

### Extract the temporary-keychain signing code into one shared shell library

Repository: `spinyfin/mono`. Goal delivered: "a repeatable, automated release process, sharing implementation". Move about 760 lines of `tools/boss/installer/sign-boss-app.sh` (the block from the logging and cleanup helpers to `probe_private_key`, excluding `usage` and the notary functions) into a sourced library, and write or edit about 130 more. The diff shows the moved lines twice. Values that are fixed today become variables the caller sets before sourcing: log prefix, setting names, expected certificate-name prefix, scratch and keychain names, and the table of Apple intermediate certificates with their SHA-256 digests. No behaviour change for the Mac app or for `sign-tool`. Keep bash 3.2 compatibility. Follow `sign-standalone-tool.sh`, which is already sourced by the signer for the same reason. Do not change an assertion in `//tools/boss/installer:sign_boss_app_test`, `:sign_boss_app_plan_test`, `//.buildkite/steps/tests:boss_release_signing_flow_test` or `//tools/remote-execution:macos_worker_signing_test`; only their `data` lists may change. The merge also starts a NativeLink worker release, because that pipeline watches the signer; check that it finishes. See section 2 of the design for the Mac release protection and how to go back.

Task kind: project_task

Major deliverables:

1. `tools/boss/installer/signing-keychain.sh`: scratch directory and cleanup traps, temporary keychain, `.p12` import, key partition list, search-list add/remove, Apple intermediate lookup, identity resolution and the private-key probe, moved out of `sign-boss-app.sh`
2. `sign-boss-app.sh` sources the library and keeps only what is specific to the Mac app: notarization, app-bundle signing, its subcommands and its settings
3. `boss-signing-env.sh` gains one generic loader that takes a list of secret names, which its Mac loader calls
4. Every place that copies or lists the signer also carries the new file: Bazel test data, the NativeLink worker bundle and the NativeLink change filter
5. Existing signer tests pass with no edited assertion, and a `BOSS_SIGNING_PREFLIGHT=1` build of the PR branch is green before the merge

Likely changed files:

- `tools/boss/installer/signing-keychain.sh`
- `tools/boss/installer/sign-boss-app.sh`
- `tools/boss/installer/BUILD.bazel`
- `.buildkite/steps/boss-signing-env.sh`
- `.buildkite/steps/nativelink-release.sh`
- `.buildkite/steps/tests/BUILD.bazel`
- `tools/remote-execution/BUILD.bazel`
- `tools/remote-execution/nativelink/release/bundle.py`
- `tools/remote-execution/tests/release_test.py`
- `tools/boss/docs/boss-app-signing.md`

Estimated size: ~10 files / ~890 changed lines

Reasoning: Delivers "sharing implementation" for signing: the Mac app and the iOS app use one copy of the keychain code. It is its own PR so that reverting it restores the Mac signer and touches nothing else. It comes before the iOS signer, which uses it.

Scope: in-scope

Effort: medium

Dependencies: none

### Add `//tools/testflight` and publish it with the existing release-tool binaries

Repository: `spinyfin/mono`. Goal delivered: "sharing implementation with flunge's iOS releases where that is worthwhile". New crate `tools/testflight`, modelled on `tools/release/BUILD.bazel` (`//lib/rust/process_runner`, `//lib/rust/git_utils`, `//tools/changelog:git_changelog_lib`). Port the behaviour of `cli/release_orchestrator/src/ios/asc.rs` and `notes.rs` in `brianduff/flunge`, including what they learned: the token is on `altool`'s stderr and is never printed, curl settings go in a 0600 file, notes are capped at 3,500 characters, and a second write updates the existing `en-US` text. `notes` prints bounded text for a commit range. `upload` runs Apple's upload for an IPA and, with `--validate`, Apple's validation first. `finish` waits for the build to appear, writes the notes and, with `--wait-valid`, exits non-zero unless Apple marks the build `VALID`. The commands share no state, so a caller can do its own work between them. Credentials come from the three `APP_STORE_CONNECT_*` variables both repositories already use. No skip rule, tagging, build numbering, signing or Boss name belongs in this crate. Publishing needs one `required_assets` entry, `tools/testflight/` in `change_paths` and in `tools/release/PROJECT.yaml`, and a second `--asset` in `phase_darwin`; about 12 lines and no new pipeline. Done when unit tests cover each command against a fake process runner and a `release-v*` release carries the new asset.

Task kind: project_task

Major deliverables:

1. `//tools/testflight:testflight` with three separate commands, `notes`, `upload` and `finish`, and no product constants: bundle ID, repository, path globs, refs and build number are flags
2. App Store Connect code moved from flunge's `asc.rs` and `notes.rs` with their tests, plus the check that Apple's `processingState` is `VALID`
3. Release notes come from `//tools/changelog:git_changelog_lib`, linked in process
4. `bin/testflight` in mono through `REPOBIN.toml`
5. `testflight-aarch64-apple-darwin` and its checksum attached to each `release-v*` GitHub release by the existing `mono-release` pipeline

Likely changed files:

- `tools/testflight/BUILD.bazel`
- `tools/testflight/Cargo.toml`
- `tools/testflight/README.md`
- `tools/testflight/src/main.rs`
- `tools/testflight/src/lib.rs`
- `tools/testflight/src/altool.rs`
- `tools/testflight/src/asc.rs`
- `tools/testflight/src/asc_tests.rs`
- `tools/testflight/src/notes.rs`
- `tools/testflight/src/notes_tests.rs`
- `tools/changelog/BUILD.bazel`
- `tools/release/release.toml`
- `tools/release/PROJECT.yaml`
- `.buildkite/steps/release-release.sh`
- `REPOBIN.toml`
- `Cargo.toml`
- `Cargo.lock`

Estimated size: ~17 files / ~1200 changed lines

Reasoning: Delivers "sharing implementation with flunge's iOS releases": this is the one copy of the App Store Connect, upload and release-notes code that both repositories will run.

Scope: in-scope

Effort: large

Dependencies: none

### Release the Boss iOS app to TestFlight from a one-step Buildkite pipeline

Repository: `spinyfin/mono`. Goal delivered: "Boss iOS builds reach TestFlight through a repeatable, automated release process". One Buildkite step on `macos-arm64` with concurrency 1, on `main` only, with job retry turned off. The script exits 0 when `BOSS_IOS_TESTFLIGHT_ENABLED` is not `1`; exits 0 on a scheduled run when `git diff --quiet` finds no change under the iOS paths since the last `boss-ios-v*` tag; then runs `bin/testflight notes`, `bazel test`, `bazel build`, `sign-boss-ios.sh`, `bin/testflight upload --validate`, `bin/testflight finish --wait-valid`, and pushes `boss-ios-v<version>-b<build>`. The marketing version is a constant in the script and the build number is `BUILDKITE_BUILD_NUMBER`. `sign-boss-ios.sh` sets `CFBundleShortVersionString`, `CFBundleVersion` and `BossFullVersion` with `plutil` before signing, so no Bazel stamping rule changes. It ships off: the account owner completes the portal steps, registers the pipeline and its hourly schedule, and sets the switch to `1`. The task is finished only when the first build is `VALID` and installed. Sections 2 to 7 of the design give the exact order, checks and failure behaviour.

Task kind: project_task

Major deliverables:

1. `sign-boss-ios.sh`: sets the version keys, embeds the profile, signs with the shared library and packs the IPA
2. `ipa-signing.sh`: IPA unpack, profile decoding and entitlement code moved out of `install-on-iphone.sh` and used by both scripts
3. `boss-ios-release.sh` and `pipeline-boss-ios-release.yml`: off switch, one skip check, build, sign, upload, wait for `VALID`, tag
4. App icon PNG and asset catalog, and `ITSAppUsesNonExemptEncryption = false`
5. Apple WWDR G3 and G6 intermediate certificates with pinned digests
6. Shell tests for the signer and the release script, and a one-page runbook
7. After the account owner's portal steps: a first `VALID` build installed from TestFlight that reports `1.0.0 (<build number>)`

Likely changed files:

- `tools/boss/app-ios/scripts/sign-boss-ios.sh`
- `tools/boss/app-ios/scripts/ipa-signing.sh`
- `tools/boss/app-ios/scripts/install-on-iphone.sh`
- `tools/boss/app-ios/scripts/tests/sign_boss_ios_test.sh`
- `tools/boss/app-ios/BUILD.bazel`
- `tools/boss/app-ios/Info.plist`
- `tools/boss/app-ios/Resources/Assets.xcassets/Contents.json`
- `tools/boss/app-ios/Resources/Assets.xcassets/AppIcon.appiconset/Contents.json`
- `tools/boss/app-ios/Resources/Assets.xcassets/AppIcon.appiconset/BossIOSIcon-1024.png`
- `tools/boss/installer/certs/AppleWWDRCAG3.cer`
- `tools/boss/installer/certs/AppleWWDRCAG6.cer`
- `tools/boss/installer/BUILD.bazel`
- `tools/boss/installer/testdata/fake_apple_tools.sh`
- `CHECKS.yaml`
- `.buildkite/pipeline-boss-ios-release.yml`
- `.buildkite/steps/boss-ios-release.sh`
- `.buildkite/steps/tests/boss_ios_release_test.sh`
- `.buildkite/steps/tests/BUILD.bazel`
- `tools/boss/docs/runbooks/boss-ios-testflight-release.md`
- `tools/boss/docs/operational-docs.md`

Estimated size: ~20 files / ~850 changed lines

Reasoning: Delivers "Boss iOS builds reach TestFlight through a repeatable, automated release process". It is the first user of the shared tool and does not wait for flunge.

Scope: in-scope

Effort: large

Dependencies: Add `//tools/testflight` and publish it with the existing release-tool binaries, Extract the temporary-keychain signing code into one shared shell library

### brianduff/flunge: call the shared TestFlight tool and delete flunge's copy

Repository: `brianduff/flunge`, not `spinyfin/mono`. Goal delivered: "sharing implementation with flunge's iOS releases where that is worthwhile". About 130 lines added or edited and about 1,000 deleted. In `ios_testflight_mutate`, keep today's order: check out the commit, `notes`, archive and export, `upload`, push both tags, `finish`, PR comment. Pass neither `--validate` nor `--wait-valid`, so the release behaves as it does today; each can be turned on later by adding the flag. Keep the private-key formatting and key file, because `xcodebuild` reads them. Before merging, run `bin/testflight finish` once by hand against the newest flunge build already in TestFlight, passing its existing notes; it rewrites the same text and proves credentials, app lookup and notes on the real account. To go back, revert the PR: tags, secrets, metadata and pipelines are unchanged, and the old `changelog-v0.1.1` download stays published. Section 1 of the design lists each function that goes and each that stays.

Task kind: project_task

Major deliverables:

1. PR in `brianduff/flunge` that runs `bin/testflight notes`, `upload` and `finish` in place of its own App Store Connect, upload and release-notes code
2. Deleted: `src/ios/asc.rs`, `src/ios/notes.rs`, the `altool` upload call, `capture_command_stderr`, and the fakes and tests that exist only for them, about 1,000 lines
3. `bin/changelog`, its bootstrap script and its lock renamed to `bin/testflight`, pinned to a published `release-v*` version and checksum
4. Archive and export, version bump, tags, build number, skip rule, pipeline metadata and PR comment unchanged
5. First flunge release after the merge reaches TestFlight with its notes

Likely changed files:

- `cli/release_orchestrator/src/ios.rs`
- `cli/release_orchestrator/src/ios/asc.rs`
- `cli/release_orchestrator/src/ios/notes.rs`
- `cli/release_orchestrator/src/ios/tests.rs`
- `cli/release_orchestrator/src/main.rs`
- `cli/release_orchestrator/src/testutil.rs`
- `cli/release_orchestrator/src/tests/unit.rs`
- `cli/release_orchestrator/BUILD.bazel`
- `bin/changelog`
- `bin/changelog-bootstrap.sh`
- `bin/changelog.lock`
- `bin/testflight`
- `bin/testflight-bootstrap.sh`
- `bin/testflight.lock`
- `bin/README.md`
- `docs/design-docs/buildkite-ios-testflight-release.md`

Estimated size: ~16 files / ~1130 changed lines

Reasoning: Delivers "sharing implementation with flunge's iOS releases": after this PR only one copy of the TestFlight code exists. It waits for the first working Boss build so that flunge adopts a tool that has already released an app.

Scope: in-scope

Effort: medium

Dependencies: Release the Boss iOS app to TestFlight from a one-step Buildkite pipeline

Non-blocking merge-order hints:

- Extract the temporary-keychain signing code into one shared shell library / Add `//tools/testflight` and publish it with the existing release-tool binaries: They touch different files and can be built and merged in either order.
