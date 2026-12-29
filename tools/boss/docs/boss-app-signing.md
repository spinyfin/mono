# Boss.app code signing and notarization

Every published `Boss.app` is signed with a **Developer ID Application** certificate under the hardened runtime, notarized by Apple, and stapled. This document says why, how the release step does it, what the repo owner has to set up once, how to check a release, and how to rotate the certificate.

- Signer: [`tools/boss/installer/sign-boss-app.sh`](../installer/sign-boss-app.sh)
- Temporary keychain, certificate and identity checks, sourced by the signer: [`tools/boss/installer/signing-keychain.sh`](../installer/signing-keychain.sh)
- Entitlements: [`tools/boss/installer/entitlements/app.entitlements`](../installer/entitlements/app.entitlements)
- Apple Developer ID intermediates: [`tools/boss/installer/certs/DeveloperIDCA.cer`](../installer/certs/DeveloperIDCA.cer) (G1) and [`tools/boss/installer/certs/DeveloperIDG2CA.cer`](../installer/certs/DeveloperIDG2CA.cer) (G2)
- Release step: [`.buildkite/steps/boss-release.sh`](../../../.buildkite/steps/boss-release.sh) — see [`buildkite-release-setup.md`](buildkite-release-setup.md) for the rest of the release
- Settings loader shared by the steps that sign: [`.buildkite/steps/boss-signing-env.sh`](../../../.buildkite/steps/boss-signing-env.sh)
- On-demand check of the pool: [`.buildkite/steps/boss-signing-preflight.sh`](../../../.buildkite/steps/boss-signing-preflight.sh)
- Hand-run `.pkg` driver: [`tools/boss/installer/release.sh`](../installer/release.sh), which signs the app with the same signer

There is no ad-hoc mode, no "skip signing" switch and no identity auto-detection anywhere in this path. A release run that cannot sign or cannot notarize fails the release step with a message naming what is missing.

**Releases run on a pool of Macs.** The `boss-release` step runs on the `macos-arm64` Buildkite queue, and any Mac on that queue can pick a release up; more Macs join it over time. Nothing a release needs is therefore installed on a particular Mac. The signing identity (the certificate and its private key) is kept in the Buildkite secrets as a password-protected `.p12` and imported in each job into a keychain that exists only for that job. Setting up signing, checking it and rotating it are all done in the Buildkite secrets, never machine by machine.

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

1. It imports the identity from the `.p12` when one is given (see "Where the identity comes from" below) and resolves `BOSS_DEVELOPER_ID_APPLICATION` to exactly one valid identity in it. It refuses an identity that is missing, ambiguous, not a Developer ID Application certificate, or not from `BOSS_DEVELOPER_TEAM_ID`. From here on it signs by the certificate's SHA-1 hash.
2. It finds every Mach-O file in the bundle by its content, not from a list of names, so a newly bundled tool cannot be left unsigned. Each one other than the app's main executable is signed deepest first with `codesign --force --options runtime --timestamp --identifier dev.spinyfin.bossmacapp.<file name>` and no entitlements, except `Contents/Resources/bin/*-agent-acp`, which receives `adapter.entitlements` for Bun/JavaScriptCore JIT, and `Contents/Resources/bin/codex-cli` plus `Contents/Resources/bin/codex-code-mode-host`, which receive `codex-cli.entitlements` (`allow-jit` and `allow-unsigned-executable-memory`) because the host embeds V8. A Mach-O inside a nested code bundle (`.framework`, `.xpc`, …) stops the run: Boss ships none today, and one must be signed as a bundle rather than skipped.
3. It signs the bundle, which signs the main executable and seals the signatures made in step 2, with the same options plus `--entitlements app.entitlements`.
4. It reads every signature back and requires: not ad-hoc, hardened runtime, a Developer ID Application authority, a secure timestamp, the expected team, the expected identifier, and a designated requirement of the form shown above (a `cdhash` requirement is an error). It prints each `designated => …` line into the release log. Then `codesign --verify --deep --strict` must accept the bundle.

`notarize` then:

