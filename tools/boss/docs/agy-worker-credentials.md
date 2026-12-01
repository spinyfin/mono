# Antigravity worker authentication

Boss gives each agy run a private `process-home/`. It does not copy OAuth
tokens from `.gemini` or `.config`. `HostToolPaths` links
`Library/Keychains/login.keychain-db` to the host login keychain; the vendor
CLI alone accesses the keychain item. Settings, hooks, caches and any vendor
fallback token files remain private to each run.

The [credential concurrency study](investigations/scoped-home-credential-delegation.md)
observed concurrent vendor refresh/save failures temporarily removing the
shared keychain item. Existing processes kept working with tokens in memory;
new private homes could not authenticate until another save restored the
item. A vendor fallback file in one home is not available in another. This
is a plausible explanation for one signed-out worker among healthy sessions,
not a confirmed diagnosis of a particular launch.

There is no credential snapshot to read partially, copy incompletely, or
expire between copying and use. A keychain file replaced atomically at the
same host path remains reachable through the symlink. Remaining failure
paths include a missing, empty, unreadable or incorrectly linked store;
an absent keychain item during concurrent refresh; a locked keychain or
rejected access; and token expiry, revocation or refresh/network failure.
Filesystem metadata cannot establish that an item exists or is valid.

Provisioning validates the bridge and requires both a successful `agy models`
exit and its authentication log marker. The pane must independently log
`ChainedAuth: authenticated via` before the launcher can deliver the brief.
This closes the admission gap between probe and pane: settings and hooks
loading successfully do not prove sign-in. Missing authentication, a failed
probe, or a login picker produces `agy credentials missing or invalid in
worker home: <reason>`. The launcher never answers the picker or retries
authentication. These checks fail closed; they do not repair the vendor's
shared-keychain refresh race or guarantee continued access after admission.

The run's `control/` directory survives ordinary teardown, including launch
failure, until the existing home-retention sweep expires it. It contains
`agy.log`, the separate `agy-models-probe.log`, launcher delivery diagnostics,
and `credential-files-{provisioned,after-probe,teardown}.json` for the phases
reached. Inventories contain paths, sizes, modification times, file types and
metadata errors only. They inspect private `.gemini`, `.config` and
`Library/Application Support` trees plus keychain bridge metadata, skip
transcripts, and never traverse delegated directory symlinks. Listings are
bounded to 512 entries and five levels. No credential file is opened or
copied. Teardown removes private fallback credentials after recording their
metadata. A missing phase means provisioning did not reach it or no teardown
ran; it is not evidence that credentials were absent.

Hermetic tests use dummy stores and fake CLI processes. They cover atomic
replacement, broken/empty/wrong bridges, sixteen simultaneous homes, failed
and unauthenticated successful probes, pane authentication admission, and
metadata/log retention. They do not reproduce a live vendor keychain race.
