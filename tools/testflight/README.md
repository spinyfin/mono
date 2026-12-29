# testflight

`testflight` uploads a finished iOS `.ipa` to App Store Connect, waits for the
build to appear, and writes TestFlight "What to Test" notes. It holds none of
the product-specific policy around a release: callers decide whether to
release, how to sign, which build number to use, and what to tag.

The three commands share no state, so a caller can do its own work between
them.

## Commands

### `notes`

Prints plain-text release notes for a commit range, limited to 3,500
characters. Uses the changelog library and fetches full history first if the
checkout is shallow.

```
testflight notes --from <ref> [--to <ref>] [--path <glob>]... \
  [--github-repo owner/name] [--empty-text <text>]
```

`--to` defaults to `HEAD`. `--empty-text` is printed when the range has no
matching commits (the changelog library's `No changes.` placeholder). Repeat
`--path` to union globs.

### `upload`

Uploads a finished `.ipa` with `xcrun altool --upload-app`. With `--validate`
it runs Apple's `--validate-app` first and skips the upload if validation
fails. `altool`'s output is shown as it arrives.

```
testflight upload --ipa app.ipa [--validate]
```

### `finish`

Waits for the build to appear in App Store Connect and writes its `en-US`
"What to Test" text. With `--wait-valid` it also waits for `processingState`
and exits non-zero unless Apple marks the build `VALID`. A second run on the
same build updates the existing `en-US` localization instead of adding
another. Apple's JWTs last 20 minutes; `finish` mints a replacement during a
long wait. A timeout, network failure, HTTP 408, 429 or 5xx is retried.
Polling uses its remaining attempts; app lookup and localization updates
get three attempts with 5- and 10-second backoff. Each localization retry
reads the current entry before writing, including after an uncertain POST
result. Other errors end the command at once.

```
testflight finish --bundle-id org.example.App --build-number 42 \
  --notes-file notes.txt [--wait-valid]
```

## Credentials

All commands that talk to Apple read these three environment variables:

- `APP_STORE_CONNECT_KEY_ID`
- `APP_STORE_CONNECT_ISSUER_ID`
- `APP_STORE_CONNECT_PRIVATE_KEY` (the `.p8` text)

The private key is written to a per-invocation `0600` file and deleted on
exit. `altool --generate-jwt` prints the token on stderr; that stream is never
logged. Curl settings, including the `Authorization` header, go in a `0600`
file passed with `--config`, and curl is run with `-q` so your own `curlrc` is
not loaded.

## Build

```sh
bazel build --remote_download_outputs=toplevel //tools/testflight:testflight
```

`bin/testflight` is the workspace shim. Each `release-v*` GitHub release
includes `testflight-aarch64-apple-darwin` and its checksum.