1. zips the app and submits it with `xcrun notarytool submit --wait`. Anything other than `Accepted` is a failure; Apple's log for the submission is printed and no zip is written.
2. staples the ticket to the app with `xcrun stapler staple`.
3. builds the zip that ships, extracts it again the way the in-app updater does (`ditto -x -k`), and checks that extracted copy with `codesign --verify --deep --strict`, `xcrun stapler validate`, and `spctl --assess --type execute`, which must report `source=Notarized Developer ID`. A host with Gatekeeper assessment switched off accepts anything, so an acceptance without that source is treated as a failure.
4. only then moves the zip to `<out.zip>`. A caller can never pick up a zip that failed a check.

Both zips are written without extended attributes (`ditto -c -k --norsrc --noextattr --noqtn --keepParent`). macOS tags the files a build agent writes with `com.apple.provenance`, and `ditto` would otherwise store each tag as an AppleDouble `._` entry, which a plain `unzip` turns into a stray file inside the signed bundle. Nothing in the signature needs extended attributes: the Mach-O signatures are embedded, and the bundle's seal and the stapled ticket are ordinary files under `Contents/`.

### Where the identity comes from

When `BOSS_DEVELOPER_ID_P12_BASE64` and `BOSS_DEVELOPER_ID_P12_PASSWORD` are set, which is always the case in the release pipeline, every run of the signer that needs the identity (`preflight`, `sign`, `release-zip`) does this:

1. Makes a private scratch directory (`mktemp -d`, mode `0700`) and, in it, a new keychain with a random 192-bit password that exists only in the signer's memory. The keychain is unlocked and its lock-on-sleep and lock-after-timeout settings are switched off, so a long wait for Apple's notary service cannot lock the key away.
2. Decodes the `.p12` into that directory with mode `0600`, imports it with `security import … -T /usr/bin/codesign`, and deletes the decoded file straight away. `-T` limits the private key to `codesign`.
3. Runs `security set-key-partition-list -S apple-tool:,apple:,codesign:` on that keychain. Without it the first signature would stop on a dialog asking whether `codesign` may use the key, and nobody is there to answer one.
4. Reads the imported certificate's issuer from that keychain, picks the matching checked-in Apple Developer ID intermediate certificate (`DeveloperIDG2CA.cer` for `OU=G2`, or `DeveloperIDCA.cer` for `OU=Apple Certification Authority`), verifies its SHA-256 fingerprint against Apple's published certificate from <https://www.apple.com/certificateauthority/>, and adds it to the temporary keychain with `security add-certificates` (unless the `.p12` already bundled it) without altering trust settings. macOS ships `Apple Root CA` and the G1 Developer ID intermediate in `SystemRootCertificates.keychain`, not G2, and `SecTrust` disables AIA network fetching for the code-signing policy; supplying the verified intermediate in the temporary keychain lets any Mac build the chain to `Apple Root CA` even when Keychain Access exported only the leaf certificate and private key.
5. Puts the keychain first on the agent user's keychain search list (and checks that `security list-keychains -d user` actually records it), because `SecTrust` and `codesign` only find identities and intermediate certificates in keychains on that list, and resolves `BOSS_DEVELOPER_ID_APPLICATION` **in that keychain alone**. A certificate of the same name that happens to be installed on the Mac is never used. In `preflight` (and `sign-tool`), the trial signature also verifies that `codesign` embedded `Authority=Developer ID Certification Authority` in the signature's authority chain. When no valid identity matches, the signer compares all code-signing identities (`security find-identity -p codesigning`) with the valid ones (`-v`) and evaluates the matching certificate so expired, not-yet-valid, revoked, missing-issuer, untrusted-chain, Extended Key Usage and unpaired-certificate causes are reported separately without printing secrets.
6. On exit — success, failure, or the job being cancelled (`SIGHUP`, `SIGINT`, `SIGTERM`) — takes the keychain off the search list again, deletes it, and removes the scratch directory.

Nothing is left on the Mac. A run that is killed outright (`SIGKILL`, power loss) cannot clean up: the keychain file stays in the temp directory, locked behind a password nobody has, and its entry stays on the search list. The next run of the signer on that Mac removes any such entry whose file is gone, and `security list-keychains -d user` shows what is on the list.

