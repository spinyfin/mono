# Antigravity worker authentication

Boss gives each agy run a private `process-home/` and a mode-0600
`.gemini/antigravity-cli/antigravity-oauth-token`. Every worker invocation,
including model probes and quota queries, sets
`AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1`. The CLI refreshes, saves and removes
only its own token file. The login-keychain bridge remains available for
host tools; agy no longer uses it for worker authentication.

Both Antigravity driver slugs — `agy` (Gemini quota group) and `agy-3p`
(Claude/GPT quota group) — share this exact authentication path: the same
`agy` binary, host login account, credential owner lock, per-run private
token lifecycle, and `credential-files-{provisioned,after-probe,teardown}.json`
control-directory inventories. Separate quota groups do not imply separate
logins: a missing, expired, or revoked host Antigravity credential fails
admission and `/usage` quota probes for both `agy` and `agy-3p`.

## Credential ownership

A short-lived credential owner runs when a new home needs a seed. Its
cross-process lock and private home live under
`/tmp/boss-agy-credential-owner-<uid>-<sha256-of-canonical-keychain-path>`.
The name is independent of run ids, engine instances and homes-root
overrides, and remains stable when the keychain file is atomically replaced.
The directory is mode 0700 and is not a worker-retention candidate.

While holding the lock, the owner reads the host keychain item first. When
that item has a valid refresh token whose expiry is more than ten minutes
away, it publishes the seed and skips the vendor. Otherwise it runs the
pinned vendor's `agy models` with file-only mode unset and its own private
HOME bridged to the host keychain. A lock-holding supervisor starts the
vendor in its own session and watches a lifetime pipe from the helper. If
the helper is killed, the supervisor kills and reaps the vendor group,
including a `/usr/bin/security` grandchild, before it exits and drops the
lock. Helper timeout or vendor failure take the same path. This is the
only Boss-managed agy process allowed to refresh and save the shared item.
After a vendor run exits successfully, the owner reads the item with
`security find-generic-password` (read only), decodes the vendor's
go-keyring envelope and atomically publishes a private seed. A leftover
owner fallback is used only when that keychain read fails, and is removed
when the keychain item is healthy. An existing run keeps its own refreshed
credential on reprovision. Worker execution and hourly refreshes do not
hold the owner lock. Lock wait covers a holder's worst-case keychain
read, vendor run and publish, so a queued admission can still take the
seed after a slow refresh.

The engine never receives credential bytes. A Python subprocess holds them
only while transferring the seed; its stdout and errors never contain
credentials, and vendor owner output is discarded. The engine invokes the
helper by path and receives an exit status (a fixed stage code on failure)
and checks file metadata. Seed files are mode 0600, temporary
seed files are removed on ordinary failure, and symlinks/shared hard links
at private credential paths are refused. No keychain ACL or password is
changed. Unlike the previous filesystem-only bridge, provisioning now
intentionally reads one credential through the existing Apple accessor.

Per-run storage was chosen over a continuously running refresher because
agy already implements file-only refresh and persistence. The owner is
needed only at admission, and no daemon or token IPC service is required.
The design reuses the driver's bounded subprocess runner, environment
composition, private-path validation and existing token teardown.

## Vendor contract and deployment

The minimum qualified version is 1.5.23. The override is present in that
release, and the installed 1.5.25 binary was inspected: `forceFileFromEnv`
accepts `1` or `true`; `LoadStoredToken`, `SaveToken` and `RemoveToken` branch
to the file store when it is set, bypassing keyring healing and cleanup.
The vendor issue [antigravity-cli#2030](https://github.com/google-antigravity/antigravity-cli/issues/2030)
also records this override. Binary identity remains pinned and verified by
the existing signature/version admission checks. `authenticated via keyring`
is the vendor's authentication method label even with file storage, so that
label alone does not identify its persistence backend.

Newly provisioned workers use this design immediately. **Workers already
running the old environment must be stopped and relaunched to eliminate
all Boss worker writes to the shared item.** External interactive agy
sessions are outside the ownership protocol. This does not recover an
already-deleted credential or manufacture a refresh token; if neither the
host item nor the owner's fallback exists, admission still fails. There is
no launch retry, login-picker response or reclassification of that failure.

## Admission and evidence

Provisioning requires a successful authenticated `agy models` probe after
seeding. The pane independently logs `ChainedAuth: authenticated via` before
its brief is delivered. Missing credentials, a failed probe or a login
picker remains a launch failure. Private token metadata is checked again
before spawning the pane.

The run's `control/` directory retains logs and
`credential-files-{provisioned,after-probe,teardown}.json` until the existing
retention sweep expires it. Inventories contain paths, sizes, modification
times, file types and metadata errors only, never token contents. Teardown
removes private tokens after recording metadata. The owner's fallback is
retained separately for subsequent admissions.

Hermetic Bazel tests launch sixteen simultaneous owner helpers against a
fake vendor that deletes the shared item if writers overlap. They then
simulate sixteen simultaneous worker refreshes, including delete-before-save
behavior, while retaining the host-tool bridge. The shared item survives,
private files diverge, and reprovision preserves each worker's refreshed
copy. Tests also cover failed owner admission, keyring decoding, private
permissions and alias rejection. These tests exercise the actual helper
protocol with synthetic credentials; they do not exercise Google's OAuth
service or the live login keychain.
