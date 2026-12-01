# Boss.app code signing and notarization

Every published `Boss.app` is signed with a **Developer ID Application** certificate under the hardened runtime, notarized by Apple, and stapled. This document says why, how the release step does it, what has to be installed on the release agent, how to check a release, and how to rotate the certificate.

- Signer: [`tools/boss/installer/sign-boss-app.sh`](../installer/sign-boss-app.sh)
- Entitlements: [`tools/boss/installer/entitlements/app.entitlements`](../installer/entitlements/app.entitlements)
- Release step: [`.buildkite/steps/boss-release.sh`](../../../.buildkite/steps/boss-release.sh) — see [`buildkite-release-setup.md`](buildkite-release-setup.md) for the rest of the release
- Hand-run `.pkg` driver: [`tools/boss/installer/release.sh`](../installer/release.sh), which signs the app with the same signer

There is no ad-hoc mode, no "skip signing" switch and no identity auto-detection anywhere in this path. A release agent that cannot sign or cannot notarize fails the release step with a message naming what is missing.

---

## Why the signature matters

macOS records a privacy grant (System Settings → Privacy & Security: Developer Tools, Files and Folders, Full Disk Access, …) against the app's **designated requirement**: a rule, derived from the code signature, that says which code counts as "this app". When Boss is replaced by a new build, the grant still applies only if the new build satisfies the requirement that was recorded.

Boss needs the **Developer Tools** grant. It lets everything Boss starts — the engine, tmux, worker agents, Bazel, and the test binaries and tools they build and run — run freshly built executables without each one being scanned by `syspolicyd`/XProtect first. Without it local builds and tests pay for that scan in CPU and latency.

### What releases looked like before

Until this signing step existed, the release step uploaded the zip Bazel built. `rules_apple` signs a `macos_application` ad-hoc when it is given no identity, the bundled tools kept the ad-hoc signature the linker gives every arm64 binary, and nothing re-signed any of it. Read from two consecutive published releases with `codesign -dv --verbose=4` and `codesign -d -r-`:

| Object (`Boss.app/…`)                    | 1.0.1156                                             | 1.0.1157                                             |
| ---------------------------------------- | ---------------------------------------------------- | ---------------------------------------------------- |
| the app itself                           | `cdhash H"e843a7fe550278f5f73815750b4cf13dfe7061be"` | `cdhash H"5da696db463e9bf70c51611810597c44fe47bf9e"` |
| `Contents/Resources/bin/engine`          | `cdhash H"f824ca0d5d9ffe6e1aff124feab3fade6dd37293"` | `cdhash H"d4275d2fe273d46afbeefba65ddd9030712bcd5c"` |
| `Contents/Resources/bin/boss`            | `cdhash H"4eee88f9abefd219d06ee23742438df06b313751"` | `cdhash H"ac8b8749f5073d9aaa4d9687e77de7358e7d1023"` |
| `Contents/Resources/bin/bossctl`         | `cdhash H"8f01ee9dfca2b94d287fbe669447c20cfad3eba4"` | `cdhash H"449ff17afc800cad1a380a2f1df93896dea21875"` |
| `Contents/Resources/bin/boss-agent-host` | `cdhash H"1cbacd212e7260259b9e5b0e0793cc82c7768ea3"` | unchanged (the file was byte-identical)              |
| `Contents/Resources/bin/boss-event`      | `cdhash H"a38173ba57ebecc41492a7a3ff81d36d174acb86"` | unchanged                                            |
| `Contents/Resources/bin/cube`            | `cdhash H"4d4f4d20e74aaeda7fcf3131b190c4fd7d1a64d5"` | unchanged                                            |
| `Contents/Resources/bin/exit-observer`   | `cdhash H"fce4df91aa8a82841d6d4d8626c4823672a364b1"` | unchanged                                            |
| `Contents/Resources/bin/repobin`         | `cdhash H"b7f6f75fd75a40295a7d4b4abf874909cb3cf0a4"` | unchanged                                            |