The `.p12`, its password and the keychain password are never written to the build log: the output of every command that is given one is discarded, and the one error message that is shown (from `security import`) is shown only if it contains neither password. The two passwords are passed to `security` as arguments, because that is the only way `security import` and `security unlock-keychain` take them without a terminal, so they are visible in the process list of that Mac for the fraction of a second each command runs. The Macs in the pool are single-purpose build machines; treat a login on one of them as access to what its jobs can read.

The release step and the pool check share the Buildkite concurrency group `mono-boss-release`, so two jobs never edit the search list of one Mac at the same moment.

For a run by hand on a Mac that already has the identity installed, leave the two `.p12` settings unset. The signer then looks the identity up in that user's keychains, or in `BOSS_CODESIGN_KEYCHAIN` when that is set. The pipeline never does this.

## Entitlements

The app is signed with an empty entitlements list. Bundled Bun ACP adapters get `com.apple.security.cs.allow-jit` from `adapter.entitlements`. Bundled `codex-cli` and `codex-code-mode-host` get `allow-jit` and `allow-unsigned-executable-memory` from `codex-cli.entitlements` (the host embeds V8 with JIT enabled by default). Other bundled tools get none. Boss runs under the hardened runtime without the App Sandbox:

- **Child processes, pseudo-terminals, network.** Starting the engine, tmux, agents and build tools, opening ptys for the embedded terminals, and making network connections are not restricted by the hardened runtime. They need entitlements only inside the App Sandbox.
- **Library validation.** Every Mach-O in the bundle links system libraries only; GhosttyKit is linked statically. No code signed by anyone else is loaded, so `com.apple.security.cs.disable-library-validation` is not needed.
- **Generated code.** The standalone ACP adapters embed Bun/JavaScriptCore, so their hardened runtime signatures permit JIT compilation. The Codex CLI and code-mode host generate executable memory (V8); the adapter test re-signs private copies with `codex-cli.entitlements` and launches the host without a production login. The adapter test also re-signs the Bun adapters with `adapter.entitlements` and checks ACP initialization without production credentials. The app and other tools do not generate executable code at run time. The terminal renderer compiles Metal shaders through the system, and Ghostty's own notarized releases carry neither `com.apple.security.cs.allow-jit` nor `com.apple.security.cs.allow-unsigned-executable-memory`.
- **Keychain.** `keychain-access-groups` is a restricted entitlement: macOS refuses to start a program that claims it unless an embedded provisioning profile authorises it. Boss ships no profile, so the entitlement is not claimed. The app and the engine check for it at run time and, finding none, keep secrets in the same `0600` file store every release so far has used. Moving to the data-protection keychain needs a provisioning profile and a team-prefixed access group; it is a separate change.
- **Camera, microphone, Apple Events and similar.** A program run from a Boss terminal that asks for one of these is asking on Boss's behalf. Boss's `Info.plist` has no usage descriptions, so macOS already refuses such requests, signed or not. Allowing one means adding the usage description and the matching `com.apple.security.*` entitlement together.

Two consequences of the hardened runtime worth knowing: a debugger cannot attach to a released binary (there is no `get-task-allow`), and released binaries ignore `DYLD_*` environment variables. Use a local `bazel build` for either.

Add an entitlement only together with the code that needs it, and record the reason here and in the entitlements file.

---

## Settings

The signer reads its configuration from the environment. `boss-release.sh` fills each name from the step's environment first and from the Buildkite secrets store (`buildkite-agent secret get <NAME>`) second, the same way it reads the `BOSS_SHAKE_*` secrets, and passes a setting with no value on as unset. None of the values is echoed, and none is exported to `bazel build` or the `release` tool: only the signer receives them.

