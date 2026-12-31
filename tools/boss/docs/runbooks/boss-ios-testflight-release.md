# Release Boss iOS to TestFlight

**Ships inert:** register the pipeline and complete Apple provisioning before
setting `BOSS_IOS_TESTFLIGHT_ENABLED=1`. Unset or `0` stops manual and scheduled
releases before fetching tags, loading secrets or starting Bazel.

## One-time setup

The Apple Developer Account Holder (or Admin for provisioning) for team
`6ZYE3S7J62` completes the [portal checklist](../designs/boss-ios-app-release-process-and-testflight.md#account-owner-setup-in-apples-portals):

1. Accept pending agreements and confirm explicit App ID `dev.spinyfin.bossios`.
2. Export the team's Apple Distribution certificate/private key as a protected
   `.p12`. Create an App Store Connect provisioning profile for this App ID
   and certificate, with no device list. Do not revoke flunge's certificate.
3. Create the Boss app record with Full Access and SKU `boss-ios`; ensure the
   team API key can upload builds and edit beta release notes.
4. Create internal group `Boss Internal`, enable automatic distribution and
   add testers as App Store Connect team users.

A Buildkite administrator stores these cluster secrets, granting this pipeline
access. No agent needs a certificate, profile or keychain installed:

| Secret                                 | Value                                          |
| -------------------------------------- | ---------------------------------------------- |
| `BOSS_DEVELOPER_TEAM_ID`               | Existing team ID `6ZYE3S7J62`                  |
| `BOSS_IOS_DISTRIBUTION_IDENTITY`       | Full `Apple Distribution: … (6ZYE3S7J62)` name |
| `BOSS_IOS_DISTRIBUTION_P12_BASE64`     | Base64 of the exported certificate/private key |
| `BOSS_IOS_DISTRIBUTION_P12_PASSWORD`   | Export password                                |
| `BOSS_IOS_PROVISIONING_PROFILE_BASE64` | Base64 of the App Store profile                |
| `APP_STORE_CONNECT_KEY_ID`             | Existing team API key ID                       |
| `APP_STORE_CONNECT_ISSUER_ID`          | Existing API issuer UUID                       |
| `APP_STORE_CONNECT_PRIVATE_KEY`        | Existing `.p8` private key text                |

Register `mono-boss-ios-release` against `spinyfin/mono`, default branch `main`.
Use bootstrap command
`buildkite-agent pipeline upload .buildkite/pipeline-boss-ios-release.yml`.
Disable builds on pushes and pull requests. Add an hourly schedule on `main`,
for example `0 * * * *` in UTC. The release step uses `macos-arm64`, concurrency
group `mono-boss-ios-release` with limit 1, and disables automatic and manual
job retries. The checkout needs tag-push permission. After portal and secret
setup, set `BOSS_IOS_TESTFLIGHT_ENABLED=1` in the pipeline environment and
start a **new build** on `main`.

## Release behavior

Scheduled builds fetch `boss-ios-v*` tags and compare the tag with the highest
build number against `HEAD` for the app, protocol client, linked first-party
Swift libraries and release script. No change exits successfully before tool
bootstrap. Failed fetches/comparisons fail the build. Manual builds always
release; other branches and job retries are refused.

The step generates notes with `bin/testflight notes`, runs
`bazel test //tools/boss/app-ios/... //lib/swift/...`, builds an arm64 device
IPA, and calls `sign-boss-ios.sh`. Marketing version `1.0.0` is a constant in
the release script; the build number is `BUILDKITE_BUILD_NUMBER`. The signer
writes the three version keys, validates the profile/certificate, signs nested
libraries before the app, verifies signatures and entitlements, and packs an
IPA without extended attributes. Temporary keychains/files are removed on exit.

The TestFlight executable behind the workspace shim is resolved and copied
before credentials are exported, so shim bootstrap never passes secrets to
Bazel. `upload --validate` runs Apple's validator before uploading.
`finish --wait-valid` writes `en-US` notes and waits for `VALID`. Only then is
`boss-ios-v1.0.0-b<build>` pushed, recording the accepted source for the next
scheduled comparison and release notes.

## First release acceptance

Record the Buildkite build number/commit, the App Store Connect `VALID` result
and release notes, and the tester's installation result. Install from
TestFlight on an iPhone, open Boss, pair if needed, connect to the laptop, and
verify the session sheet reports `1.0.0 (<build number>)` and the icon appears.
Switching from a development install may require removing it and pairing again.
Routine TestFlight updates should preserve pairing.

Run the hourly schedule without changing a watched path and record elapsed
time. The design's under-30-second target remains unverified until measured
on a real agent; this workflow makes no measured performance claim.

## Failure and recovery

- Missing secrets, incorrect/expired profile or signing failure: fix the named
  setting, then start a new build. Rotate the `.p12` and profile together;
  retain the old certificate while flunge uses it.
- Apple validation/upload rejection: correct metadata, signing or pending
  agreements using Apple's error, then start a new build.
- `INVALID`, processing timeout or failure after upload: no tag is pushed.
  A new build uses a fresh number. The previous upload may still finish, so
  testers may receive two builds. Never retry the old job.
- Tag push failure after `VALID`: confirm the accepted build and commit before
  manually recovering its tag, or start a new build with a fresh number.
- Repeated failures: set `BOSS_IOS_TESTFLIGHT_ENABLED=0` while repairing them.
  Disabling only the schedule leaves manual releases enabled.
- Bad installed build: expire it in App Store Connect, revert on `main`, and
  start a new build. Revoke the paired device's engine access if needed.
  TestFlight builds expire after 90 days; manually release if no code changed.

WWDR G3/G6 certificates come from Apple's certificate authority and are pinned
by SHA-256 in the signer. Tests exercise both chains without a real keychain.
Cable installs still use `install-on-iphone.sh` and an unstamped version.