Each cell is the whole designated requirement (`# designated => cdhash H"…"`). In both releases the app reported `CodeDirectory … flags=0x2(adhoc)` and each tool `flags=0x20002(adhoc,linker-signed)`, all with `Signature=adhoc`, `TeamIdentifier=not set`, no hardened runtime and no entitlements. `codesign --verify --deep --strict` accepted them (an ad-hoc signature is internally consistent) and `spctl --assess --type execute` rejected them.

A `cdhash` is a hash of that exact build of the code. The app's changed in every release looked at (1.0.1155, 1.0.1156 and 1.0.1157 are three different values), so to macOS each update was a different app and the Developer Tools grant recorded for the previous one no longer matched. That is why the grant had to be re-enabled by hand after updates.

### What releases look like now

A Developer ID signature gives the app this designated requirement:

```
identifier "dev.spinyfin.bossmacapp" and anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] /* exists */ and certificate leaf[field.1.2.840.113635.100.6.1.13] /* exists */ and certificate leaf[subject.OU] = "<TEAM>"
```

It says "code with this bundle identifier, signed with a Developer ID Application certificate that Apple issued to team `<TEAM>`". Nothing in it depends on the contents of the build, or on which certificate of that team made the signature. Every release therefore has the same designated requirement, and a grant given once keeps applying.

The grant belongs to the app: macOS attributes the processes Boss starts to the app that is responsible for them. The command line tools in `Contents/Resources/bin/` are nevertheless signed with the same identity and get the same kind of requirement (`identifier "dev.spinyfin.bossmacapp.<tool>" and … certificate leaf[subject.OU] = "<TEAM>"`), so a grant given to one of them directly — Full Disk Access for an engine started outside the app, say — survives updates as well.

---

## What the signer does

[`sign-boss-app.sh`](../installer/sign-boss-app.sh) is the only place a `Boss.app` gets its distribution signature.

| Subcommand                       | What it does                                                                                                      |
| -------------------------------- | ----------------------------------------------------------------------------------------------------------------- |
| `preflight [--notary]`           | Proves the signing identity (and, with `--notary`, the notary credentials) can be used. Signs nothing that ships. |
| `plan <Boss.app>`                | Prints what `sign` would sign, in order. Reads the bundle only.                                                   |
| `sign <Boss.app>`                | Signs every Mach-O inside-out, then the bundle, then checks every signature.                                      |
| `notarize <Boss.app> <out.zip>`  | Notarizes a signed app, staples the ticket, has Gatekeeper assess it, and writes the zip.                         |
| `release-zip <in.zip> <out.zip>` | Extracts a zip holding `Boss.app`, then `sign` and `notarize` into `<out.zip>`.                                   |

`sign` works in this order:

1. It resolves `BOSS_DEVELOPER_ID_APPLICATION` to exactly one valid identity. It refuses an identity that is missing, ambiguous, not a Developer ID Application certificate, or not from `BOSS_DEVELOPER_TEAM_ID`. From here on it signs by the certificate's SHA-1 hash.
2. It finds every Mach-O file in the bundle by its content, not from a list of names, so a newly bundled tool cannot be left unsigned. Each one other than the app's main executable is signed deepest first with `codesign --force --options runtime --timestamp --identifier dev.spinyfin.bossmacapp.<file name>` and no entitlements. A Mach-O inside a nested code bundle (`.framework`, `.xpc`, …) stops the run: Boss ships none today, and one must be signed as a bundle rather than skipped.
3. It signs the bundle, which signs the main executable and seals the signatures made in step 2, with the same options plus `--entitlements app.entitlements`.
4. It reads every signature back and requires: not ad-hoc, hardened runtime, a Developer ID Application authority, a secure timestamp, the expected team, the expected identifier, and a designated requirement of the form shown above (a `cdhash` requirement is an error). It prints each `designated => …` line into the release log. Then `codesign --verify --deep --strict` must accept the bundle.

`notarize` then:

