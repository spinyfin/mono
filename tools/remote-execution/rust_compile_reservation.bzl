"""CPU reservation for the few largest Rust compiles on remote-execution workers.

Every remote action counts as one slot on the worker that runs it, however many
threads it uses. A handful of Rust compiles (the engine's test binaries and its
runtime library) use many threads for minutes, and on a busy host they share
the CPUs with a full complement of other actions. Asking for several CPUs makes
the scheduler reserve that many of the worker's `cpu_count` units for the
compile.

`cpu_count` is a `minimum` property (tools/remote-execution/nativelink/hub.json5):
a worker is offered the action only while it has at least that many units left,
and the units come back when the action finishes. Each worker advertises its
slot count as `cpu_count`, so the value below must stay at or under what the
workers of every operating system offer: an action that asks for more than any
worker has fails after `unsatisfiable_action_timeout_s`. Because it is a
minimum, a value above 2 also keeps the action off `diziet` (2 slots), and a
value above 3 off `zoologist` (3 slots). tools/remote-execution/tests/
rust_compile_reservation_test.py checks the value against tools/remote-execution/nativelink/
release/hosts.json.

The property is ignored by local execution, so a local build is unchanged. It
is part of the action's cache key, so each action that carries it re-executes
once when the value is introduced or changed.

See tools/remote-execution/README.md, "Reserving CPUs for the largest Rust
compiles", for what was measured, which targets carry the reservation and why,
and how to roll it back.
"""

# CPUs reserved by each large Rust compile. A string, because exec_properties
# values are strings.
LARGE_RUST_COMPILE_CPUS = "4"

# For a rust_library: reserves CPUs for its compile actions (Rustc and
# RustcMetadata).
LARGE_RUST_COMPILE_EXEC_PROPERTIES = {"cpu_count": LARGE_RUST_COMPILE_CPUS}

# For a rust_test. A property without a prefix applies to every exec group of
# the target, so on its own it would also reserve CPUs for each test shard (the
# TestRunner actions). Naming the `test` exec group overrides the inherited
# value, so the shards are not held to the 4-CPU reservation and stay eligible on
# every worker, and leaves the compile reserved.
LARGE_RUST_TEST_COMPILE_EXEC_PROPERTIES = LARGE_RUST_COMPILE_EXEC_PROPERTIES | {
    "test.cpu_count": "1",
}
