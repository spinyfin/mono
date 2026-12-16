# Capture service

Independent `capture.v1` gRPC transport and versioned JSON plans. There are no
Boss engine or spoke dependencies. The protocol uses the shared Bazel
prost/tonic toolchain; generated Rust is not checked in.

This service cannot execute jobs yet. Health is authenticated and reports
`ready = false`, an unavailable slot, no render profile and zero runner limits.
Every job RPC authenticates first, then returns `UNAVAILABLE` with the reason
`durable capture runner is not connected`. No source bytes are persisted.
`capture-api/1` and `plan-validation/1` describe protocol support, not GUI
capabilities. Capture modes must not be advertised until a runner can execute
them. No fleet installation or engine routing is enabled by this binary.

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
bazel test //tools/capture-service:transport_test //tools/capture-service/protocol:compat_test
```

The transport tests mint ephemeral CAs and run real TLS and HTTP/2 on loopback,
including certificate failures, role and identity policy, trust reload on an
existing connection, negotiation and all unavailable job RPCs. Compatibility
tests use historical wire bytes and exercise strict plan validation.
