# Isolate GitHub principals for CI, the engine, and workers

- **Date:** 2026-12-14
- **Status:** Proposed; no GitHub authentication, query-validation, or alerting behavior changes accompany this design.
- **Project:** GitHub incident follow-ups: identities, query validation, alerting.
- **Incident:** [Incident 012 — GitHub account rate limit](../postmortems/incident-012-github-account-rate-limit.md).
- **Repository baseline inspected:** `b306c77a`; includes [#4816](https://github.com/spinyfin/mono/pull/4816), [#4817](https://github.com/spinyfin/mono/pull/4817), and [#4819](https://github.com/spinyfin/mono/pull/4819).
- **Pre-publication reconciliation:** rebased onto `f8547f65`; [#4837](https://github.com/spinyfin/mono/pull/4837) adds the shared traffic-pause transport gate and leaf handling, while its operator controls/startup wiring remain separate work.

**The central decision is to accept installation and credential-management work in exchange for separate GitHub principals for CI, the Boss engine, and workers.** Use three distinct GitHub App registrations and their installation tokens; issuing three tokens from one installation does not provide the required quota separation. This isolates the owner's user quota and the actors' documented installation quotas, but cannot guarantee independence from every GitHub secondary restriction or service outage.

## Verdict

Define **Boss Engine** and **Boss Workers** Apps, and use a separately registered, repository-owner-controlled **CI Release** App. Require installation access for unattended management; do not silently fall back to the owner's `gh` login. Extend the existing schema tests to every Boss-authored engine GraphQL operation, expose sustained failures through the existing conditions feed, and require reviewers to check that live evidence still covers the submitted external contract.

## Benefits of adopting the proposal

**Adoption would reduce how widely a GitHub failure spreads, preserve an independent path to ship its repair, and make recurring failures easier to prevent and diagnose.** These are expected benefits of the implemented and verified design; merging this document does not provide them.

- **Protect the owner's GitHub work from automation load.** Today, CI, engine polling, and workers can all spend the same user's quota. Separate App installations move that traffic into distinct documented primary quotas, so an engine query storm no longer consumes the owner's or CI's primary allowance. This removes a known source of contention as worker activity grows. It does not guarantee isolation from shared secondary restrictions or GitHub outages; the [identity invariants](#identity-and-rate-limit-invariants) define that boundary.
- **Keep repair releases independent of the broken engine.** CI would hold its own credentials and mint tokens without Boss running. Stopping Boss, revoking its credentials, or encountering an Engine identity refusal would therefore leave CI's credential path usable. That removes the circular recovery dependency in which fixing Boss requires publication through the same affected identity. The [acceptance campaign](#acceptance-and-success-criteria) must demonstrate a real canary release with Boss stopped and the owner's credential absent, rather than infer independence from different token names.
- **Catch external-contract mistakes before they become production traffic.** Schema tests would validate the actual generated requests across engine callers, extending the protection added for the incident's malformed union selection. The [live re-verification rule](#live-re-verification-after-revisions) would also require renewed evidence when a revision changes a request, its variables, permissions, or transport. Together these address two distinct gaps: malformed queries that mocks accept and later changes that invalidate earlier live success. Offline validation remains limited to schema compatibility; live checks and reviewer judgment remain necessary.
- **Find sustained failures sooner and identify the affected actor.** The [conditions feed](#conditions-for-sustained-github-failures) would turn already-recorded errors into visible CLI/app warnings, including refusals while primary quota remains healthy. Principal and subsystem attribution would help distinguish a failing poller or credential from a general GitHub problem and direct investigation to the relevant control or deployment. Detection would no longer depend solely on someone noticing stalled merges and manually opening metrics. The expected improvement requires threshold calibration; it is not a measured response-time guarantee or automatic traffic shutdown.
- **Limit credential exposure and make automation accountable.** Repository-scoped, short-lived worker tokens would replace inherited personal credentials, while separate App keys allow each role's access to be rotated or revoked independently. App attribution and truthful worker commit authorship would distinguish automated actions from the owner's actions without changing required reviews or branch protection. The [credential lifecycle](#runtime-credentials-and-token-delivery) keeps signing keys on the trusted service side; same-user credential files alone do not sandbox hostile worker code.
- **Support other repository owners and a remote engine without exporting a personal login.** Repository owners would grant explicit installation access, while the engine resolves credentials for each target repository. Moving the engine off the laptop would then preserve those identities and authorization boundaries: the secret-store backend changes, workers receive scoped leases, and the desktop receives status. This gives the remote-engine direction a reusable authentication foundation, subject to installation approval and endpoint compatibility; it does not itself deliver a hosted service.

The investment is three App registrations, installation approvals, secret rotation, worker-token renewal, schema upkeep, and current live evidence. It also deliberately narrows unattended issue sync to supported installed resources. Those costs buy independent recovery credentials, narrower access, and earlier feedback on failures that previously shared one personal account and remained silent. The [migration sequence](#migration-and-rollback) realizes the release benefit first; the [acceptance criteria](#acceptance-and-success-criteria) establish each remaining benefit before a deployment is called migrated.

## Goals

- Keep an engine regression or noisy worker from consuming the owner's personal GitHub quota or the release App's documented installation quota.
- Keep release credential issuance independent of the running Boss engine, so a broken engine does not prevent publication of its repair.
- Detect sustained failures, including rate-limit refusals with primary quota remaining, in `bossctl conditions` and the app.
- Reject invalid Boss-authored GraphQL documents before shipping, across reads, mutations, generated batches, and continuation requests.
- Make live verification describe the external behavior actually submitted for merge, including changes made during revisions.
- Preserve repository authorization, attribution, required reviews, and CODEOWNERS while supporting repositories owned by other people or organizations and a future remote engine.

## Non-goals

- Implementing the already filed engine-wide GitHub traffic pause or routing worker-issued merges through the engine. Their interfaces must remain compatible; they have no rows in this breakdown.
- A new global retry controller, automatic traffic shutdown, merge-intent redesign, or generic incident-management system. Error conditions are observational.
- Replacing Buildkite, changing required reviewers, weakening branch rules, or granting automation administrative bypasses.
- Shipping a hosted multi-tenant credential service or relocating the engine. This design supplies a credential boundary that can move with it.
- Retrofitting all worker network traffic into engine metrics. V1 conditions describe observed engine traffic; worker and CI evidence are collected separately during acceptance.
- Migrating the separate `boss shake` issue-reporting product or adding general GitHub Enterprise Server support. Shared GraphQL helpers used by that product still receive schema coverage.

## Evidence and current seams

This is a design comparison followed by an implementation proposal, not a performance study. Repository inspection establishes current paths; GitHub and Buildkite documentation establishes advertised authentication behavior. The future acceptance run validates the chosen design and must not be represented as a comparison proving that all alternatives are inferior.

The landed postmortem refines the preliminary incident account: invalid queries continued for about 20 hours, but continuous mutation refusal for that entire period was not established. The sweep snapshot reported 56,875 calls and 38,973 errors (68.5%); the one-hour snapshot reported 69.1%. A secondary restriction is consistent with the observations, including available primary quota during refusal, but its precise mechanism and the cause of the release publication delay remain unconfirmed. The design does not assume those missing facts.

| Existing seam                                                                                                  | Observation and consequence                                                                                                                                                                                                                                                                    |
| -------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `tools/boss/github/src/lib.rs`                                                                                 | Already signs App JWTs, exchanges installation tokens, and instruments HTTP. Its `boss shake` configuration embeds a key at build time and its token response discards expiry. Reuse the cryptography and transport; do not copy that credential-distribution model for repository-write Apps. |
| `tools/boss/github/src/gh_runner.rs`                                                                           | Central asynchronous, blocking, timeout, and streaming `gh` paths; some accept explicit tokens, others use ambient auth. Identity selection must cover all of them and direct HTTP, not just `GhRunner::graphql`.                                                                              |
| `tools/boss/github_tracker/src/credentials.rs`                                                                 | Explicit OAuth credentials coexist with an ambient-auth fallback. The [OAuth issue-sync design](oauth-device-flow-auth-for-issue-sync.md) deliberately rejected installations to support user-visible cross-repository boards. That was a recorded decision, not an unexplained accident.      |
| `.buildkite/steps/changelog-release.sh`, `.buildkite/gce-agent-runbook.md`                                     | Release code accepts environment credentials and falls back to `gh auth token`; runner setup documents a persistent `gh` login. Updating only the release command would leave other CI calls and checkout credentials unaudited.                                                               |
| `tools/cube/src/app/pr.rs`, `tools/boss/engine/execution-runner/src/runner/pane_spawn.rs`                      | Cube publishes PRs and branches; worker launch already composes per-run tools and environments. API auth and Git push auth are separate paths and both need the worker principal.                                                                                                              |
| `tools/boss/github-graphql-schema/`                                                                            | Test-only vendored schema and Apollo validation already exist. Merge-poller tests capture actual generated queries; other engine dependencies also generate GraphQL.                                                                                                                           |
| `tools/boss/gh_telemetry/`, `engine/core/src/github_api_usage.rs`, `engine/work-db/src/github_api_usage_db.rs` | Egress samples distinguish success, error, and rate-limited outcomes, then batch-write rows. There is no credential-principal dimension. `gh` porcelain samples are observed commands, not a complete count of internal HTTP requests.                                                         |
| `engine/app/src/app/conditions.rs`, `protocol/src/health_wire.rs`, `app-macos/Sources/Models+Engine.swift`     | A current-conditions feed, CLI, and generic app rendering already exist. Extend these rather than creating a second alert channel.                                                                                                                                                             |

Paths abbreviated with `engine/`, `protocol/`, or `app-macos/` in this document are under `tools/boss/`.

The rebase review also confirms direct `gh` spawning in `lib/rust/git_utils/src/gh_cli.rs` and the GitHub Actions adapter in `engine/ci-log-reader/src/lib.rs`. These must participate in credential routing and attribution; routing only `boss_github::gh_runner` is incomplete. The design-doc fetcher already delegates to `github/src/contents.rs`. Preserve the newly landed pause gate at every migrated boundary, including engine-side token issuance. A locally paused attempt has no GitHub response and is not a GitHub error-rate sample; expose it separately from failures. CI's standalone issuer remains independent of the engine process and pause state.

## Alternatives considered

| Approach                                                                         | Benefits                                                                                                       | Why not the default                                                                                                                                                                                                                                                                                                                                                                                                                                                                          |
| -------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Keep the owner's account; issue separate fine-grained PATs                       | Lowest setup cost; narrower repository permissions than classic tokens                                         | Token separation is not principal separation. PATs and App user tokens still act as the user. The failure domain exposed by the incident remains. Human interactive work may continue using this account.                                                                                                                                                                                                                                                                                    |
| One dedicated machine user for all automation                                    | Removes the owner's account from automation; familiar CLI and Git behavior                                     | Moves the shared-user failure domain to another account. CI and engine still contend. Separate machine users per actor would meet user-identity separation, but require account access, token rotation, recovery, and potentially seats; fine-grained PATs also have cross-owner and collaborator limitations.                                                                                                                                                                               |
| Three dedicated machine users with fine-grained PATs                             | Distinct user principals without token refresh during a job                                                    | Viable if installations are organizationally unavailable, but not selected for managed repositories: longer-lived worker secrets, human account lifecycle, and token feature gaps cost more over time. GitHub explicitly recommends Apps for long-lived integrations. This is not an assertion that PATs are inappropriate for short-lived user scripts. [PAT guidance](https://docs.github.com/en/authentication/keeping-your-account-and-data-secure/managing-your-personal-access-tokens) |
| One Boss App, separate tokens for each actor                                     | One installation approval; short-lived credentials                                                             | Tokens narrowed to different repositories or permissions still share an installation's primary quota. Permission isolation and quota isolation are different properties. This remains appropriate within one actor, where scoped tokens are intentionally pooled. [REST quotas](https://docs.github.com/en/rest/using-the-rest-api/rate-limits-for-the-rest-api)                                                                                                                             |
| Separate Apps for CI, engine, and workers                                        | Installation-scoped primary quotas, independent revocation, automation attribution, no user-account dependency | **Chosen.** Costs three registrations for a self-hosted deployment, two Boss installations per managed account, and worker token renewal. Those costs directly buy the required actor separation.                                                                                                                                                                                                                                                                                            |
| Runtime-only GraphQL validation, or replacing all queries with generated clients | Runtime validation catches generated documents; generated types can reduce some errors                         | Neither replaces coverage of actual generated requests, and both expand the current repair substantially. Extend the existing offline validator first; retain the shipped no-amplification behavior for runtime schema rejections. Runtime gating against an aging vendored schema would introduce a new availability dependency.                                                                                                                                                            |
| Automatically gate merges using changed filenames or a PR checkbox               | Cheap enforcement surface                                                                                      | Does not establish what query executed or whether a helper changed its semantics. An end-to-end evidence attestation system would be a separate capability. Choose a concrete reviewer rule now, and do not portray it as machine enforcement.                                                                                                                                                                                                                                               |

The earlier OAuth design optimized for installation-free access to an unbounded user-visible project board. This proposal explicitly changes that premise for **unattended automation**: the installed repository set becomes the automation boundary. Installation-free user interaction is not equivalent to unattended management. The tracker migration must update the earlier design's active guidance and tests that assert ambient fallback in the same PR; retain its historical reasoning as history.

The existing `boss shake` App is a precedent for App authentication, not justification for distributing a broadly privileged private key in binaries. Its issue-reporting purpose does not require the new Apps' push and merge authority. Existing OAuth and shake workflows remain valid in their original scopes; they are not credentials to reuse for these actors.

## Chosen approach

### Identity and rate-limit invariants

1. In a migrated installation, no unattended CI, engine, or worker operation resolves credentials from the owner's account. Missing, expired, revoked, or insufficient credentials produce a named auth failure, never a fallback principal.
2. CI, engine, and workers have **different App IDs and installation identities** for a given repository owner. Two credentials are equivalent for quota accounting only when they belong to the same host, principal, and API bucket; matching repository access does not establish that equivalence.
3. A request's credential is selected for its actual target before network egress. Cross-installation batches are partitioned; inaccessible repositories do not silently disappear from results.
4. CI can mint and use its credentials with Boss stopped. Neither CI's key nor its token travels through the engine or a worker.
5. Installation credentials do not confer review independence, CODEOWNERS membership, or branch-rule bypass. Authorization is checked by GitHub and by existing Boss policy.

GitHub documents separate primary REST and GraphQL limits. Ordinary installations start at 5,000 requests/hour and 5,000 points/hour respectively, scaling above 20 repositories and, for organizations, 20 users by 50 per additional repository/user, capped at 12,500. Enterprise Cloud organization installations have different maxima: 15,000 REST requests and 10,000 GraphQL points per hour. Read returned limits rather than hard-coding a universal 5,000. [REST limits](https://docs.github.com/en/rest/using-the-rest-api/rate-limits-for-the-rest-api), [GraphQL limits](https://docs.github.com/en/graphql/overview/rate-limits-and-query-limits-for-the-graphql-api)

Those are primary-limit contracts. Secondary enforcement includes concurrency, CPU, content creation, and undisclosed protections; the incident did not identify the exact counter. Separate Apps remove the known user and installation coupling, not shared-IP, repository, service-wide, or undisclosed restrictions. No acceptance test should deliberately exhaust GitHub to demonstrate isolation. Healthy remaining quota is never evidence that a rate-limit refusal has cleared. [Secondary limits](https://docs.github.com/en/graphql/overview/rate-limits-and-query-limits-for-the-graphql-api#secondary-rate-limits)

### Principal and permission matrix

Names below are roles, not reserved GitHub App slugs. Register separate Apps even when one organization owns all three. Install only on selected repositories; CI installations belong to the repository owner, while Boss supports owner-operated registrations from the supplied manifests.

| Actor                                              | Credential and author                                                             | Minimum normal permissions                                                                                                                                               | Optional, separately justified capability                                                                                                                                                                                                                   |
| -------------------------------------------------- | --------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Buildkite release/publish and CI API calls         | CI Release installation token; releases and API writes attributed to that App     | Metadata read; Contents read for lookup/checkout and write for tag/release publication. Read-only jobs receive downscoped tokens.                                        | Pull requests read for changelog/PR metadata; Checks or Commit statuses read/write only for jobs that actually inspect or publish them; Actions read for required log/artifact reads. Workflows write only when publishing or pushing a target requires it. |
| Boss engine: poll, review, status, merge           | Boss Engine installation token                                                    | Metadata read; Pull requests write for comments/reviews/queue operations; Contents write for supported merges; Checks, Commit statuses, and Actions read for CI evidence | Issues write and organization Projects write for enabled tracker operations; Administration read only for a documented rule-inspection endpoint that cannot be served by existing ordinary access. Never Administration write or branch-rule bypass.        |
| Workers: `gh`, Cube PR creation/update, Git pushes | Boss Workers installation token, scoped to the assigned repository and capability | Metadata read; Contents write; Pull requests write; Checks, Commit statuses, and Actions read when work requires CI evidence                                             | Issues write for authorized issue work; Workflows write for explicitly scoped workflow edits. Read-only reviewers get read-only tokens. No release-specific, organization-administration, or CI-status-write capability by default.                         |
| Owner                                              | Existing personal authentication for deliberate human actions                     | Unchanged                                                                                                                                                                | Never used as unattended fallback or injected into a worker.                                                                                                                                                                                                |

The matrix is a starting allowlist to validate against actual endpoints, not a promise that permissions are more granular than GitHub makes them. Contents write permits more than branch pushes; Pull requests write can permit merge operations. GitHub App tokens cannot express “push only this feature branch” or “comment but never merge” for these paths. Preserve current worker command guards and repository rules; the separately filed worker-merge routing change remains responsible for routing those mutations.

Release creation supports installation tokens with Contents write; certain workflow-changing targets additionally require Workflows write. Do not grant workflow authority to all jobs to solve one release edge case. [Release endpoint permissions](https://docs.github.com/en/rest/releases/releases#create-a-release)

### Attribution, reviews, and repository rules

API PR creation and comments identify the Workers App; engine reviews and merges identify the Engine App; releases identify the CI App. Git commit authorship is independent of transport authentication. Configure new agent-authored commits with the Workers bot identity and preserve genuine human authors on inherited commits; do not rewrite history merely to make the author match the pusher. Record repository, head SHA, App/installation ID, operation, and the initiating human or automation reason in the existing audit path, without secrets or internal work-item IDs in published text. Installation API actions are attributed to the App. [Installation authentication](https://docs.github.com/en/apps/creating-github-apps/authenticating-with-a-github-app/authenticating-as-a-github-app-installation)

Keep required checks, stale-approval rules, latest-push approval rules, merge queue, signed-commit requirements, and CODEOWNERS. A distinct Engine App may submit a review of a Workers App PR, but that fact alone neither satisfies a required human/code-owner review nor proves an independent reviewer assessed it. Do not add either App to bypass lists or convert human approvals to bot approvals. Validate the actual repository's review and merge behavior with a disposable PR. GitHub permits review requirements and code-owner requirements; CODEOWNERS names authorized users or teams, not a blanket automation exemption. [Protected branches](https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/managing-protected-branches/about-protected-branches), [Code owners](https://docs.github.com/en/repositories/managing-your-repositorys-settings-and-features/customizing-your-repository/about-code-owners)

### App ownership, installation, and external repositories

Boss should ship versioned registration manifests and setup/runbook support for the two Boss roles, **not a universal private key**. Initially, the deployment administrator registers and owns the Apps; this is compatible with self-hosting. A public registration can be installed on another person's or organization's repositories after that owner grants access. The organization may restrict installation, and organization permissions such as Projects may require owner approval. The engine must display the missing installation or permission and affected repository. [Installing third-party Apps](https://docs.github.com/en/apps/using-github-apps/installing-a-github-app-from-a-third-party)

Require both Boss installations for a repository that uses workers; an observation-only repository needs only the Engine installation and a read-only token. CI's App is independent and required only where Boss or this repository manages CI credentials. A repository owner need not surrender repository ownership or distribute their personal token to use Boss.

Without installation permission, the repository remains unavailable for unattended management. Do not quietly switch to the owner's account or describe it as isolated. Existing user-driven contribution workflows outside Boss remain available. A fork installation does not imply write permission on the upstream repository, and public visibility does not establish installation permission for all mutations.

Issue sync must explicitly report board items whose repositories are outside the installation, rather than interpreting an incomplete result as deletion or closing local work. Organization-owned Projects can request the appropriate organization permission. User-owned Projects and unsupported endpoints require a capability check: do not promise coverage that installation auth does not provide. Preserve configured bindings and mark unsupported sync as unavailable; never delete imported work or automatically resurrect user OAuth. This is a compatibility cost disclosed for review.

### Runtime credentials and token delivery

Extend the existing App helpers in `tools/boss/github/`; reuse its JWT implementation, instrumented HTTP, and `GhRunner`, plus the existing `CredentialStore`/Keychain boundary. Avoid a second GitHub client or new generic secrets service. Add an explicit credential descriptor containing host, actor role, App ID, installation ID, repository IDs, granted permissions, and expiry. A token's bytes have a redacted representation and never appear in diagnostics.

Pass a typed target/credential context from the repository operation into the shared transport; do not guess the target by parsing arbitrary GraphQL text or use process-global token environment changes. Repository-independent operations such as quota reads require an explicit installation context. The asynchronous and blocking paths must preserve the same selection and attribution. Land configuration and the shared credential boundary with one real content-read consumer, then migrate the remaining read callers, then poller/merge operations. These are separate PRs with room for integration fixes; no partial step claims the whole engine has migrated.

The low-level `git_utils` transport accepts an injected credential/observation port; it must not depend upward on the Boss engine or duplicate App token issuance. Its semantic repository helpers already know the target and can preserve their callers' interfaces. Keep intentional unauthenticated connectivity probes unauthenticated and label them as such; they neither spend the owner's user quota nor prove installation permissions. GitHub Actions re-triggering, where enabled, requires a separately justified Actions write capability on the Engine App, while log reads remain read-only.

- **Engine keys:** macOS Keychain using the existing native store, under distinct Engine and Workers service/account entries. Runtime configuration contains only references and nonsecret installation mappings. No keys in source, `state.db`, build inputs, command arguments, generated prompts, or worker launch scripts. On a remote engine, use the same injected store contract backed by deployment secrets; the macOS client continues to receive status only.
- **Token lifecycle:** installation tokens expire after one hour. Cache by host, App, installation, repository set, and permission set; coalesce concurrent refreshes. Renew ahead of actual expiry with skew margin and jitter, and invalidate on credential changes. A permission failure is not a reason to retry with broader credentials. An ambiguous mutation failure is not replayed just because a token was refreshed. [Installation token lifecycle](https://docs.github.com/en/apps/creating-github-apps/authenticating-with-a-github-app/authenticating-as-a-github-app-installation)
- **CI:** keep the CI key in Buildkite secrets with an access policy limited to trusted pipeline/step contexts. A trusted, pinned token helper issues only the job's scope, independently of Boss. Mint shortly before publication and renew between operations in long jobs. Do not expose the signing key to PR-controlled build/test scripts, put it in Bazel action environment, or make source checkout depend on building an untrusted helper. Read-only checkout can continue through Buildkite's own App integration if its principal is audited as independent of the owner and Boss Apps. [Buildkite secret controls](https://buildkite.com/docs/pipelines/security/secrets/buildkite-secrets), [Self-hosted code access](https://buildkite.com/docs/agent/self-hosted/code-access)
- **Local workers:** the engine issues a repository-scoped Workers token and atomically publishes it with expiry to a per-run mode-0600 credential file outside the checkout. The worker environment contains only the file reference. The sealed `gh` launcher reads it on each invocation and sets `GH_TOKEN` only in the child; an HTTPS Git credential helper reads the same file. Cube uses that helper for push and fetch. Clear inherited token variables, SSH agent access, and ambient Git/`gh` credential fallback in managed runs. Never mutate the shared repository's global remote or credential configuration to install one worker's token.
- **Renewal:** the trusted launcher lifecycle renews active runs and atomically replaces their files before expiry. A worker started before refresh must use the replacement on its next command. On expiry without replacement, fail with a credential-specific retryable state and preserve work; do not use the owner's login. Remove credentials on termination and rehydrate only still-active runs after restart. Revoke a compromised token; deleting a file alone does not revoke GitHub access.
- **Remote workers:** use the existing authenticated hub/spoke identity and transport to deliver a run-bound, repository-scoped lease. Do not put tokens in durable replay journals, transcripts, or general spawn command payloads; add a dedicated non-replayed secret-delivery exchange with capability negotiation. The spoke materializes and replaces the same local credential file. Reject cross-host, ended-run, or repository-mismatch requests; reconnect renews an authorized lease. An older spoke without this capability is visibly ineligible for migrated repositories.

These files and launchers prevent accidental inheritance and disclosure through normal execution paths; they do not make an unrestricted same-user worker a hostile-code security sandbox. Strong separation from adversarial code still requires OS/container isolation. In particular, an App key can mint powerful installation tokens and must stay on the trusted service side.

Rotate App keys by adding a replacement, switching the stored reference, verifying token issuance, and deleting the old key. Revoke affected installation tokens separately when exposure is suspected. CI rotation belongs to the CI administrator; Engine and Workers rotation belongs to the Boss deployment administrator. Exercise rotation without restarting the app and without abandoning active work. [GitHub App key management](https://docs.github.com/en/apps/creating-github-apps/authenticating-with-a-github-app/managing-private-keys-for-github-apps)

Moving the engine off the laptop changes the secret-store backend and transport location, not GitHub principals. The App private keys stay with the trusted remote engine, workers receive only leases, and the desktop remains a thin client. A later hosted product may own public App registrations, but its tenant isolation and enrollment are not implemented by this project.

### Migration and rollback

1. Register the role Apps and install them on a disposable acceptance repository, then selected production repositories. Keep existing credentials untouched until each actor passes its live acceptance checks. Registration and secret installation require repository/deployment administrators; code landing alone does not provision them.
2. Move CI first. Audit release upload, tag creation, changelog lookups, status calls, and checkout/fetch credentials. Verify a real canary release with the owner credential absent and Boss stopped before removing the runners' personal login dependency.
3. Once installation configuration exists, migrate engine reads and merge/status/review paths, issue sync, and worker credentials independently under their actor flags. Issue sync checks visibility and permissions without waiting for poller migration. Partition engine batches by installation. The UI reports migration and missing capabilities instead of showing a misleading connected-user state.
4. Within the independent worker migration, move local workers before eligible remote workers. Verify both API PR authors and the authenticated Git push path. Do not call migration complete while any enabled worker route retains ambient credentials.
5. Remove personal credentials from unattended runtime configuration once all required paths are accounted for. Keep the human's own login in their interactive environment.

Runtime switches `github_engine_installation_auth`, `github_tracker_installation_auth`, and `github_worker_installation_auth` default **on**, but apply only to explicitly configured installations during migration. Disabling one restores the previous implementation for that actor using an explicitly recorded rollback credential. Never discover that credential from ambient owner state. Restoring an owner credential requires an intentional administrator rollback, displays degraded isolation, and cannot be triggered by a failed API call. Once legacy credentials are removed, rollback may leave the affected capability unavailable until an administrator supplies a credential; it must not invent a fallback. CI rollback uses its trusted deployment configuration, independent of engine flags.

The migration therefore ships inert for unconfigured installations until an administrator installs the Apps, supplies secrets, and enables the repository binding. Each implementation PR must disclose that activation step and the relevant flag. This is deployment work, not a request to weaken merge checks.

### GraphQL validation across engine egress

Retain `tools/boss/github-graphql-schema` as a test-only dependency. Validate the **exact request document emitted by production builders**, including mutations and fragments, at the injectable `GhRunner`/`GhOutput` or HTTP transport seam. Do not maintain a second handwritten copy of a query, and do not substitute response fixtures or substring assertions for schema validation.

| Query source inspected                                                             | Coverage required                                                                                                                                                                                |
| ---------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `engine/merge-poller/src/probe.rs`                                                 | Existing full and shallow batches, multiple repositories/PRs, union members, PR-specific arguments, optional selections, and every continuation branch. Preserve the regression test from #4819. |
| `engine/merge-poller/src/merge_queue.rs`, `queue_capability.rs`, `poll_metrics.rs` | Dequeue/timeline batches, queue availability, and the quota query; include their actual argument assembly.                                                                                       |
| `engine/core/src/merge_disarm.rs`                                                  | Lookup and both withdrawal mutations, with actual variables and nullable/absent queue states.                                                                                                    |
| `github/src/gh_runner.rs`, `check_runs.rs`                                         | Merge-queue entry lookup and default-branch CI history.                                                                                                                                          |
| `github_tracker/src/github.rs`                                                     | Projects item pagination, metadata lookup, and status mutation, including the new installation-scoped caller.                                                                                    |
| `github/src/lib.rs`                                                                | HTTP `addProjectV2ItemById` helper and any shared engine-reachable operation; test shared helpers even when also called outside the engine.                                                      |

Inventory new call sites by searching all engine dependencies for GraphQL construction, HTTP `/graphql`, and `gh api graphql`, not only `engine/`. The `abandoned_branch_pr_sweep.rs` match, for example, is a fake's unused trait method rather than another production query. Keep static documents in a production-owned operation source that tests can enumerate, and attach validation to capture fakes so new exercised operations cannot evade it. Dynamic builders must cover each structural branch; vary argument values and batch sizes without hand-listing a duplicate query registry. Validate operation definitions and separately assert that required variables are supplied with the expected JSON types; SDL validation alone does not validate runtime variable values.

Boss does not own GraphQL documents generated internally by `gh pr view` or other porcelain commands. Pin/test the supported `gh` version and exercise those commands in live acceptance; use explicit API operations where Boss must control a query. The coverage claim is every **Boss-authored** engine query, plus compatibility verification of CLI-owned operations, not introspection into third-party source at runtime.

Preserve #4819's classification of parse/schema rejection as non-retryable for that pass: no split, per-PR fallback, or mutation replay can repair an invalid document. Offline validation proves schema compatibility only; permissions, repository rules, actual data, and service behavior still need live checks.

**Schema refresh:** the GitHub integration maintainer owns a monthly review and an additional refresh whenever an operation needs a new schema field or a deprecation changes behavior. Fetch GitHub's [published schema](https://docs.github.com/en/graphql/overview/public-schema), record source URL, retrieval date, and source SHA-256, and run the existing Bazel `compact_schema` tool. Review the compact per-type diff and run the validator plus all dependent Bazel tests in one PR. CI consumes the pinned file offline and never downloads a moving schema. A failed refresh does not overwrite the working schema or remove tests; resolve breaking operations in the same PR or retain the prior version with the incompatibility recorded.

### Conditions for sustained GitHub failures

Use the existing egress sample sink and stored `github_api_calls` rows. Add an optional, nonsecret principal descriptor to `GhCallSample` and persistence, then group by `(host, actor, principal, caller, api)`. Unknown identity is displayed as unknown, never relabeled as the owner. Preserve separate REST/GraphQL/CLI accounting and existing caller names; do not let high-volume healthy callers dilute a failing subsystem.

For a window, let `N` be observed calls, `E` generic errors, and `L` classified rate-limit refusals. The failure ratio is `(E + L) / N`; `E` and `L` are disjoint in current storage. A GraphQL HTTP 200 containing errors is a failure. Missing point cost is unknown cost, not a free request. Authentication errors remain failures with a distinct diagnostic. Expected application-level absence should be normalized at its caller rather than excluded by a blanket status-code rule. The displayed denominator is observed egress operations, not an inferred wire-request count.

Use one-minute buckets and a cached evaluator fed by the existing sample writer. No GitHub health probes are added. Rehydrate from indexed, bounded local history once at startup; app refreshes read the cached result instead of scanning the database per client. Persisted samples allow recent sustained failures to survive a restart. Bound cardinality by configured installations and caller identities, not tokens, PR numbers, or arbitrary error strings. Conditions can ship immediately after attribution, before installation routing: legacy traffic retains its subsystem dimension and an explicit unknown principal. Shared startup wiring with credential migration is a merge-order concern, not a prerequisite for detection.

Initial calibration candidates, **not measured production defaults**, are:

| Signal                        | Candidate activation                                                                                                  | Candidate recovery                                                                                                                   |
| ----------------------------- | --------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------ |
| Sustained errors              | Three consecutive complete five-minute windows, each with at least 20 calls and failure ratio at least 25%            | Two consecutive five-minute windows with fresh calls, combined at least 20 calls, failure ratio below 10%, and no rate-limit refusal |
| Repeated rate-limit refusal   | At least three refusals in ten minutes, observed in at least two distinct minute buckets, regardless of primary quota | Two five-minute windows with successful calls and no refusal; a primary-quota reading alone never clears it                          |
| Low-volume persistent failure | Three consecutive failed operations spanning at least five minutes within thirty minutes                              | Three successful operations spanning at least five minutes with no intervening failure                                               |

The incident-shaped 68–69% stream would activate the first candidate within fifteen complete minutes, subject to startup/window alignment; the low-volume path avoids hiding infrequent merge failures. Repeated query-rejected events and zero-completion sweep counters accompany the condition as evidence where available, rather than creating duplicate alerts.

Before selecting shipped thresholds, measure normal cold start, reconnect, full sweep, busy CLI-driven engine operations, and quiet operation through the existing metrics export. This study **calibrates the selected detector**, rather than choosing an authentication architecture. Record sample coverage, normal peak failure runs, sample volumes, and the margin separating them from activation. Replay the incident shape and short recovered outages against the same evaluator. If the candidate cannot detect sustained failure without alerting on measured ordinary behavior, revise the policy and its tests visibly before enabling it; no undocumented threshold increase.

Add `GithubSubsystemErrors` and `GithubRateLimitRefusals` condition kinds and an explicit GitHub-subsystem scope containing the stable identity/caller key. Evidence includes counts, ratio, window, first/last observation, principal, and sanitized representative error class. Coalesce concurrent signals for the same key in presentation, show the rate-limit cause first, and retain underlying counts. Display the condition through `bossctl conditions`, JSON, and the app's existing conditions presentation with a meaningful label and warning severity. Recommend inspecting `bossctl metrics github`, the deployed change, credential status, and existing containment controls; do not suggest repeated manual merges.

No traffic is **unknown recovery**, not success. Keep an active condition marked stale when sampling stops; reconstruct it from retained history after restart. If evidence ages out of telemetry retention, expire it with an explicit “evidence expired; health unknown” transition, not “recovered.” Recovery requires the successful-call evidence above. Emit one activation and one recovery/expiry transition to existing logs; acknowledgement in the current presentation must not clear an active backing signal. Do not create an attention row per sample or build an acknowledgement subsystem for this feature.

`github_error_conditions` defaults on and disables only this evaluator/feed contribution at runtime. The existing metrics remain available, and no condition automatically pauses dispatch, closes a PR, or changes merge behavior. This keeps the already filed traffic-pause work separate.

### Live re-verification after revisions

Put the rule in `BOSS.md` for workers and the shared reviewer instruction block in `engine/pr-review/src/blocks.rs`, including delta reviews. The rule applies to any external query, request/response protocol, endpoint, variables, pagination, permission, auth identity, or retry change after the last live verification. The worker must run the affected real path again; a reviewer must request changes when required evidence is stale or missing.

Each live-evidence record states the verified commit SHA, command or genuine engine/UI path, endpoint/repository and credential role, relevant operation or protocol digest, timestamp, observed result, and limitations. A digest includes operation text plus variable construction and transport/auth behavior; hashing a static query alone is insufficient. Record secrets neither in the record nor its attachments.

On each review, compare the verified revision with the submitted head. If the external contract changed, repeat live verification at the new head and replace the current evidence while preserving the older record as historical. If only unrelated code or prose changed, explicitly record why the exercised path is unchanged. The requirement is current evidence for the relevant behavior, not a ceremonial test on every spelling change. A later rebase affecting that behavior invalidates evidence just like any other revision.

Use the genuine isolated-engine path with a non-production socket and `BOSS_EVENTS_SOCKET` unset, a disposable repository, and the intended App role. A handcrafted request reproduction or mocked server can validate a smaller claim but cannot stand in for that integration check. Local network-free Bazel tests remain required. A blocked live check is disclosed as missing evidence and prevents approval of the affected external change; a green mock does not repair the gap.

This is a **review policy in v1**, enforced through the existing review verdict, not a new automated merge check. Review can prevent subsequent merge; it cannot retroactively validate a change that already shipped. Schema tests provide automatic protection for their narrower property, and GitHub's stale-review settings are complementary rather than a live-evidence attestation.

### Acceptance and success criteria

Each implementation PR supplies Bazel tests for its own behavior and `bin/checkleft run`; live checks use the real path and disposable resources where credentials are required. The final acceptance campaign joins the deployed seams and records the exact commits and credential roles. It must establish:

1. With the owner credential absent and Boss stopped, the trusted CI path publishes a canary release. A locally injected refusal of the Engine credential does not alter CI credential selection or prevent the same real publication path. Do not induce a real GitHub throttle.
2. Engine reads, reviews, queue/merge behavior, and tracker operations use the Engine installation; worker PR creation and Git pushes use the Workers installation. Permission denial and unsupported resources remain visible without owner fallback. Test two repository owners to catch incorrect host-global token selection.
3. A worker survives token renewal during a run, expiry produces the specified recoverable failure, a terminated run cannot renew, and local/spoke reconnect does not restore personal credentials. Exercise key rotation and independent revocation.
4. Bot-authored PRs obey the repository's required checks, review requirements, CODEOWNERS, signed-commit policy where enabled, and merge queue. Capture actual results rather than asserting that differing bot names imply independence.
5. Query schema regressions fail offline tests, sustained incident-shaped samples produce a deduplicated CLI/app condition, transient normal traffic does not, and recovery/staleness behave as specified. Register app screenshots for active, combined, stale, and cleared states using actual rendering code.
6. A revision that changes the external request invalidates its previous live evidence in review and receives new real-path evidence before approval. This is an acceptance exercise of the review workflow, not an automatic test claiming semantic completeness.

## Risks / open questions

- **Installation compatibility is a deliberate product change.** The prior OAuth design promised installation-free cross-repository issue sync. This proposal narrows unattended coverage and must be reviewed as that change. No extra owner question is needed to choose a design recommendation; approval of this design should explicitly consider the tradeoff.
- **Actual permission support needs live verification.** Organization Projects, merge queue, rule inspection, and signature policies vary by repository. Unsupported resources remain visible and unavailable; acceptance must not quietly broaden permissions or restore personal tokens.
- **Shared secondary limits remain possible.** Three Apps are not a guarantee against service-wide, network-origin, or undisclosed enforcement. Conditions and the separately filed containment changes remain necessary.
- **Worker permission granularity is coarse.** Repository-scoped short-lived tokens limit exposure but cannot encode every worker policy. Same-user local files do not defend against hostile code with unrestricted host access.
- **Onboarding and rotation have real cost.** Deployment administrators must register/install Apps and provision secrets, including organization approval. These are activation prerequisites and must be recorded in implementation evidence; a merged implementation is not a completed migration.
- **Thresholds are uncalibrated today.** Only the incident measurements and code were inspected for this design; no production database or live traffic baseline was read. The condition task owns measurement and must show its chosen margin.
- **Review policy is fallible.** The v1 rule depends on reviewers recognizing an external-contract change. Do not claim an automatic final-head live-verification gate exists. An additional attestation service is not proposed here.
- **Current-state observations age.** The incident link, inspected paths, and task estimates describe the baseline above. Implementers must refresh them against default-branch changes, preserve concurrent fixes, and update changed premises together with dependent guidance and tests.

## Proposed implementation task breakdown

Breakdown size: 13 entries (13 in-scope, 0 deferred) — Thirteen entries separate query validation, shared credentials, telemetry, CI, installation configuration with its first read consumer, remaining read callers, poller/merge callers, tracker compatibility, local workers, spoke delivery, conditions, reviewer guidance, and final acceptance. Each entry is one reviewable PR with at most three major deliverables; estimates include tests, build/dependency plumbing, and docs. Every entry is below 25 files and 1,500 changed lines, leaving margin under the enforced 30-file limit. New paths are marked (new); migration identifiers use a unique UTC timestamp. No generated lockfile deletion is planned and submission creates no implementation tasks. Query validation, scoped runtime credentials, and live-evidence guidance can start together. Attribution needs the credential descriptor, not offline schema validation, and enables conditions immediately. CI follows credentials independently of engine routing. Configuration and one content-read consumer unlock three parallel branches: remaining reads then poller/merge routing, issue sync, and local workers then spokes. Each actor has its own rollout flag; neither worker nor tracker isolation waits for poller migration. Final acceptance explicitly waits for schema coverage, poller/merge routing, and every other capability. Shared-file overlap is handled by non-blocking merge-order hints and preserving both changes, not by artificial prerequisites.

### Validate all engine GraphQL contracts

Extend the existing offline schema validation to the production request builders listed above, including engine dependencies, actual variables, pagination, and mutations. Keep the schema test-only and document a reproducible refresh with provenance; no new runtime query gate or retry controller.

Task kind: project_task

Major deliverables:

1. Tests capture and validate actual emitted operations across all listed paths and structural variants, including the original union regression and missing-variable failures.
2. Static operations have a production-owned source of truth; dynamic construction and new-call-site review guidance prevent a second handwritten inventory from becoming the coverage claim.
3. A schema refresh runbook and provenance record identify the maintainer, cadence, source digest, compacting command, and dependent Bazel validation.

Likely changed files:

- `tools/boss/github-graphql-schema/src/lib.rs`
- `tools/boss/github-graphql-schema/schema/provenance.json` (new)
- `tools/boss/github-graphql-schema/README.md` (new)
- `tools/boss/github/src/{lib,gh_runner,check_runs}.rs` (~3 files)
- `tools/boss/github/src/graphql_contract_tests.rs` (new)
- `tools/boss/github/{Cargo.toml,BUILD.bazel}` (~2 files)
- `tools/boss/github_tracker/src/github.rs`
- `tools/boss/github_tracker/{Cargo.toml,BUILD.bazel}` (~2 files)
- `tools/boss/engine/core/src/merge_disarm.rs`
- `tools/boss/engine/core/{Cargo.toml,BUILD.bazel}` (~2 files)
- `tools/boss/engine/merge-poller/src/{merge_queue,poll_metrics,queue_capability}.rs` (~3 files)
- `tools/boss/engine/merge-poller/src/tests/graphql_query_tests.rs`
- `Cargo.lock`
- `MODULE.bazel.lock` (only if dependency facts change)

Estimated size: ~21 files / ~1300 changed lines

Reasoning: Provide schema coverage independently of credential migration so malformed queries can be rejected without waiting for authentication rollout.
Scope: in-scope
Effort: large
Dependencies: none

### Add scoped runtime App credentials

Extend the existing App authentication unit with explicit runtime credentials, token expiry and scope, and a trusted local token-issuing command usable by CI. Exercise the command and library together; keep the existing shake behavior compatible and do not expose a new network service.

Task kind: project_task

Major deliverables:

1. Reusable runtime JWT/token exchange with repository/permission narrowing, redacted errors, expiry-aware caching, and coalesced refresh; tests cover revocation, scope-key separation, and clock skew.
2. A Bazel-built token helper consumes a secret-store/file reference at runtime, writes protected token output, and never embeds new role keys or prints them in diagnostics.
3. Versioned Engine, Workers, and CI registration manifests plus key-storage/rotation instructions define setup and least privilege.

Likely changed files:

- `tools/boss/github/src/lib.rs`
- `tools/boss/github/src/installation_auth.rs` (new)
- `tools/boss/github/src/installation_auth_tests.rs` (new)
- `tools/boss/github/src/bin/installation_token.rs` (new)
- `tools/boss/github/{Cargo.toml,BUILD.bazel}` (~2 files)
- `tools/boss/keychain/BUILD.bazel`
- `tools/boss/docs/github-apps/{engine,workers,ci-release}.json` (~3 new files)
- `tools/boss/docs/runbooks/github-installation-auth.md` (new)
- `Cargo.lock`
- `MODULE.bazel.lock` (only if dependency facts change)

Estimated size: ~13 files / ~1100 changed lines

Reasoning: Keep runtime token issuance and its executable consumer together so CI and engine callers can reuse one tested authentication implementation.
Scope: in-scope
Effort: large
Dependencies: none

### Attribute GitHub observations to credential principals

Carry a nonsecret credential descriptor from shared egress into existing telemetry and storage, preserving the caller/API dimensions and exposing the identity in `bossctl metrics github`. This independently reviewable observability capability supplies the condition evaluator and migration evidence; it does not yet add alert policy.

Task kind: project_task

Major deliverables:

1. Optional principal metadata with explicit unknown values reaches samples, persistence, aggregates, and CLI output without exposing tokens or merging distinct installation quotas.
2. An additive timestamped migration and bootstrap/upgrade tests preserve old rows; bounded time-bucket reads support startup replay without per-app-refresh scans.
3. Contract tests distinguish GraphQL errors, rate-limit refusals, and unknown cost and verify the new dimensions through real instrumented transport seams.

Likely changed files:

- `tools/boss/gh_telemetry/src/{sample,sink,classify}.rs` (~3 files)
- `tools/boss/github/src/{lib,gh_runner,installation_auth}.rs` (~3 files)
- `tools/boss/engine/core/src/github_api_usage.rs`
- `tools/boss/engine/work-db/src/github_api_usage_db.rs`
- `tools/boss/engine/work-db/src/migration_github_principal.rs` (new)
- `tools/boss/engine/work-db/src/{lib,schema_init,schema_migration_registry}.rs` (~3 files)
- `tools/boss/engine/work-db/src/tests/github_principal_migration.rs` (new)
- `tools/boss/bossctl/src/lib.rs`
- `tools/boss/docs/runbooks/github-installation-auth.md`

Estimated size: ~15 files / ~1000 changed lines

Reasoning: Principal attribution is an independently useful observability capability and supplies the evidence needed for migration and sustained-error conditions.
Scope: in-scope
Effort: large
Dependencies: Add scoped runtime App credentials

### Isolate CI publication from Boss and personal credentials

Wire trusted Buildkite setup and all repository CI GitHub callers to the separate CI principal, using the runtime helper and independent secrets. Include checkout/fetch attribution and long-job renewal, not only the final publish command; retain Buildkite-owned App checkout where verified appropriate.

Task kind: project_task

Major deliverables:

1. Trusted credential bootstrap and narrowed per-step tokens cover release/tag operations, metadata/status calls, and checkout without owner fallback or exposing signing keys to PR code.
2. Bazel shell tests exercise expiry, missing secrets, publication failure, and refusal of fallback; a real canary publication works with Boss stopped and the owner credential absent.
3. Updated runner/release setup documents secret access policies, installation requirements, independent rotation, and rollout/rollback evidence.

Likely changed files:

- `.buildkite/steps/github-installation-auth.sh` (new)
- `.buildkite/steps/ci-env.sh`
- `.buildkite/steps/{changelog-release,mac-app-build,boss-head-release-tag,boss-release-skip,fetch-boss-tags}.sh` (~5 files)
- `.buildkite/pipeline.yml`
- `.buildkite/steps/tests/github_installation_auth_test.sh` (new)
- `.buildkite/steps/tests/{changelog_release,boss_head_release_tag,mac_app_build_decide}_test.sh` (~3 files)
- `.buildkite/steps/tests/BUILD.bazel`
- `.buildkite/gce-agent-runbook.md`
- `tools/boss/docs/boss-app-signing.md`
- `tools/changelog/docs/buildkite-release-setup.md`

Estimated size: ~16 files / ~1100 changed lines

Reasoning: Give repair releases an independent credential path before migrating Boss, including checkout and other CI callers that could otherwise retain personal credentials.
Scope: in-scope
Effort: large
Dependencies: Add scoped runtime App credentials

### Configure installation credentials for repository reads

Configure runtime App references and a target-aware credential context at the shared gh/HTTP boundary, exercised end to end by the content-read path. Keep the boundary and its first production consumer together; remaining read callers migrate in the next entry and remain explicitly unmigrated until then.

Task kind: project_task

Major deliverables:

1. Runtime configuration resolves App references for each repository and supplies explicit installation context to asynchronous/blocking gh and direct HTTP without process-global token mutation.
2. The content-read path uses the new boundary under default-on github_engine_installation_auth for configured installations, with explicit rollback credentials, principal attribution, and no automatic ambient fallback on the migrated path.
3. Bazel tests and a real isolated-engine content read cover two repository owners, revocation, missing permissions, and preservation of the existing traffic-pause gate.

Likely changed files:

- `tools/boss/github/src/{gh_runner,lib,installation_auth,contents}.rs` (~4 files)
- `tools/boss/github/src/installation_routing_tests.rs` (new)
- `lib/rust/git_utils/src/gh_cli.rs`
- `tools/boss/engine/app/src/app/server.rs`
- `tools/boss/engine/app/src/app/github_installations.rs` (new)
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/app/{Cargo.toml,BUILD.bazel}` (~2 files)
- `tools/boss/engine/feature-flags/src/flags/github_engine_installation_auth.rs` (new)
- `tools/boss/engine/feature-flags/src/lib.rs`
- `tools/boss/docs/runbooks/github-installation-auth.md`
- `Cargo.lock`
- `MODULE.bazel.lock` (only if dependency facts change)

Estimated size: ~16 files / ~1100 changed lines

Reasoning: Exercise configuration and the shared credential boundary through one real content-read consumer while leaving margin for tests and integration fixes.
Scope: in-scope
Effort: large
Dependencies: Attribute GitHub observations to credential principals

### Migrate remaining repository-read callers

Migrate the remaining shared repository-read callers onto the exercised credential boundary: check runs, compare/tree/diff reads, CI evidence, host release lookup, review helpers, and PR-state reads. Reuse installation configuration and the existing engine auth flag; poller and mutation routes migrate in the following entry.

Task kind: project_task

Major deliverables:

1. Repository targets and installation context reach every remaining read caller and its continuation requests, including CLI-owned reads; migrated callers have no ambient owner fallback.
2. Bazel transport tests cover installation selection, pagination, unavailable authorization, and caller-specific response behavior using the shared boundary.
3. Real isolated-engine reads verify the intended principal and permissions across representative content/tree/diff and CI/PR-state paths; the runbook identifies the still-unmigrated poller and mutation paths.

Likely changed files:

- `tools/boss/github/src/{gh_runner,check_runs,compare,pr_files,trees}.rs` (~5 files)
- `tools/boss/github/src/installation_read_tests.rs` (new)
- `tools/boss/engine/core/src/{host_registry,review_guide_validation}.rs` (~2 files)
- `tools/boss/engine/progression-brief/src/evidence.rs`
- `tools/boss/engine/app/src/app/handler_helpers.rs`
- `tools/boss/engine/work-db/src/pr_state.rs`
- `tools/boss/engine/execution-runner/src/runner/worker_spawn.rs`
- `tools/boss/docs/runbooks/github-installation-auth.md`
- `Cargo.lock` (only if member dependency edges change)

Estimated size: ~14 files / ~900 changed lines

Reasoning: Separating caller migration from credential configuration keeps each PR comfortably below the file limit while preserving an exercised production boundary.
Scope: in-scope
Effort: large
Dependencies: Configure installation credentials for repository reads

### Route poller and merge operations through installation credentials

Migrate the batched poller, merge queue, PR CI log/re-trigger adapter, reviews/comments, and merge/withdrawal operations onto the exercised credential boundary. Partition batches by installation and audit remaining direct engine egress so the completed engine migration has no ambient owner path; preserve existing mutation guards and merge semantics.

Task kind: project_task

Major deliverables:

1. Poller batches, continuations, queue probes, and quota readings carry explicit installation context without mixing owners or losing per-PR errors.
2. Engine PR lifecycle operations, including the direct CI log/re-trigger adapter, use the Engine role under the same runtime flag; no ambiguous mutation replay or personal-credential fallback is introduced.
3. Schema/behavior tests and a live isolated-engine disposable-PR run cover actual authorization, revocation, required checks/reviews, queue behavior, and complete egress attribution.

Likely changed files:

- `tools/boss/github/src/gh_runner.rs`
- `tools/boss/engine/merge-poller/src/{probe,schedule,merge_queue,poll_metrics,trunk_queue_poller,queue_capability}.rs` (~6 files)
- `tools/boss/engine/merge-poller/src/tests/installation_routing_tests.rs` (new)
- `tools/boss/engine/merge-poller/src/tests.rs`
- `tools/boss/engine/core/src/{merge_disarm,merge_retry,merge_when_ready,github_api_usage}.rs` (~4 files)
- `tools/boss/engine/completion/src/lib.rs`
- `tools/boss/engine/ci-log-reader/src/lib.rs`
- `tools/boss/engine/ci-log-reader/{Cargo.toml,BUILD.bazel}` (~2 files)
- `tools/boss/engine/app/src/app/github_installations.rs` (from its dependency)
- `tools/boss/engine/merge-poller/{Cargo.toml,BUILD.bazel}` (~2 files)
- `tools/boss/docs/runbooks/github-installation-auth.md`
- `Cargo.lock`
- `MODULE.bazel.lock` (only if dependency facts change)

Estimated size: ~23 files / ~1400 changed lines

Reasoning: Keep installation-partitioned polling and the remaining engine PR lifecycle callers together to complete the engine migration without changing merge semantics.
Scope: in-scope
Effort: large
Dependencies: Migrate remaining repository-read callers

### Migrate issue sync to explicit installation coverage

Replace unattended tracker OAuth/ambient resolution for migrated repositories, while preserving bindings and making incomplete board access visible through the existing authentication/settings flow. Update the prior installation-free premise and its tests in the same PR, without deleting its historical rationale.

Task kind: project_task

Major deliverables:

1. Installation-aware issue/Projects operations distinguish accessible, inaccessible, and unsupported resources; partial visibility never becomes deletion or successful complete sync.
2. Existing auth/settings responses and app rendering show installation identity, missing scope, and compatibility limitations; `github_tracker_installation_auth` provides explicit runtime rollback.
3. Offline contract tests, live organization-board verification, and registered app screenshots cover ready, missing-installation, partial-board, and unsupported-resource states.

Likely changed files:

- `tools/boss/github_tracker/src/{credentials,github,github_oauth}.rs` (~3 files)
- `tools/boss/engine/core/src/external_tracker/reconcile/mod.rs`
- `tools/boss/engine/core/src/external_tracker/github_oauth_org_probe_tests.rs`
- `tools/boss/engine/app/src/app/{github_auth,github_auth_tests,server}.rs` (~3 files)
- `tools/boss/protocol/src/types/{common,tests}.rs` (~2 files; use existing auth-status response types)
- `tools/boss/protocol/src/wire/frontend_event_wire_tests.rs`
- `tools/boss/app-macos/Sources/{Models+GitHubAuth,EngineEvent,ContentView,ChatViewModel+GitHub}.swift` (~4 files)
- `tools/boss/engine/feature-flags/src/flags/github_tracker_installation_auth.rs` (new)
- `tools/boss/engine/feature-flags/src/lib.rs`
- `tools/boss/docs/designs/oauth-device-flow-auth-for-issue-sync.md`
- `tools/boss/docs/runbooks/github-installation-auth.md`

Estimated size: ~19 files / ~1200 changed lines

Reasoning: Issue sync has distinct board-visibility and compatibility behavior, so migrate its authorization and user-facing state together.
Scope: in-scope
Effort: large
Dependencies: Configure installation credentials for repository reads

### Give local workers renewable repository-scoped credentials

Provision Workers App token files through the existing worker lifecycle and consume them through sealed `gh` and Git/Cube credential paths. Keep the renewal lifecycle and its actual callers together; do not introduce a standalone unused broker or modify worker merge routing.

Task kind: project_task

Major deliverables:

1. Per-run token issuance, atomic renewal, expiry handling, and cleanup are tied to active runs; raw tokens never enter prompts, shared config, or launch-script text.
2. `gh`, Cube PR creation/update, and authenticated HTTPS Git pushes use the Workers identity; inherited owner credentials and SSH fallback are absent. Configure truthful bot authorship for new worker commits.
3. `github_worker_installation_auth` defaults on for configured repositories; tests and a genuine local-worker PR demonstrate renewal, revocation, read-only review scope, and preserved work on expiry.

Likely changed files:

- `tools/boss/engine/execution-runner/src/runner/pane_spawn.rs`
- `tools/boss/engine/execution-runner/src/runner/pane_spawn/pty_initial_input_tests.rs`
- `tools/boss/engine/execution-runner/src/runner/github_credentials.rs` (new)
- `tools/boss/engine/execution-runner/src/runner/github_credentials_tests.rs` (new)
- `tools/boss/engine/execution-runner/src/lib.rs`
- `tools/boss/engine/execution-runner/{Cargo.toml,BUILD.bazel}` (~2 files)
- `tools/boss/engine/app/src/app/{server,github_installations}.rs` (~2 files)
- `tools/boss/engine/driver/src/credentials.rs`
- `tools/cube/src/app/{pr,gh_pr}.rs` (~2 files)
- `tools/cube/src/command_runner.rs`
- `tools/cube/src/app/tests/{pr_push_tests,gh_pr_tests}.rs` (~2 files)
- `tools/boss/engine/feature-flags/src/flags/github_worker_installation_auth.rs` (new)
- `tools/boss/engine/feature-flags/src/lib.rs`
- `tools/boss/docs/worker-tool-environment.md`
- `tools/boss/docs/runbooks/github-installation-auth.md`
- `Cargo.lock`
- `MODULE.bazel.lock` (only if dependency facts change)

Estimated size: ~21 files / ~1450 changed lines

Reasoning: Token renewal and the local worker consumers must land together to avoid an unused issuer or partially migrated push path.
Scope: in-scope
Effort: large
Dependencies: Configure installation credentials for repository reads

### Deliver renewable credentials to authenticated spokes

Extend the current hub/spoke transport with a run-bound, non-replayed credential exchange that feeds the same worker credential file lifecycle. This is a separate protocol capability with both ends in one PR, required for existing remote workers to participate in the migration.

Task kind: project_task

Major deliverables:

1. Capability-negotiated token delivery and renewal authorize the host, run, and repository, and exclude secrets from durable journals and general command envelopes.
2. Reconnect, expiry, termination, and old-spoke behavior preserve work and show eligibility failures without ambient fallback; use the worker auth kill switch.
3. Bazel protocol/transport tests and a real hub/spoke worker exercise renewal and PR publication with the Workers App.

Likely changed files:

- `tools/boss/protocol-spoke/src/{lib,negotiate,validate}.rs` (~3 files)
- `tools/boss/protocol-spoke/src/github_credentials.rs` (new)
- `tools/boss/engine/spoke-hub/src/{lib,serve}.rs` (~2 files)
- `tools/boss/engine/spoke-hub/src/github_credentials.rs` (new)
- `tools/boss/engine/spoke/src/{lib,main}.rs` (~2 files)
- `tools/boss/engine/spoke/src/github_credentials.rs` (new)
- `tools/boss/engine/spoke-adapter/src/spawn.rs`
- `tools/boss/engine/execution-runner/src/runner/github_credentials.rs`
- `tools/boss/engine/spoke-hub/tests/github_credentials.rs` (new)
- `tools/boss/engine/spoke/tests/github_credentials.rs` (new)
- `tools/boss/engine/spoke{,-hub}/{Cargo.toml,BUILD.bazel}` (~4 files)
- `tools/boss/docs/runbooks/github-installation-auth.md`
- `Cargo.lock`
- `MODULE.bazel.lock` (only if dependency facts change)

Estimated size: ~21 files / ~1400 changed lines

Reasoning: Both ends of the spoke credential exchange must agree on authorization and renewal, while reusing the local-worker lifecycle.
Scope: in-scope
Effort: large
Dependencies: Give local workers renewable repository-scoped credentials

### Expose calibrated sustained-failure conditions

Use attributed egress samples to evaluate sustained failure and refusal windows, then expose their state through the existing CLI/app conditions feed. Land after attribution without waiting for installation migration: legacy traffic uses explicit unknown-principal values and existing subsystem dimensions. Measure ordinary traffic before selecting thresholds; keep this thin producer-to-presentation capability in one PR without a new RPC or attention subsystem.

Task kind: project_task

Major deliverables:

1. A measured threshold policy, bounded cached evaluator, startup replay, and deterministic incident/normal-traffic tests cover activation, coalescing, recovery, and stale evidence.
2. Typed condition kinds/scope and existing CLI/app rendering show principal, subsystem, counts, timing, and actionable guidance, with registered screenshots of all states.
3. Default-on `github_error_conditions` disables the new behavior without losing metrics; no traffic or merge gating is introduced.

Likely changed files:

- `tools/boss/engine/core/src/github_error_conditions.rs` (new)
- `tools/boss/engine/core/src/github_error_conditions_tests.rs` (new)
- `tools/boss/engine/core/src/{lib,github_api_usage}.rs` (~2 files)
- `tools/boss/engine/app/src/app/{conditions,conditions_tests,server}.rs` (~3 files)
- `tools/boss/protocol/src/health_wire.rs`
- `tools/boss/protocol/src/wire/frontend_event_wire_tests.rs`
- `tools/boss/bossctl/src/pause.rs`
- `tools/boss/app-macos/Sources/Models+Engine.swift`
- `tools/boss/app-macos/Sources/Settings/SettingsView.swift`
- `tools/boss/engine/feature-flags/src/flags/github_error_conditions.rs` (new)
- `tools/boss/engine/feature-flags/src/lib.rs`
- `tools/boss/docs/runbooks/github-error-conditions.md` (new; calibration and evidence included)

Estimated size: ~15 files / ~1250 changed lines

Reasoning: Keep the measured condition policy and its CLI/app presentation together so activation, recovery, and operator guidance can be verified as one capability.
Scope: in-scope
Effort: large
Dependencies: Attribute GitHub observations to credential principals

### Require current live external-contract evidence

Add the worker and reviewer rule described above to repository guidance and the shared review instruction surface. Use existing review verdicts to reject stale or missing evidence; do not introduce an automated semantic-change detector or additional merge status.

Task kind: project_task

Major deliverables:

1. Worker guidance specifies evidence fields, the revision/rebase invalidation rule, and the genuine isolated-engine path.
2. Full and delta review instructions compare the verified contract with the submitted head and treat changed external behavior without renewed evidence as a required correction.
3. A concise example distinguishes a harmless prose revision from a query/variable/auth change and labels historical evidence clearly.

Likely changed files:

- `BOSS.md`
- `tools/boss/engine/pr-review/src/blocks.rs`
- `tools/boss/engine/pr-review/src/delta_render.rs`
- `tools/boss/docs/runbooks/external-contract-verification.md` (new)

Estimated size: ~4 files / ~300 changed lines

Reasoning: Worker and reviewer guidance can close the stale-evidence gap independently using the existing review verdict mechanism.
Scope: in-scope
Effort: small
Dependencies: none

### Verify actor isolation through the deployed paths

Run the cross-actor acceptance campaign after the implementations land, using installed Apps, a disposable managed repository, the real CI publisher, and real local/spoke workers. Commit a durable acceptance ledger and update rollout status; this is verification of the chosen design, not another implementation or an alternative-selection study.

Task kind: investigation

Major deliverables:

1. Record actual principals, permission results, bot author/reviewer/merge behavior, independent canary release publication, rotation, and expiry/reconnect outcomes against exact commits, with the owner credential absent.
2. Verify schema rejection, visible sustained-error/recovery conditions, and the revision re-verification workflow using the genuine end-to-end paths; retain limitations and registered screenshot captions.
3. Reconcile the incident action criteria and declare each deployment binding migrated only when its actor paths pass; leave unavailable installations explicitly incomplete rather than claiming code shipment activated them.

Likely changed files:

- `tools/boss/docs/designs/github-incident-follow-ups-acceptance.md` (new)
- `tools/boss/docs/runbooks/github-installation-auth.md`
- `tools/boss/docs/runbooks/github-error-conditions.md`

Estimated size: ~3 files / ~450 changed lines

Reasoning: A cross-actor acceptance campaign must exercise deployed identities and genuine publication paths after the dependent capabilities land.
Scope: in-scope
Effort: large
Dependencies: Deliver renewable credentials to authenticated spokes, Expose calibrated sustained-failure conditions, Isolate CI publication from Boss and personal credentials, Migrate issue sync to explicit installation coverage, Require current live external-contract evidence, Route poller and merge operations through installation credentials, Validate all engine GraphQL contracts

Non-blocking merge-order hints:

- Expose calibrated sustained-failure conditions / Route poller and merge operations through installation credentials: Either may land first. Preserve both registrations when integrating shared startup and telemetry edits in engine/app/src/app/server.rs and engine/core/src/github_api_usage.rs; this overlap is not a capability dependency.
- Validate all engine GraphQL contracts / Attribute GitHub observations to credential principals: Either may land first. Integrate both sets of edits in tools/boss/github/src/lib.rs and gh_runner.rs; offline schema coverage does not provide the principal descriptor needed by attribution.
- Give local workers renewable repository-scoped credentials / Route poller and merge operations through installation credentials: Worker credentials depend on installation configuration and token issuance, not engine poller migration. Preserve both changes to server.rs and github_installations.rs when integrating shared wiring.
- Migrate issue sync to explicit installation coverage / Route poller and merge operations through installation credentials: Tracker authorization can migrate independently once installation configuration exists. Preserve both sets of shared configuration/startup edits; the per-actor flags control deployment.
