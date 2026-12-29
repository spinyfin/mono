# Boss client protocol

This crate owns the `boss.client.v1` protobuf contract for network clients.
It depends on neither the engine nor the hub/spoke protocol. The schemas define
three focused services: session/pairing, coordinator chat, and board
projections for Ready and Working (plus capability-gated review-guide reads and
Merge When Ready requests). Every RPC is unary or server-streaming so
future gRPC-Web clients can use the same contract.

Bazel's `proto_library` and `rust_prost_library` generate messages and tonic
client/server stubs using the registered
`//third_party/prost:prost_toolchain`. The library re-exports them under `v1`.
Cargo records dependencies only; there is no Cargo build script. Target
visibility stays private until a concrete consumer is added.

## Connection and request contract

After pinned TLS pairing, authenticate with the paired-device bearer token.
Call `SessionService.Handshake` and send the selected epoch in
`x-boss-wire-epoch` metadata on subsequent calls. Epoch 1 survives all additive
releases. The handshake returns actual server capabilities, allowing clients to
hide optional affordances unavailable on an older server. No common epoch yields
a typed rejection with an upgrade message. Bootstrap field tags 1–15, including
reserved gaps, are frozen permanently across epochs.

`BoardService.GetReviewGuide` and the optional `WorkItem.review_guide` summary
are advertised as handshake capability `review-guide/1`. An older engine omits
the capability; a new client then keeps the brief as the detail-screen lead.
An older client ignores the field and never calls the RPC. The markdown body
is fetched only when a detail screen opens; it is not on the Navigator stream.

`GetReviewGuide` is unary and returns typed `ReviewGuideState` plus an optional
guide sub-message. Ordinary none / generating / failed cases are successful
replies with `guide` unset; `NOT_FOUND` is only for an unknown or non-task
work item. Markdown larger than 3 MiB is refused with `RESOURCE_EXHAUSTED` so
the whole reply fits in the 4 MiB tonic/iOS default receive size. An oversized
guide is never truncated. Phone clients call `GetReviewGuideStream`, which
delivers the same envelope in chunks so a guide above that bound arrives whole.
Older engines that lack the stream still serve unary `GetReviewGuide`. Live
findings travel on the response, not on the summary.

`BoardService.MergeWhenReady` and `NavigatorCard.merge` (`WorkItemMerge`) are
advertised as handshake capability `merge-when-ready/1`. Without the capability
clients hide the Merge When Ready control. `NavigatorCard.merge` carries typed
`MergeState` (`NONE`, `REQUESTED`, `WAITING` with `MergeWaitReason`,
`IN_QUEUE`, `MERGED`, `DROPPED_OUT` with `MergeDropReason`), `can_merge`,
`pr_head_sha`, `MergeRefusalReason`, and plain-language detail so clients never
derive eligibility from CI, review, or PR fields. `MergeWhenReady` requires
`work_item_id`, caller-scoped `client_request_id`, and `expected_head_sha`,
resolves revisions to their chain root, and returns distinct typed
`MergeOutcome` values (`ACCEPTED`, `ALREADY_REQUESTED`, `ALREADY_MERGED`, or
`REFUSED` with `MergeRefusalReason`). Identical retries with the same
`client_request_id` return the original result, reusing a key for a different
item or head returns `ALREADY_EXISTS`, and `NOT_FOUND` is reserved for an
unknown or non-task work item.

Call `Validate::validate` before using decoded requests. Validation checks
required identities, epoch ranges, cursors, supported board filters, retry keys
and image source structure. It deliberately does not authenticate, authorize,
decode images, impose unmeasured quotas, or enforce storage transactions.
The server must perform those checks, bind uploaded image ids to the caller and
instance, sniff image contents, and never interpret display filenames as paths.

Persist `SendMessage.client_message_id` before acknowledging a send. Identical
retries within the device/instance scope return the original result, including
across a generation change; reusing the key with different content returns
`ALREADY_EXISTS`. Image uploads use the same rule with `client_upload_id`.
Permission answers are first-responder-wins within a generation; a later answer to
an already answered request returns `ALREADY_EXISTS`, while a stale generation or
a request cancelled without an answer returns `FAILED_PRECONDITION`. Recreation
compares the expected generation before replacing the instance.

Stop with `StopTurn`. It returns the queued operator messages it withdrew so the
composer can restore them, and releases their `client_message_id` for resend.
`CancelTurn` returns no drafts, so it refuses with `FAILED_PRECONDITION` when a
queued operator message would be withdrawn.

`ListHistory` filters by instance, product, both or neither. History item ids are
unique only within a session.

## Stream recovery

A cursor consists of an opaque epoch id and a sequence. Chat uses generation id
and journal sequence; board uses process projection epoch and product revision.
A cold start emits an atomic snapshot, then a caught-up watermark, then live
changes. A valid resume replays missing changes before caught-up. An expired
cursor or changed epoch emits an authoritative replacement snapshot with a reset
reason. Board cursors are bound to the exact product/section filter; changing
the filter requires a cold start.

Chat snapshots contain items, connection state and the redacted in-progress
message. A resume also supplies current state and, in an `in_progress` frame, any
streaming text before caught-up (a snapshot is always a valid fallback). Clients
discard partial text that a resume does not send again. Items upsert by id and sort by creation sequence.
Text deltas carry UTF-8 byte offsets; an offset mismatch reopens the stream from
the last durable item cursor. Board deltas apply atomically only when
`base_seq` matches the local revision. Removals include cards leaving the filter.
Engine-status frames each replace the entire previous status.

Unknown response enum numbers and oneof payloads are nonfatal. Render unknown
chat items as unsupported activity rows; never interpret an absent handshake
outcome as success. Prost skips unknown fields and does not preserve them through
re-encoding; retain original bytes when a later reader needs them.

## Evolution and verification

Root `CHECKS.yaml` gates these schemas with `proto/breaking`. Never reuse tags,
change existing field types/cardinality, or rename/remove messages or RPCs.
Removed fields and enum values must reserve both their number and name.
Enums start with an unspecified zero. Add optional fields without increasing
the epoch. A whole new operation needs no handshake capability — an older engine
answers `UNIMPLEMENTED`, which distinguishes a missing operation without an
extra round trip; a change in what an existing operation accepts or returns
must be capability-gated.

Operator-only schemas (such as `work_catalog.proto`) live in a separate
`client_operator_v1_proto` library in `BUILD.bazel`, exposed to Rust as
`protocol-client-operator`, so the iOS Swift bundle only compiles the phone
client services in `client_v1_proto`.

Run `bazel test //tools/boss/protocol-client/...`. Descriptor tests check proto3,
versioned packages, enum defaults, bootstrap reservations and gRPC-Web-compatible
RPC shapes. Wire tests exercise additive fields in both directions, unknown
enum/oneof values, timestamp presence and epoch skew. Request tests cover
malformed sends, image uploads, cursor recovery inputs and generation guards.

This is a contract library and opens no network listener or background activity.
Runtime services and authorization must be implemented by consumers before the
contracts can serve client traffic.
