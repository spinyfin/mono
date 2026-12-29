"""Opt-in for compiler profiling of Rust test and binary targets."""

# rustc accepts `-Ztime-passes` and `-Zself-profile` on a stable toolchain only
# when RUSTC_BOOTSTRAP is set. Library targets already have it, because
# pipelined compilation needs it for its metadata action. Test and binary
# targets do not, so one that should be profiled passes this as `rustc_env`.
# Outside a profile build it is empty and the action key does not change.
RUSTC_PROFILE_ENV = select({
    "//tools/rustc-profile:is_enabled": {"RUSTC_BOOTSTRAP": "1"},
    "//conditions:default": {},
})

# rules_rust adds `-Zself-profile` to a target only when the target names the
# setting that carries the request. The setting is empty outside a profile
# build, and then the target's action is unchanged.
RUSTC_SELF_PROFILE_EVENTS = "@rules_rust//rust/settings:zself_profile_events"