| Name                                  | In the pipeline             | Meaning                                                                                                                                           |
| ------------------------------------- | --------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------- |
| `BOSS_DEVELOPER_ID_APPLICATION`       | required                    | The signing identity: the certificate's full name, `Developer ID Application: <name> (<TEAM>)`, or its 40-character SHA-1 hash.                   |
| `BOSS_DEVELOPER_TEAM_ID`              | required                    | The 10-character Apple team id the identity must belong to. It is the part of the designated requirement that must never change by accident.      |
| `BOSS_DEVELOPER_ID_P12_BASE64`        | required                    | The identity itself: the exported, password-protected `.p12` (certificate and private key), base64-encoded. Line breaks in the value are ignored. |
| `BOSS_DEVELOPER_ID_P12_PASSWORD`      | required                    | The password the `.p12` was exported with.                                                                                                        |
| `APP_STORE_CONNECT_KEY_ID`            | required                    | App Store Connect API key id, for notarization.                                                                                                   |
| `APP_STORE_CONNECT_ISSUER_ID`         | required                    | The issuer id of that key.                                                                                                                        |
| `APP_STORE_CONNECT_PRIVATE_KEY`       | required                    | The text of the key's `.p8` file. Multi-line, or with literal `\n` in place of newlines.                                                          |
| `BOSS_NOTARY_TIMEOUT`                 | optional (default `30m`)    | How long `notarytool` waits for Apple's verdict. The release step itself is capped at 90 minutes.                                                 |
| `BOSS_CODESIGN_PROBE_TIMEOUT_SECONDS` | optional (default `60`)     | How long `preflight` waits for its trial signature before deciding `codesign` is stuck on a keychain prompt.                                      |
| `BOSS_CODESIGN_KEYCHAIN`              | **refused**; hand runs only | Path of a keychain file on this Mac that already holds the identity. Cannot be combined with the `.p12` settings.                                 |
| `BOSS_CODESIGN_KEYCHAIN_PASSWORD`     | **refused**; hand runs only | Unlocks `BOSS_CODESIGN_KEYCHAIN` before signing.                                                                                                  |
| `AC_KEYCHAIN_PROFILE`                 | **refused**; hand runs only | Name of a `notarytool store-credentials` profile in this user's keychain, as an alternative to the three `APP_STORE_CONNECT_*` settings.          |

The last three name something installed on one Mac. The signer still accepts them when it is run by hand, but the pipeline steps stop with an error if any of them is set, in the environment or in the secrets: a release that honoured one would pass on the Mac that has that keychain and fail on the next. The pipeline steps also stop, before the signer is even started, when either `.p12` secret is missing, rather than letting the signer look for a certificate installed on whichever Mac the job landed on.

The two timeouts are read from the environment only; the release step does not look them up in the secrets store.

The team id is not a secret (it is readable from any signed copy of the app), but it is configuration that belongs to the repo owner, so it is supplied alongside the identity rather than written into the repository.

---

## One-time setup

All of this is done once by the repo owner, from any Mac, and ends up in the Buildkite secrets. Nothing is installed on, or done to, the Macs in the release pool, and a Mac added to the `macos-arm64` queue later needs nothing.

**Status when this was written (November 2026):** no Developer ID Application certificate was found for the repo owner's Apple Developer team. The team's existing signing set-up is for an iOS app distributed through App Store Connect, with certificates Apple manages in the cloud; those are Apple Distribution / Apple Development certificates and cannot sign an app distributed outside the App Store. A Developer ID Application certificate therefore has to be created once. It can come from the same team, and should, so there is one team id to keep stable.

### What the Flunge pipeline was found to use

The team's existing signing set-up belongs to `brianduff/flunge` (a private repository), inspected at commit `ec8dfe5743f4` of its default branch. The files that matter are `docs/references/buildkite-ios-signing-runbook.md`, `.buildkite/release-ios-testflight.pipeline.yml` and `.buildkite/scripts/release_ios_testflight.sh`. They show an iOS app archived by `xcodebuild` with `-allowProvisioningUpdates` (Xcode cloud signing), authenticated with the `APP_STORE_CONNECT_*` Buildkite secrets, on hosts that hold an "Apple Distribution" identity. There is no Developer ID Application certificate or Mac-app notarization anywhere in it, so nothing there can be reused to sign Boss. The Apple team is the one Boss should use; its team id is deliberately not written in this repository and is supplied as `BOSS_DEVELOPER_TEAM_ID`. Only the non-secret files were read; no secret value was accessed.

### 1. Create the Developer ID Application certificate, once, on any Mac

Only the team's **Account Holder** can create Developer ID certificates. Use any Mac you are logged in to; your own is fine. It does not have to be a release Mac.

