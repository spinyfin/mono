# Worker slot identities

`boss_protocol::worker_identity::WorkerSlotIdentity` is a pool plus a positive
`u32` index. Local pools reuse `DispatchPool`; `WorkerSlotPool::Remote` identifies
virtual slots without treating remote hosting as a dispatch policy. Indexes 33,
64, 256 and larger remain distinct across pools. Zero is rejected at construction
and deserialization. This identity is neither a session name nor a persona lease.

## Legacy compatibility

The local layout is defined once, in `tools/boss/worker-slot-layout`. The slot
codec, the engine pool ceilings, the app's generated `WorkerSlotLayout.swift`
and the slot wording in the coordinator instructions all derive from it. Change
the table there, then regenerate the checked-in Swift copy (its up-to-date test
prints the command) and the coordinator prompt fixtures.

The codec freezes the existing numeric layout independently of future capacity:

| Pool             | Legacy slots | Legacy worker IDs                   |
| ---------------- | ------------ | ----------------------------------- |
| Main (lower)     | 1–16         | worker-1 through worker-16          |
| Automation       | 17–24        | auto-worker-1 through auto-worker-8 |
| Review           | 25–40        | review-1 through review-16          |
| Progression      | 41–44        | progression-1 through progression-4 |
| Main (upper)     | 45–60        | worker-17 through worker-32         |
| Main overflow    | 61–68        | worker-33 through worker-40         |
| Main (extension) | 69–136       | worker-41 through worker-108        |
| Remote virtual   | 200–255      | worker-200 through worker-255       |

The main pool ceiling is 100. Main indexes 17–32 were added after the other
ranges were allocated, so they take the first free legacy slots (45–60) rather
than shifting automation, review and progression. Overflow then occupies
slots 61–68 as main indexes 33–40. No existing slot number moved, which keeps
live tmux session names (`boss-{slot}-{short_exec}`), stored worker ids and
post-restart re-adoption valid without a drain or remap. A main `worker-N` id
therefore decodes to slot N for N ≤ 16 and slot N + 28 for N in 17–108.

Remote canonical indexes are 1–56. Zero and slots 137–199 are invalid.
Out-of-range pool ordinals are rejected, not reinterpreted: `worker-109` cannot
mean review index 1, and `auto-worker-9` cannot mean review
index 1. Decimal IDs must have no sign, whitespace or leading zeros.
Canonical identities outside these ranges cannot convert to legacy numbers.

Execution-contracts delegates its conversion helpers to this codec. The existing
infallible formatter retains its signature and panics for invalid legacy slots;
callers handling untrusted data should use the checked protocol methods. Remote
slots are no longer incorrectly formatted as progression workers. Live-worker
session names, numeric wire fields and durable persona leases are unchanged;
the concurrency ceiling is the main pool's 100.

## Staged migration

A slot is still a single byte. The main pool can grow within the unallocated range (137–199) by appending a block to the authoritative layout. A raise beyond that byte follows an ordered migration: consumers first carry the canonical identity internally and use the checked codec at existing numeric boundaries; then storage, wire messages, registry keys, session addressing and UI consumers migrate together with explicit compatibility/version handling; only when those boundaries no longer need a legacy byte can allocation limits be raised. Keep persona leases independent throughout; do not derive names from indexes.
