# Boss release storage on Cloudflare R2

Boss publishes its GitHub release first, then copies the signed zip and checksum sidecar to R2. GitHub remains the release authority. An R2 failure adds a Buildkite warning and does not undo the GitHub publication. Other products keep their existing release flow.

`BOSS_RELEASE_R2` defaults to `1`. Set it to `0` in the pipeline environment or on one build to stop R2 writes. The mirror works once the bucket, domain and credentials below are provisioned and the endpoint is configured; while any of them is missing, releases continue on GitHub with an R2 warning.

## Provision storage and credentials

1. Create the Cloudflare R2 bucket `boss-downloads`. Do not configure lifecycle expiration: the release tool retains the newest 20 versions by version number, not by age.
2. Attach the custom domain `downloads.dubh.dev` to the bucket. Keep `boss/latest.json` out of any cache-everything rule. The tool sends `no-cache` for the manifest and `public, max-age=31536000, immutable` for versioned objects. Do not request a versioned URL before uploading it; a cached 404 can mask a successful upload.
3. Create an R2 API token with **Object Read & Write**, restricted to `boss-downloads`. Save the Access Key ID and Secret Access Key. The preflight verifies delete permission as well as read/write permission.
4. **Done.** The Buildkite cluster secrets `BOSS_R2_ACCESS_KEY_ID` and `BOSS_R2_SECRET_ACCESS_KEY` exist, restricted to pipeline `mono` and branch `main`. They hold R2 S3 credentials, not the Cloudflare dashboard API bearer token.
5. **Done.** The account's S3 endpoint is committed as `[r2] endpoint` in `tools/boss/release.toml`, next to the bucket, region `auto`, public URL and `keep = 20`. No pipeline setting is needed. A non-empty `BOSS_R2_ENDPOINT` environment value overrides it for a pipeline or a single build.
6. Run the preflight on main:

   ```sh
   bk build create -p mono -b main -e BOSS_R2_PREFLIGHT=1
   ```

This build skips release admission. `bin/release r2-check` creates a small, unique `boss/preflight/` object, exercises PUT/GET/HEAD/LIST/DELETE and the public domain, then deletes it. It checks that R2 rejects a deliberately incorrect SHA-256 as a digest mismatch (a refusal for any other reason fails the preflight, because it would refuse a correct upload too), reports whether HEAD exposes SHA-256 and whether a single-PUT ETag is MD5, and tests both conditional-write headers. At least one whole-file checksum must verify. It writes no release or manifest. A failed probe still attempts cleanup; if cleanup fails, the log names its disposable key. A failure names the preflight step, the S3 operation and key, the HTTP status, and R2's S3 error code and message; request headers, signatures and credentials are never printed.

Do not make R2 the release gate until this preflight passes on CI. The current additive flow deliberately works before credentials exist.

## Credential boundary

`boss-release-r2-env.sh` removes inherited R2 keys before `ci-env.sh` or Bazel runs. It holds overrides in an unexported shell array, otherwise uses the existing `_read_secret` Buildkite lookup. `with_r2_env` exports keys to one release invocation in a subshell, with tracing disabled. It never prints values.

`bin/release` can invoke Bazel through repobin. The wrapper first resolves the actual executable using `bin/release executable-path` without credentials, then runs that executable with the scoped keys. The release tool also removes R2 keys from its GitHub/git child processes. The HTTP client never logs request headers or server error bodies, including on signature failures.

To rotate credentials, create a replacement bucket-scoped token, replace both Buildkite secrets, run the preflight, and revoke the old token after it succeeds. Cloudflare displays the secret only once; replace a lost secret rather than attempting to recover it.

## Publication, retries and retention

`bin/release ship --config tools/boss/release.toml --tag boss-v1.0.123 --asset 'Boss-{version}.zip=/path/to/signed.zip'` stages the existing zip and sidecar format, requires a published GitHub release with matching digests, and uploads each object with a single streaming PUT. Immutable keys include the first 16 hex digits of the zip SHA-256. Existing keys are never overwritten. Uploads retry up to five times with the shared GitHub upload policy: reconnect after 30 seconds without progress or below 1 MB/s, at most 300 seconds per attempt, and at most 120 seconds awaiting a response after sending the body. Progress is logged every 10 seconds. The entire R2 mirror, including retries, metadata and pruning, has a 10-minute deadline; expiry remains a warning in the release job.

HEAD checks size and every returned whole-file checksum through the S3 endpoint, without downloading the zip. Both public objects must also answer HEAD with the expected size. The manifest is then replaced atomically using its S3 ETag (or `If-None-Match: *` on first creation). Conflicts and uncertain results are reconciled by reading again, with at most three writes. A version cannot replace already listed bytes or move the latest version backwards.

The manifest lists at most 20 versions, newest first. Entries with missing objects or a wrong zip size are dropped with a warning. Only after the manifest write does pruning delete unlisted objects, and only if the entire key matches the Boss release layout and its version is no newer than the manifest. Unknown keys are left alone. Pruning failure is a warning and subsequent successful shipments retry cleanup. GitHub releases retain their own copies.

For a failed upload, only re-ship the newest release. An older missed version stays GitHub-only once a newer version is mirrored. The tool checks the manifest before uploading and refuses an unlisted version older than its latest entry; it checks again at publication in case another publisher advanced the manifest. Already listed versions can still be verified idempotently.

The CI staging copy is deleted when the job exits. Download the exact signed zip from its GitHub release with `gh release download boss-v1.0.123 -R spinyfin/mono --pattern Boss-1.0.123.zip --dir /absolute/download/directory`; do not rebuild or resign it. Authenticate `gh` for repository reads. Resolve the executable first with `bin/release executable-path` without R2 credentials. Then run that executable's `ship` command with `BOSS_R2_ACCESS_KEY_ID` and `BOSS_R2_SECRET_ACCESS_KEY` exported only to its process, using the bucket-scoped Object Read & Write token above. Supply `BOSS_R2_ENDPOINT=https://<account-id>.r2.cloudflarestorage.com` unless the endpoint is already configured in `tools/boss/release.toml`; use that config and the downloaded zip's absolute path. Do not export secrets into Bazel or print them in shell tracing.

An existing immutable object must pass verification before the manifest can reference it. For a public HEAD failure, check the custom domain, bucket binding, access rules and negative cache. For a 403, check the token's bucket scope and permissions. If the manifest cannot be updated, inspect the existing version and the latest publication rather than forcing an overwrite.

To withdraw a bad release, prefer publishing a corrected version. If that is impossible, an operator must remove the GitHub release and remove the version from `boss/latest.json` using the S3 endpoint with `If-Match` against its current ETag. Remove the manifest entry before deleting its objects, preserve the schema and remaining entries, and purge the public manifest cache if a custom cache rule was used. Never edit or replace the bytes under an immutable key.
