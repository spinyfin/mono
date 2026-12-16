# Merge state rules

**While a merge is requested, a cause the engine can fix is never handed back to the person.** Merge conflicts and failing checks in the merge queue are the engine's to repair. The person is asked to act only once a durable record says the engine stopped: the request ended, or the repair was declined, failed, or stalled. See `tools/boss/docs/merge-intent.md` and the module doc in `merge_blocking.rs`.

- `engine_owned_next_step` in `merge_blocking.rs` is the one place that decides who acts next under a standing request. Card, popover, review section and status reason text read its result; do not add a second rule to any of them.
- A new blocking state or dequeue reason must be covered by `a_standing_request_never_hands_an_engine_fixable_cause_to_the_person` in `merge_blocking_tests.rs`.