1. zips the app and submits it with `xcrun notarytool submit --wait`. Anything other than `Accepted` is a failure; Apple's log for the submission is printed and no zip is written.
2. staples the ticket to the app with `xcrun stapler staple`.
3. builds the zip that ships, extracts it again the way the in-app updater does (`ditto -x -k`), and checks that extracted copy with `codesign --verify --deep --strict`, `xcrun stapler validate`, and `spctl --assess --type execute`, which must report `source=Notarized Developer ID`. A host with Gatekeeper assessment switched off accepts anything, so an acceptance without that source is treated as a failure.
4. only then moves the zip to `<out.zip>`. A caller can never pick up a zip that failed a check.

Both zips are written without extended attributes (`ditto -c -k --norsrc --noextattr --noqtn --keepParent`). macOS tags the files a build agent writes with `com.apple.provenance`, and `ditto` would otherwise store each tag as an AppleDouble `._` entry, which a plain `unzip` turns into a stray file inside the signed bundle. Nothing in the signature needs extended attributes: the Mach-O signatures are embedded, and the bundle's seal and the stapled ticket are ordinary files under `Contents/`.

## Entitlements

The app is signed with an empty entitlements list and the bundled tools with none. Boss runs under the hardened runtime without the App Sandbox, and nothing it does needs an exception:

- **Child processes, pseudo-terminals, network.** Starting the engine, tmux, agents and build tools, opening ptys for the embedded terminals, and making network connections are not restricted by the hardened runtime. They need entitlements only inside the App Sandbox.
- **Library validation.** Every Mach-O in the bundle links system libraries only; GhosttyKit is linked statically. No code signed by anyone else is loaded, so `com.apple.security.cs.disable-library-validation` is not needed.
- **Generated code.** Nothing is compiled or loaded into executable memory at run time. The terminal renderer compiles Metal shaders through the system, and Ghostty's own notarized releases carry neither `com.apple.security.cs.allow-jit` nor `com.apple.security.cs.allow-unsigned-executable-memory`.
- **Keychain.** `keychain-access-groups` is a restricted entitlement: macOS refuses to start a program that claims it unless an embedded provisioning profile authorises it. Boss ships no profile, so the entitlement is not claimed. The app and the engine check for it at run time and, finding none, keep secrets in the same `0600` file store every release so far has used. Moving to the data-protection keychain needs a provisioning profile and a team-prefixed access group; it is a separate change.
- **Camera, microphone, Apple Events and similar.** A program run from a Boss terminal that asks for one of these is asking on Boss's behalf. Boss's `Info.plist` has no usage descriptions, so macOS already refuses such requests, signed or not. Allowing one means adding the usage description and the matching `com.apple.security.*` entitlement together.

Two consequences of the hardened runtime worth knowing: a debugger cannot attach to a released binary (there is no `get-task-allow`), and released binaries ignore `DYLD_*` environment variables. Use a local `bazel build` for either.

Add an entitlement only together with the code that needs it, and record the reason here and in the entitlements file.

---

## Settings

The signer reads its configuration from the environment. `boss-release.sh` fills each name from the step's environment first and from the Buildkite secrets store (`buildkite-agent secret get <NAME>`) second, the same way it reads the `BOSS_SHAKE_*` secrets, and passes a setting with no value on as unset. None of the values is echoed.

