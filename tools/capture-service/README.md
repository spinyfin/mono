# Capture service

Independent `capture.v1` gRPC transport and versioned JSON plans. There are no
Boss engine or spoke dependencies. The protocol uses the shared Bazel
prost/tonic toolchain; generated Rust is not checked in.

A service whose configuration has no `runner` block cannot execute jobs. Health
is authenticated and reports `ready = false` and an unavailable slot, every job
RPC authenticates first and then returns `UNAVAILABLE`, and no source bytes are
persisted. With a `runner` block it runs one job at a time through
[`capture-runner`](runner/README.md). Health advertises only the capture modes
the installed runner reports, currently `app-produced-capture/1`, so a plan that
needs window capture is refused. No fleet installation or engine routing is
enabled by this binary.

## Operator configuration

Provision a distinct server certificate with an exact DNS SAN per host, plus
a capture-specific client CA bundle. Client certificates need TLS client-auth
usage and exactly one `urn:capture:client:<identity>` URI SAN. The URI prefix
encodes the capture-client role; the configuration explicitly allows identities.
The CA signing key belongs only in the protected deployment system.

Example service configuration (paths must be absolute):

```json
{
  "hostname": "capture-host.example.internal",
  "cert": "/protected/capture/server.pem",
  "key": "/protected/capture/server-key.pem",
  "client_ca": "/protected/capture/client-ca.pem",
  "allowed_identities": ["urn:capture:client:engine"]
}
```

To execute jobs, add a `runner` block. All paths must be absolute, and
`<service_root>/cube` must already hold the dedicated Cube pool described in the
[runner notes](runner/README.md). `metrics_dir` is optional.

```json
"runner": {
  "service_root": "/var/tmp/capture-service",
  "runner": "/opt/capture/capture-runner",
  "cube": "/opt/capture/cube",
  "bazel": "/opt/homebrew/bin/bazel",
  "jj": "/opt/homebrew/bin/jj",
  "metrics_dir": "/var/lib/node_exporter/textfile"
}
```

SIGHUP reloads certificates and identities only; restart the service to change
the `runner` block.

Keep configuration and credentials outside leased workspaces, logs and
artifact archives. The private key must have owner-only permissions. The
deployment account must also restrict configuration writes to the operator.
Start the installed binary with:

```sh
capture-service serve --listen 0.0.0.0:7443 --config /protected/capture/config.json
capture-service diagnose --endpoint https://capture-host.example.internal:7443 \
  --server-name capture-host.example.internal --ca /protected/capture/server-ca.pem \
  --cert /protected/capture/client.pem --key /protected/capture/client-key.pem \
  --plan-version 1 --require plan-validation/1
```

The diagnostic prints health and exits nonzero for unreachable, unauthenticated,
incompatible or not-ready hosts. It does not launch a GUI or run a canary.

For rotation, provision new leaf files at distinct protected paths, include both
old and new roots during the overlap, atomically replace the configuration, and
send SIGHUP to the service PID. A complete replacement is validated before it
becomes visible; a malformed replacement retains the previous configuration and
prints a diagnostic. New connections use the replacement server certificate.
Every RPC, including those on existing connections, revalidates the client chain,
expiry, role and identity against the current policy. Remove an identity to revoke
it. After clients rotate, remove the old trust root and reload again. Existing
connections are not dropped by reload. Operators should monitor certificate
expiry before rotation; startup refuses expired or wrongly named server leaves.

## Jobs

`SubmitJob` claims the single host slot before any effect and keeps it through
verified cleanup. While it is held, another submission fails with
`RESOURCE_EXHAUSTED` and a `grpc-retry-pushback-ms` delay; nothing is queued. The
acceptance record is keyed by client identity and request UUID, so resubmitting
the identical request returns the original job, and different content under the
same UUID is `ALREADY_EXISTS`. Records survive restarts and are forgotten after
the advertised idempotency window.

A job moves through accepted, preparing, building, capturing and cleaning to
succeeded, failed or cancelled. It succeeds only if every declared PNG exists and
cleanup was verified. A job whose supervisor died is reported as recovering while
the watchdog cleans up. Unverified cleanup quarantines the host, which refuses
new work until an operator repairs it as the runner notes describe.

`WatchJob` events carry an increasing cursor; resume with `after_cursor`. Old log
output is dropped beyond the log limit, and `first_available_cursor` then exceeds
the next cursor the client expected. `ReadArtifact` takes a manifest name and a
byte offset; verify the result against the manifest's size and SHA-256.

`UploadSource` takes a manifest of changed files, relative symlinks and deletions
against a full commit SHA, followed by file content in manifest order. It returns
a handle only after verifying every digest. Version-control metadata, submodules,
escaping links and case-colliding paths are rejected.

Health advertises the byte, time and retention limits. A plan state may run for
at most two minutes and the whole capture phase for ten. With `metrics_dir` set,
the service writes `capture_service.prom` there.

## Plans and compatibility

`CapturePlan::decode` checks a bounded JSON document before use. Version 1 has
strict fields: unknown fields or versions are rejected instead of silently
ignoring execution instructions. Protobuf fields evolve additively and never
reuse numbers; absent negotiation results are not considered compatible.

Commands use an explicit workspace/artifact executable, argument vector and
workspace-relative working directory. Literal arguments remain literal, including
shell metacharacters. Service paths and fixture sockets use tagged references.
Only `LANG`, `LC_ALL` and `TZ` may be supplied in command environments. The runner
must start from an empty environment plus its own safe defaults and inject its
private sockets and service-control values itself. Bazel options are restricted
to positive `--jobs` and `--compilation_mode`; plans cannot override caching,
execution configuration or action environments.

Artifact mappings name a build target, kind and relative output path. States
declare an output PNG and positive timeout. App-produced capture requires
successful process exit; window capture requires a repository driver, control-pipe
readiness and an explicit window selector. Later window states may reuse the
preceding app. Lexical path validation is only the protocol boundary: a runner
must also enforce effective limits and resolve symlinks beneath job-owned roots.

## Validation

```sh
bazel test //tools/capture-service/...
```

The job tests run the real journal, cleanup and watchdog with the machine effects
faked, plus one pass through the real runner binary with a Cube that refuses the
lease. No test builds or launches an app.

The transport tests mint ephemeral CAs and run real TLS and HTTP/2 on loopback,
including certificate failures, role and identity policy, trust reload on an
existing connection, negotiation and all job RPCs on a host without a runner. Compatibility
tests use historical wire bytes and exercise strict plan validation.
