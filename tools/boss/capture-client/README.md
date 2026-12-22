# Portable capture client

`capture_client::Router` owns routing and a durable request-to-host journal. It
uses only capture protocol types and ordinary Rust libraries. It does not read
engine state or launch a GUI. The engine supplies configuration paths and owns
worker authorization; the capture service independently authenticates requests.

Deployment generates this versioned endpoint inventory from the fleet inventory:

```json
{
  "version": 1,
  "hosts": [
    {
      "name": "capture-host",
      "endpoint": "https://capture-host.example:7443",
      "server_name": "capture-host.example",
      "repositories": ["mono"]
    }
  ]
}
```

`ConfigFiles` supplies that document, a PEM client certificate, its PEM private
key, and the service CA. Publish configuration files atomically. Each pending
routing pass reloads inventory and validates local TLS files once before probing
hosts, so a missing or invalid PEM fails immediately rather than looking like
every host is unreachable. Status, watch, cancel and download reload credentials
and trust on each connection. Invalid replacements fail closed. There is no
background health task and no cached channel holding an old identity indefinitely.
Explicit status, watch, cancel and download calls only contact the journaled host.

Health probes have five-second deadlines bounded by the caller's queue deadline.
Required capabilities come from `capture_protocol::plan::required_modes` plus
`capture-api/1`, so fixture and app-reuse plans skip hosts that do not advertise
those modes. Unready, unauthorized, incompatible and profile-mismatched hosts are
excluded. When a request includes an upload, hosts whose advertised
`upload_bytes` or `chunk_bytes` cannot carry it are skipped too. A retryable
upload failure cools that host and tries another eligible host before journaling
`SubmitJob`.

With one slot per host, least busy means idle; ties rotate in inventory order.
Pending requests retry with jittered exponential backoff capped at 3.2 seconds.
An explicit busy rejection allows another compatible host immediately and honors
the rejecting host's retry delay. The admission switch defaults on; consumers
can connect `admission_switch()` to their runtime kill switch. Turning it off
stops new admissions and probes while preserving recovery operations.

SQLite with full synchronous commits records a request's canonical content hash
and destination before `SubmitJob`. A process lock prevents competing writers of
one journal. Status, watch, cancel and download first take that lock so standalone
completion observations can be archived. Only lock contention falls back to
read-only access, allowing the operator binary to inspect a live consumer's journal.
A lost reply is reconciled by UUID on that same host. If that host answers
`GetJob` with `NotFound`, the same request (and upload, if any) is submitted
again to that same host: the server treats identical resubmissions as idempotent.
An unreachable host returns the typed `OutcomeUnknown` error containing the
request ID. Neither a transport error nor a missing lookup allows another host
to run that request: an earlier RPC can still be committing. Replays after client
restart query the original host even if inventory has removed it. Keep the same
journal and request ID when recovering; do not start another request to work
around an unknown outcome. A host that reports it is quarantined after a health
probe did not accept the request: the journal forgets that UUID and another
compatible host is tried. The journal retains up to 10,000 mappings. Terminal
and refused rows older than eight days are dropped on the next admission.
`capture-client archive` drops completed rows immediately (`--older-than-seconds
0`) or after a chosen age. Unresolved mappings are never evicted.

`Upload` takes a validated manifest and explicit paths to frozen file content.
Uploads stream with two buffered chunks of at most 256 KiB and verify file
digests on both ends. A retryable failure on one host is returned to routing so
another eligible host can take the bytes before `SubmitJob`; the admission switch
stops upload retries. The wire protocol does not acknowledge partial upload
offsets. `watch` waits until the caller's deadline for the next event rather than
the five-second unary RPC bound, because the service does not heartbeat idle
streams. HTTP/2 keepalives on the client endpoint detect a dead peer during those
quiet intervals. Watch reconnects from the last successfully delivered cursor and
passes explicit retention gaps to its callback. Callbacks own log retention; the
router does not accumulate logs. `download` resumes from a caller-owned partial
file, checks every chunk's offset and metadata, hashes the complete content, and
syncs verified bytes. The consumer owns path confinement, PNG validation, and
final atomic publication. A digest mismatch resets the partial file before
returning an error.

Request UUIDs are stored and looked up in hyphenated lowercase form, so status,
cancel, watch and download accept the same UUID in uppercase or without hyphens.

Telemetry uses fixed counters and structured tracing for request/host correlation
and verified byte counts. It never logs credentials, environment values or source
bytes. Queue, watch and transfer operations all have caller-owned deadlines.

The `capture-client` operator binary accepts `--inventory`, `--certificate`,
`--private-key`, `--ca`, `--journal`, and `--timeout-seconds`. Its commands are
`submit --repository mono --commit <sha> --plan <plan.json>`, `status <request>`,
`watch <request> --cursor <cursor>`, `cancel <request>`,
`download <request> <artifact> <partial-file>`, and `archive`. `submit` and
`archive` take exclusive ownership of the journal. `status`, `watch`, `cancel`
and `download` prefer writable access and fall back to read-only when a live
consumer owns the journal. Read-only routers reject submission before contacting hosts.
Use a dedicated partial output file for diagnostics. Submission prints
`request_id=` and `deadline_unix_ms=` before contacting hosts. Replaying the
same request passes `--request-id` and `--deadline-unix-ms` from that output so
the content hash matches. `archive --older-than-seconds 0` drops every completed
mapping; unresolved rows stay.

Run `bazel test //tools/boss/capture-client:router_test`. Tests use the real mTLS
service and its durable spool, with controlled runner effects. They provide no
evidence about fleet GUI sessions or deployment. This crate ships inert until a
consumer wires it in and operators provide endpoint inventory and credentials.