- **With Xcode**, signed in as the Account Holder: **Xcode → Settings → Accounts → the team → Manage Certificates… → + → Developer ID Application**. This creates the key and the certificate in your login keychain in one step.
- **Or with Keychain Access:**
  1. **Keychain Access → Certificate Assistant → Request a Certificate From a Certificate Authority…**, fill in an email address and a name, and choose **Saved to disk**. This creates the key pair in your login keychain and writes a `.certSigningRequest` file, which holds no secret.
  2. As the Account Holder, go to **developer.apple.com → Account → Certificates, IDs & Profiles → Certificates → +**, choose **Developer ID Application** (under Software), keep the default **G2 Sub-CA** profile type, upload the request file and download the `.cer`.
  3. Open the `.cer` so it joins its key in your login keychain.

Then check:

```sh
security find-identity -v -p codesigning
```

It must list one `"Developer ID Application: <name> (<TEAM>)"` line. That quoted name is the value of `BOSS_DEVELOPER_ID_APPLICATION`, and the ten characters in the brackets are `BOSS_DEVELOPER_TEAM_ID`. If the certificate is in the keychain but not listed as valid, install Apple's **Developer ID - G2** intermediate certificate from <https://www.apple.com/certificateauthority/>.

Do not use the **Developer ID Installer** certificate here (it signs `.pkg` files; only the hand-run `release.sh` needs one), and do not use an Apple Distribution or Apple Development certificate: the signer refuses all three.

### 2. Export the identity as a password-protected `.p12`

Pick a long random password for the export; it is only ever typed here and pasted into one Buildkite secret.

- **Keychain Access:** in the **login** keychain, category **My Certificates**, select the `Developer ID Application: …` entry (it must show its private key underneath when expanded), then **File → Export Items…**, file format **Personal Information Exchange (.p12)**, and enter the export password when asked.
- **Or from a terminal** (it asks for the export password, and macOS asks to allow the export). This exports every identity in that keychain, not just this one. The signer picks the right one by name, but the others' private keys would travel with it, so prefer Keychain Access unless the Developer ID Application identity is the only identity there:

  ```sh
  security export -k ~/Library/Keychains/login.keychain-db -t identities -f pkcs12 -o ~/boss-developer-id.p12
  ```

The `.p12` holds the private key. Keep it in your home directory only for the next step, and do not put it in a repository, a shared folder or a chat.

### 3. Store the identity as two Buildkite secrets

The secret names must be exactly these. Find the cluster id with `bk cluster list`; the secrets must be readable by the `mono` pipeline, scoped the same way as the `BOSS_SHAKE_*` secrets in [`buildkite-shake-secrets-setup.md`](buildkite-shake-secrets-setup.md).

```sh
# The identity: the .p12, base64-encoded on one line.
bk secret create --cluster-id <cluster-id> --key BOSS_DEVELOPER_ID_P12_BASE64 \
  --value "$(base64 -i ~/boss-developer-id.p12 | tr -d '\n')"

# Its password: leave --value off and bk asks for it without echoing it.
bk secret create --cluster-id <cluster-id> --key BOSS_DEVELOPER_ID_P12_PASSWORD
```

Or in the Buildkite UI: **Organization Settings → Secrets → New Secret**, once for each name. For `BOSS_DEVELOPER_ID_P12_BASE64`, copy the value with `base64 -i ~/boss-developer-id.p12 | pbcopy` and paste it; clear the clipboard afterwards.

Then delete the export:

```sh
rm ~/boss-developer-id.p12
```

The identity stays in your login keychain, which is what you would export from again if the secret were ever lost. If you would rather the key lived only in Buildkite, delete the identity from your keychain as well; a lost secret then means creating a new certificate, which is harmless (see "Rotating the certificate").

### 4. Store the identity's name, the team id and the notary credentials

Five more Buildkite secrets, created the same way:

| Secret                          | Value                                                                            |
| ------------------------------- | -------------------------------------------------------------------------------- |
| `BOSS_DEVELOPER_ID_APPLICATION` | The certificate's name from step 1, `Developer ID Application: <name> (<TEAM>)`. |
| `BOSS_DEVELOPER_TEAM_ID`        | The ten-character team id.                                                       |
| `APP_STORE_CONNECT_KEY_ID`      | App Store Connect API key id.                                                    |
| `APP_STORE_CONNECT_ISSUER_ID`   | The issuer id shown above the key list.                                          |
| `APP_STORE_CONNECT_PRIVATE_KEY` | The whole text of the key's `.p8` file, including the `BEGIN` and `END` lines.   |

