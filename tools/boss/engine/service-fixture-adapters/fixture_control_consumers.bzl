"""Single source of truth for production packages that can see fixture-control providers."""

_ADAPTER_PKG = "//tools/boss/engine/service-fixture-adapters:__pkg__"

def _pkg_visibility(packages):
    return ["//tools/boss/engine/{}:__pkg__".format(pkg) for pkg in packages] + [_ADAPTER_PKG]

LIVE_WORKER_STATE_CONSUMERS = [
    "app",
    "completion",
    "core",
    "live-status-runtime",
]

DISPATCH_CONSUMERS = [
    "app",
    "core",
]

WORKER_SETTINGS_CONSUMERS = [
    "core",
    "execution-runner",
]

CORE_RUNTIME_CONSUMERS = [
    "app",
    "spoke-adapter",
]

LIVE_WORKER_STATE_VISIBILITY = _pkg_visibility(LIVE_WORKER_STATE_CONSUMERS) + ["//tools/boss/engine/app-fixtures:__pkg__"]
DISPATCH_VISIBILITY = _pkg_visibility(DISPATCH_CONSUMERS)
WORKER_SETTINGS_VISIBILITY = _pkg_visibility(WORKER_SETTINGS_CONSUMERS)
CORE_RUNTIME_VISIBILITY = _pkg_visibility(CORE_RUNTIME_CONSUMERS)

_PROVIDER_PACKAGES = [
    "merge-poller",
    "live-status-runtime",
    "live-worker-state",
    "dispatch",
    "worker-settings",
    "core",
    "rpc-session-queue",
    "execution-contracts",
]

FIXTURE_BOUNDARY_SRC_TARGETS = {
    "merge-poller": "//tools/boss/engine/merge-poller:fixture_boundary_srcs",
    "app": "//tools/boss/engine/app:srcs",
    "completion": "//tools/boss/engine/completion:fixture_boundary_srcs",
    "core": "//tools/boss/engine/core:fixture_boundary_srcs",
    "dispatch": "//tools/boss/engine/dispatch:srcs",
    "execution-contracts": "//tools/boss/engine/execution-contracts:fixture_boundary_srcs",
    "execution-runner": "//tools/boss/engine/execution-runner:fixture_boundary_srcs",
    "live-status-runtime": "//tools/boss/engine/live-status-runtime:fixture_boundary_srcs",
    "live-worker-state": "//tools/boss/engine/live-worker-state:srcs",
    "rpc-session-queue": "//tools/boss/engine/rpc-session-queue:fixture_boundary_srcs",
    "spoke-adapter": "//tools/boss/engine/spoke-adapter:fixture_boundary_srcs",
    "worker-settings": "//tools/boss/engine/worker-settings:srcs",
}

def _unique_sorted(items):
    seen = {}
    for item in items:
        seen[item] = True
    return sorted(seen.keys())

FIXTURE_BOUNDARY_PACKAGES = _unique_sorted(
    _PROVIDER_PACKAGES +
    LIVE_WORKER_STATE_CONSUMERS +
    DISPATCH_CONSUMERS +
    WORKER_SETTINGS_CONSUMERS +
    CORE_RUNTIME_CONSUMERS,
)

# engine_lib consumers live outside engine/* package names passed as argv.
# A new engine_lib visibility entry must also be added here and in
# ENGINE_LIB_CONSUMER_ROOTS in fixture_control_boundary_test.py.
FIXTURE_BOUNDARY_CONSUMER_DATA = [
    "//tools/boss/bossctl:srcs",
    "//tools/boss/cli:srcs",
    "//tools/boss/client:srcs",
    "//tools/boss/engine/spawn-setup-probe:srcs",
]

FIXTURE_BOUNDARY_DATA = [
    FIXTURE_BOUNDARY_SRC_TARGETS[pkg]
    for pkg in FIXTURE_BOUNDARY_PACKAGES
] + FIXTURE_BOUNDARY_CONSUMER_DATA