| Name                                  | Required                | Meaning                                                                                                                                      |
| ------------------------------------- | ----------------------- | -------------------------------------------------------------------------------------------------------------------------------------------- |
| `BOSS_DEVELOPER_ID_APPLICATION`       | yes                     | The signing identity: the certificate's full name, `Developer ID Application: <name> (<TEAM>)`, or its 40-character SHA-1 hash.              |
| `BOSS_DEVELOPER_TEAM_ID`              | yes                     | The 10-character Apple team id the identity must belong to. It is the part of the designated requirement that must never change by accident. |
| `BOSS_CODESIGN_KEYCHAIN`              | no                      | Path of a keychain file that holds the identity, when it is not in the agent user's login keychain.                                          |
| `BOSS_CODESIGN_KEYCHAIN_PASSWORD`     | no                      | Unlocks `BOSS_CODESIGN_KEYCHAIN` before signing. Needs `BOSS_CODESIGN_KEYCHAIN`.                                                             |
| `AC_KEYCHAIN_PROFILE`                 | one notary option       | Name of a `notarytool store-credentials` profile in the agent user's keychain.                                                               |
| `APP_STORE_CONNECT_KEY_ID`            | the other notary option | App Store Connect API key id.                                                                                                                |
| `APP_STORE_CONNECT_ISSUER_ID`         | with the key id         | The issuer id of that key.                                                                                                                   |
| `APP_STORE_CONNECT_PRIVATE_KEY`       | with the key id         | The text of the key's `.p8` file. Multi-line, or with literal `\n` in place of newlines.                                                     |
| `BOSS_NOTARY_TIMEOUT`                 | no (default `30m`)      | How long `notarytool` waits for Apple's verdict. The release step itself is capped at 90 minutes.                                            |
| `BOSS_CODESIGN_PROBE_TIMEOUT_SECONDS` | no (default `60`)       | How long `preflight` waits for its trial signature before deciding `codesign` is stuck on a keychain prompt.                                 |

The two timeouts are read from the environment only; the release step does not look them up in the secrets store.

The team id is not a secret (it is readable from any signed copy of the app), but it is configuration that belongs to the repo owner, so it is supplied alongside the identity rather than written into the repository.

---

## One-time setup on the release agent

The `boss-release` step runs on the macOS queue (`BUILDKITE_MACOS_QUEUE`, default `macos-arm64`). Everything below has to be true for the user the Buildkite agent runs as, on every agent of that queue that can pick the step up.

**Status when this was written (December 2026):** no Developer ID Application certificate was found for the repo owner's Apple Developer team. None is installed where the release step could use it, and the team's existing signing set-up is for an iOS app distributed through App Store Connect, with certificates Apple manages in the cloud; those are Apple Distribution / Apple Development certificates and cannot sign an app distributed outside the App Store. A Developer ID Application certificate therefore has to be created once, on the release agent. It can come from the same team, and should, so there is one team id to keep stable. If the team already has one somewhere else, create another on the agent rather than moving that private key: a team can hold several, and they all give the same designated requirement.

### What the Flunge pipeline was found to use

The team's existing signing set-up belongs to `brianduff/flunge` (a private repository), inspected at commit `ec8dfe5743f4` of its default branch. The files that matter are `docs/references/buildkite-ios-signing-runbook.md`, `.buildkite/release-ios-testflight.pipeline.yml` and `.buildkite/scripts/release_ios_testflight.sh`. They show an iOS app archived by `xcodebuild` with `-allowProvisioningUpdates` (Xcode cloud signing), authenticated with the `APP_STORE_CONNECT_*` Buildkite secrets, on hosts that hold an "Apple Distribution" identity. There is no Developer ID Application certificate or Mac-app notarization anywhere in it, so nothing there can be reused to sign Boss. The Apple team is the one Boss should use; its team id is deliberately not written in this repository and is supplied as `BOSS_DEVELOPER_TEAM_ID`. Only the non-secret files were read; no secret value was accessed.

### 1. Create the Developer ID Application certificate

Only the team's **Account Holder** can create Developer ID certificates. Create the key on the release agent so the private key never has to be moved:

1. Log in to the release agent as the user the Buildkite agent runs as.
2. Open **Keychain Access → Certificate Assistant → Request a Certificate From a Certificate Authority…**, fill in an email address and a name, and choose **Saved to disk**. This creates the key pair in that user's login keychain and writes a `.certSigningRequest` file. The request file holds no secret.
3. As the Account Holder, go to **developer.apple.com → Account → Certificates, IDs & Profiles → Certificates → +**, choose **Developer ID Application** (under Software), keep the default **G2 Sub-CA** profile type, upload the request file and download the `.cer`.
4. On the release agent, open the `.cer` (or `security import developerID_application.cer -k ~/Library/Keychains/login.keychain-db`). The `.cer` is the public certificate.