```sh
bk secret create --cluster-id <cluster-id> --key BOSS_DEVELOPER_ID_APPLICATION --value "Developer ID Application: <name> (<TEAM>)"
bk secret create --cluster-id <cluster-id> --key BOSS_DEVELOPER_TEAM_ID --value "<TEAM>"
bk secret create --cluster-id <cluster-id> --key APP_STORE_CONNECT_KEY_ID --value "<key id>"
bk secret create --cluster-id <cluster-id> --key APP_STORE_CONNECT_ISSUER_ID --value "<issuer id>"
bk secret create --cluster-id <cluster-id> --key APP_STORE_CONNECT_PRIVATE_KEY --value "$(cat ~/AuthKey_<key id>.p8)"
```

The three `APP_STORE_CONNECT_*` names are the ones the team's iOS pipeline already uses for its App Store Connect key. If those secrets are already visible to the `mono` pipeline nothing new has to be created, provided the key's role allows notarization (Apple documents the Developer role or higher). Otherwise create a team key at **App Store Connect → Users and Access → Integrations → App Store Connect API**.

Use the certificate's name, not its SHA-1 hash, for `BOSS_DEVELOPER_ID_APPLICATION`: the name stays the same when the certificate is replaced.

Do not create `BOSS_CODESIGN_KEYCHAIN`, `BOSS_CODESIGN_KEYCHAIN_PASSWORD` or `AC_KEYCHAIN_PROFILE` as secrets. The pipeline refuses to run with them (see "Settings").

### 5. Check it from the pool

Start a build that runs only the signing check. It is picked up by whichever Mac in the pool is free, exactly as a release is:

```sh
bk build create -p mono -b main -e BOSS_SIGNING_PREFLIGHT=1 -m "Boss signing check"
```

Or in the Buildkite UI: **New Build** on the `mono` pipeline, branch `main`, and `BOSS_SIGNING_PREFLIGHT=1` under **Environment Variables**. A build that carries this variable runs the `:lock: boss-signing-preflight` step and **skips the release step**, so it cannot tag or publish anything; it runs the pipeline's ordinary build-and-test steps as well, which can be cancelled once the check has finished.

A working set-up prints, in that step's log:

```
[boss-signing-preflight] agent: <which Mac ran it> (Darwin arm64)
[sign-boss-app] supplied Apple's Developer ID - G2 intermediate certificate in the temporary keychain
[sign-boss-app] imported the signing identity into a temporary keychain for this run
[sign-boss-app] signing identity ok: Developer ID Application, team <TEAM>, certificate SHA-1 <hash>
[sign-boss-app] notary credentials ok (api-key)
[boss-signing-preflight] ok: this Mac can sign and notarize a Boss release from the Buildkite secrets alone
```

The check imports the identity from the secrets, supplies the verified Apple Developer ID intermediate that issued it in the same temporary keychain, resolves the identity, makes one throwaway signature on a scratch file to prove the key and full authority chain can be used unattended, asks Apple's notary service for the submission history to prove the credentials, and removes the temporary keychain again. It leaves nothing behind on the Mac.

Because the job uses nothing installed on the Mac beyond macOS's built-in `Apple Root CA`, one green run speaks for the pool — even on a fresh Mac that has never opened Xcode or installed Apple's **Developer ID - G2** intermediate in its login keychain. If Apple later introduces a new Developer ID Sub-CA generation not yet checked into `tools/boss/installer/certs/`, `preflight` fails before anything is tagged and names the unrecognized issuer DN so its published `.cer` and SHA-256 fingerprint can be added to the repository.

The same check can be run by hand on any Mac from a checkout of this repository, with the seven settings exported in that shell:

```sh
tools/boss/installer/sign-boss-app.sh preflight --notary
```

---

## What a release run does

In `boss-release.sh`, in order:

1. The cheap "already released" skip and `ci-env.sh`, as before.
2. Load the shake secrets and the signing settings. The step stops here if either `.p12` secret is missing or a setting that names something installed on one Mac is present.
3. **`sign-boss-app.sh preflight --notary`**, which imports the identity, proves it and the notary credentials, and removes the imported identity again. This is before `release prepare` on purpose: `prepare` pushes the tag and creates the draft release, so a run that could not sign would otherwise strand a tag and a draft every time.
4. `release prepare`. No tag means nothing to release, and the step ends.
5. `bazel build` of `//tools/boss/app-macos:Boss`, and the stamped-version check of the zip it produced.
6. **`sign-boss-app.sh release-zip <built zip> <signed zip>`**, which imports the identity again for the length of that command.
7. The stamped-version check again, on the signed zip, which also runs the signed `boss` and `bossctl`.
8. `release upload` of the **signed** zip, then `release publish`. The zip Bazel built is never uploaded.

### When it fails

| Where                                                                                                           | What is left behind                      | What to do                                                                                                                                                                                                                                                                                                                                                                                                                                        |
| --------------------------------------------------------------------------------------------------------------- | ---------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Loading the settings: `missing Buildkite secrets: BOSS_DEVELOPER_ID_P12_…`                                      | Nothing: no tag, no draft, no build.     | Store the secret named in the message ("One-time setup", step 3) and check it is readable by the `mono` pipeline.                                                                                                                                                                                                                                                                                                                                 |
| Loading the settings: `these settings are set, and each names something installed on a single Mac: …`           | Nothing.                                 | Delete the named secrets or pipeline environment variables. They are for runs by hand.                                                                                                                                                                                                                                                                                                                                                            |
| `preflight`: `No usable Developer ID Application signing identity: …`                                           | Nothing.                                 | The message names the specific cause: a setting not set, a value that is not base64, a `.p12` that cannot be imported or a wrong password, a `.p12` without a paired private key, no matching certificate in it, wrong certificate type or Extended Key Usage, wrong team, an expired certificate (`the certificate has expired`), or a revoked certificate (`the certificate has been revoked`). Fix or rotate the secret.                       |
| `preflight`: `… its issuer (…) is missing: macOS cannot build the certificate chain …`                          | Nothing.                                 | For a pipeline `.p12` run, the certificate was issued by an intermediate CA not among the checked-in Apple Developer ID intermediates in `tools/boss/installer/certs/` (for example a new Apple Sub-CA generation): check in Apple's published `.cer` and pin its SHA-256 fingerprint in `sign-boss-app.sh`. For a hand run without `.p12`, install the named Apple Developer ID intermediate from <https://www.apple.com/certificateauthority/>. |
| `preflight`: `No usable notary credentials …` or `Apple's notary service rejected the configured credentials …` | Nothing.                                 | Fix the notary secrets. A failure to reach Apple reads the same way; re-run when the service is reachable.                                                                                                                                                                                                                                                                                                                                        |
| `release-zip`: a `codesign` or verification error                                                               | The tag and a draft release with no zip. | Fix the cause and retry the job. The draft is resumed; see "Recovering from a partial release" in [`buildkite-release-setup.md`](buildkite-release-setup.md).                                                                                                                                                                                                                                                                                     |
| `release-zip`: `notarization did not succeed …`                                                                 | The tag and a draft release with no zip. | Read Apple's log printed above the error. `Invalid` names the files and the reason. A timeout means Apple had not answered within `BOSS_NOTARY_TIMEOUT`: retry the job, which submits again.                                                                                                                                                                                                                                                      |

In every row the imported identity has already been removed from the Mac by the time the job ends.

Because `preflight` runs on every release run that gets past the already-released skip, a certificate that has expired or a secret that has been removed is reported by the next hourly run, including one that would have had nothing to release.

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

1. Create the new certificate and export it as in "One-time setup", steps 1 and 2. While the old and the new certificate are both in your keychain their names are identical, so export from Keychain Access, selecting the new one by its expiry date.
2. Replace the two identity secrets, `BOSS_DEVELOPER_ID_P12_BASE64` and `BOSS_DEVELOPER_ID_P12_PASSWORD`, with the new export and its password, and delete the export file. In the Buildkite UI, edit each secret's value; or with `bk`, find each secret's id with `bk secret list --cluster-id <cluster-id>` and run `bk secret update --cluster-id <cluster-id> --secret-id <id>`. `BOSS_DEVELOPER_ID_APPLICATION` does not change if it holds the certificate's name.
3. Run the pool check: `bk build create -p mono -b main -e BOSS_SIGNING_PREFLIGHT=1`.
4. Cut a release and check it as in "Verifying a release". Its designated requirement must equal the previous release's.