Xcode does the same in one step on a Mac where it is signed in as the Account Holder: **Xcode → Settings → Accounts → the team → Manage Certificates… → + → Developer ID Application**.

Then check:

```sh
security find-identity -v -p codesigning
```

It must list one `"Developer ID Application: <name> (<TEAM>)"` line. If the certificate is in the keychain but not listed as valid, install Apple's **Developer ID - G2** intermediate certificate from <https://www.apple.com/certificateauthority/>.

Do not use the **Developer ID Installer** certificate here (it signs `.pkg` files; only the hand-run `release.sh` needs one), and do not use an Apple Distribution or Apple Development certificate: the signer refuses all three.

### 2. Let the agent use the key without a person present

`codesign` asks for permission the first time it uses a key. On an agent nobody sees that dialog, and the job would hang.

- In a desktop session on the agent, run `tools/boss/installer/sign-boss-app.sh preflight` once (with the two required settings exported) and answer the dialog with **Always Allow**; or
- authorise the Apple tools for the key from a terminal. Leaving `-k` off makes it ask for the keychain password rather than taking it on the command line:

  ```sh
  security set-key-partition-list -S apple-tool:,apple:,codesign: -s ~/Library/Keychains/login.keychain-db
  ```

The login keychain is unlocked only while that user has a login session. If the Buildkite agent runs without one (a LaunchDaemon, or over SSH), keep the identity in a dedicated keychain instead, add it to the user's keychain search list (`security list-keychains -d user -s <that keychain> login.keychain-db`), and set `BOSS_CODESIGN_KEYCHAIN` to its path and `BOSS_CODESIGN_KEYCHAIN_PASSWORD` to its password. The signer unlocks it before signing.

A second release agent needs the identity too. Apple lets a team hold more than one Developer ID Application certificate, and the designated requirement names the team rather than a certificate, so the simplest way is to repeat step 1 on that agent and give it a certificate of its own. Keep `BOSS_DEVELOPER_ID_APPLICATION` as the certificate's name: the name is the same on every agent, but a SHA-1 hash in a shared secret matches one agent's certificate only, so the release would go red whenever another agent picked it up.

### 3. Notary credentials

Either of:

- **An App Store Connect API key** (`APP_STORE_CONNECT_KEY_ID`, `APP_STORE_CONNECT_ISSUER_ID`, `APP_STORE_CONNECT_PRIVATE_KEY`). These are the names the team's iOS pipeline already uses for its App Store Connect key, so if those Buildkite secrets are visible to the `mono` pipeline nothing new has to be created, provided the key's role allows notarization (Apple documents the Developer role or higher). Otherwise create a team key at **App Store Connect → Users and Access → Integrations → App Store Connect API** and store the three values as Buildkite secrets.
- **A keychain profile** (`AC_KEYCHAIN_PROFILE`). On the agent, as the agent user, run `xcrun notarytool store-credentials <profile name>` and answer its questions, then set `AC_KEYCHAIN_PROFILE` to the profile name.

### 4. Provide the settings

Set `BOSS_DEVELOPER_ID_APPLICATION` and `BOSS_DEVELOPER_TEAM_ID` (and whichever optional ones apply) either as Buildkite secrets of exactly those names, scoped like the `BOSS_SHAKE_*` secrets in [`buildkite-shake-secrets-setup.md`](buildkite-shake-secrets-setup.md), or in the agent's environment.

### 5. Check it

On the release agent, as the agent user, from a checkout of this repository and with the settings exported:

```sh
tools/boss/installer/sign-boss-app.sh preflight --notary
```

A working set-up prints:

```
[sign-boss-app] signing identity ok: Developer ID Application, team <TEAM>, certificate SHA-1 <hash>
[sign-boss-app] notary credentials ok (api-key)
```

`preflight` resolves the identity, makes one throwaway signature on a scratch file to prove the key can be used unattended, and asks Apple's notary service for the submission history to prove the credentials. It leaves nothing behind.