There is nothing to do on any Mac in the pool: none of them holds the old certificate, and each job imports whatever the secrets hold at that moment. Replace both secrets close together, because a release that starts between the two changes fails its identity check (harmlessly, before anything is tagged) with a wrong-password message.

Do not revoke the old certificate in the developer portal unless its private key may have leaked: Gatekeeper stops accepting software signed with a revoked Developer ID certificate. If a key has leaked, revoke it, rotate as above and publish a new release straight away.

**Changing team is different.** A certificate from another team changes the designated requirement, which resets every privacy grant and makes installed copies refuse the update, exactly like the first signed release. The signer refuses a certificate that is not from `BOSS_DEVELOPER_TEAM_ID` for that reason; changing that setting is the deliberate act.

**Notary credentials** rotate independently: replace the three `APP_STORE_CONNECT_*` secret values and run the pool check. They do not affect the signature.

**The export password** can be changed on its own by exporting the same identity again with a new password and replacing both identity secrets.

---

## Tests

None of these needs a certificate, a keychain or the network; they run stand-ins for the Apple tools, so they prove the signer's and the step's own logic, not Apple's.

- `//tools/boss/installer:sign_boss_app_test` runs the real signer against stand-in `codesign`, `security`, `openssl`, `xcrun`, `spctl` and `ditto`, and checks the checked-in `DeveloperIDCA.cer` (G1) and `DeveloperIDG2CA.cer` (G2) DER certificates: every refusal (identity not set, ad-hoc requested, no match, ambiguous, wrong certificate type, wrong team, key that hangs or fails, missing intermediate authority on the trial signature, missing or rejected notary credentials), the signing order and options, the rejection of each kind of bad signature, that two builds with different contents get the same designated requirements, that a failed notarization writes no zip, and that no secret value reaches the output. For the imported identity it starts from a machine with **no identity and no Developer ID intermediate installed** and a stand-in `security`/`codesign` pair that requires the matching intermediate on the search list: the signer picks G1 or G2 from the certificate's issuer, verifies the checked-in `.cer` by SHA-256 fingerprint, adds it to the temporary keychain (or skips adding when the `.p12` already bundled it), and signs; a tampered or missing checked-in `.cer`, a silent `list-keychains` no-op, or a `.p12` that is missing its password, not base64, not a `.p12`, protected by another password, without its private key, or holding a different certificate fails before anything is signed; expired, not-yet-valid, revoked, missing-issuer, untrusted-anchor, Extended Key Usage and unpaired-certificate failures each report their distinct cause; and after every run in the whole test — success, failure at any stage, or a cancelled job — no keychain, no search-list entry and no decoded `.p12` is left, and neither password nor the `.p12` appears in the output.
- `//tools/boss/installer:sign_boss_app_plan_test` runs `plan` against the real staged `Boss.app`, so a change to the bundle that the signer cannot handle fails in CI and not in a release.
- `//.buildkite/steps/tests:boss_release_signing_flow_test` runs the real release step against stand-ins: the identity is checked before `prepare`, the signed zip is the one uploaded, and any signer failure stops the step before upload and publish. It also shows that the two `.p12` secrets reach the signer and nothing else, that the step stops before `prepare` when either is missing or cannot be imported, that a setting naming something installed on one Mac is refused, and that the pool check runs the identity check and nothing else.

What only a real release can show — that Apple accepts the bundle for notarization with these entitlements, and what `spctl` says about it — is checked by the signer itself on every release, and a failure there fails the release.

## Related

- [`buildkite-release-setup.md`](buildkite-release-setup.md) — the release step as a whole, and recovering from a partial release
- [`buildkite-shake-secrets-setup.md`](buildkite-shake-secrets-setup.md) — how Buildkite secrets are provisioned for this step
- [`designs/automatic-boss-updates.md`](designs/automatic-boss-updates.md) — the in-app updater and its team check
- [`designs/installable-distribution-package-for-boss.md`](designs/installable-distribution-package-for-boss.md) — the `.pkg` design the hand-run driver implements