---

## What a release run does

In `boss-release.sh`, in order:

1. The cheap "already released" skip and `ci-env.sh`, as before.
2. Load the shake secrets and the signing settings.
3. **`sign-boss-app.sh preflight --notary`.** This is before `release prepare` on purpose: `prepare` pushes the tag and creates the draft release, so an agent that could not sign would otherwise strand a tag and a draft on every run.
4. `release prepare`. No tag means nothing to release, and the step ends.
5. `bazel build` of `//tools/boss/app-macos:Boss`, and the stamped-version check of the zip it produced.
6. **`sign-boss-app.sh release-zip <built zip> <signed zip>`.**
7. The stamped-version check again, on the signed zip, which also runs the signed `boss` and `bossctl`.
8. `release upload` of the **signed** zip, then `release publish`. The zip Bazel built is never uploaded.

### When it fails

| Where                                                                                                           | What is left behind                      | What to do                                                                                                                                                                                   |
| --------------------------------------------------------------------------------------------------------------- | ---------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `preflight`: `No usable Developer ID Application signing identity: …`                                           | Nothing: no tag, no draft, no build.     | The message names the cause (setting not set, no matching certificate, wrong certificate type, wrong team, key not usable). Fix it on the agent per the setup above and re-run.              |
| `preflight`: `No usable notary credentials …` or `Apple's notary service rejected the configured credentials …` | Nothing.                                 | Fix the notary settings. A failure to reach Apple reads the same way; re-run when the service is reachable.                                                                                  |
| `release-zip`: a `codesign` or verification error                                                               | The tag and a draft release with no zip. | Fix the cause and retry the job. The draft is resumed; see "Recovering from a partial release" in [`buildkite-release-setup.md`](buildkite-release-setup.md).                                |
| `release-zip`: `notarization did not succeed …`                                                                 | The tag and a draft release with no zip. | Read Apple's log printed above the error. `Invalid` names the files and the reason. A timeout means Apple had not answered within `BOSS_NOTARY_TIMEOUT`: retry the job, which submits again. |

Because `preflight` runs on every release run that gets past the already-released skip, a certificate that has expired or a key that has been removed is reported by the next hourly run, including one that would have had nothing to release.

---

## Verifying a release

Download and extract `Boss-1.0.N.zip`, then:

```sh
codesign -dv --verbose=4 Boss.app                 # Authority=Developer ID Application: …, TeamIdentifier, flags=0x10000(runtime), Timestamp
codesign -d -r- Boss.app                          # the designated requirement
codesign --verify --deep --strict --verbose=2 Boss.app
xcrun stapler validate Boss.app
spctl --assess --type execute -vv Boss.app        # accepted, source=Notarized Developer ID
```

To show that two releases are the same app to macOS, compare their designated requirements. With the two zips extracted into `Boss-1.0.N/` and `Boss-1.0.M/`:

```sh
for v in 1.0.N 1.0.M; do
  (
    cd "Boss-$v" &&
      for f in Boss.app Boss.app/Contents/Resources/bin/*; do
        printf '%s  ' "$f"
        codesign -d -r- "$f" 2>/dev/null
      done
  ) >"requirements-$v.txt"
done
diff requirements-1.0.N.txt requirements-1.0.M.txt && echo "same designated requirements"
```

The same lines are in each release's build log, printed by the signer as `designated => …`, so two logs can be compared without downloading anything. The signer also refuses to produce a release whose requirement is not the stable form, so a published release cannot have a per-build one.

---

## The first signed release

Two things happen once, when an installation moves from an ad-hoc build to the first signed one. Neither repeats afterwards.

- **Install it by hand.** The in-app updater only installs a build whose team id equals the running build's. An ad-hoc build has none, so it refuses the first signed build (`Team ID mismatch: staged <TEAM>, running none`) and keeps the installed version. Download `Boss-1.0.N.zip` from the GitHub release, quit Boss, and replace the installed `Boss.app`. From the signed build onwards updates install themselves again.
- **Grant Developer Tools once more.** The signed app is a new identity to macOS. In System Settings → Privacy & Security → Developer Tools, remove the old Boss entry, add the new `Boss.app` and switch it on. Do the same for any other grant Boss had. These now persist across updates.

---

## Rotating the certificate

A Developer ID Application certificate is valid for five years. Releases signed before it expires keep working afterwards, because each signature carries a secure timestamp; an expired certificate only stops new signatures, and `preflight` then fails because the identity is no longer valid.

Replacing the certificate with another one **from the same team** changes nothing users can see: the designated requirement names the team, not the certificate, so privacy grants persist and the in-app updater's team check passes.

1. Create and install the new certificate as in "One-time setup", steps 1 and 2.
2. While both certificates are in the keychain their names are identical, and the signer refuses an ambiguous name. With a single release agent, set `BOSS_DEVELOPER_ID_APPLICATION` to the new certificate's SHA-1 hash (shown by `security find-identity -v -p codesigning`), or remove the old certificate first. With more than one agent, do not put a hash in the shared secret (it matches one agent's certificate only): remove the old certificate on each agent as it gets the new one and keep the name-based setting, or set the hash per agent through that agent's own environment.
3. Run `tools/boss/installer/sign-boss-app.sh preflight --notary` on the agent.
4. Cut a release and check it as in "Verifying a release". Its designated requirement must equal the previous release's.
5. Delete the old certificate and its private key from the agent's keychain. If `BOSS_DEVELOPER_ID_APPLICATION` was a hash, it can go back to the name.

Do not revoke the old certificate in the developer portal unless its private key may have leaked: Gatekeeper stops accepting software signed with a revoked Developer ID certificate. If a key has leaked, revoke it, rotate as above and publish a new release straight away.

**Changing team is different.** A certificate from another team changes the designated requirement, which resets every privacy grant and makes installed copies refuse the update, exactly like the first signed release. The signer refuses a certificate that is not from `BOSS_DEVELOPER_TEAM_ID` for that reason; changing that setting is the deliberate act.

**Notary credentials** rotate independently: replace the secret values (or re-run `notarytool store-credentials`) and run `preflight --notary`. They do not affect the signature.

---

## Tests

None of these needs a certificate, a keychain or the network; they run stand-ins for the Apple tools, so they prove the signer's and the step's own logic, not Apple's.

- `//tools/boss/installer:sign_boss_app_test` runs the real signer against stand-in `codesign`, `security`, `xcrun`, `spctl` and `ditto`: every refusal (identity not set, ad-hoc requested, no match, ambiguous, wrong certificate type, wrong team, key that hangs or fails, missing or rejected notary credentials), the signing order and options, the rejection of each kind of bad signature, that two builds with different contents get the same designated requirements, that a failed notarization writes no zip, and that no secret value reaches the output.
- `//tools/boss/installer:sign_boss_app_plan_test` runs `plan` against the real staged `Boss.app`, so a change to the bundle that the signer cannot handle fails in CI and not in a release.
- `//.buildkite/steps/tests:boss_release_signing_flow_test` runs the real release step against stand-ins: the identity is checked before `prepare`, the signed zip is the one uploaded, and any signer failure stops the step before upload and publish.

What only a real release can show — that Apple accepts the bundle for notarization with these entitlements, and what `spctl` says about it — is checked by the signer itself on every release, and a failure there fails the release.

## Related

- [`buildkite-release-setup.md`](buildkite-release-setup.md) — the release step as a whole, and recovering from a partial release
- [`buildkite-shake-secrets-setup.md`](buildkite-shake-secrets-setup.md) — how Buildkite secrets are provisioned for this step
- [`designs/automatic-boss-updates.md`](designs/automatic-boss-updates.md) — the in-app updater and its team check
- [`designs/installable-distribution-package-for-boss.md`](designs/installable-distribution-package-for-boss.md) — the `.pkg` design the hand-run driver implements
