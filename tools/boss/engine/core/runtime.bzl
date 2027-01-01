"""Residual runtime libraries and their shared fixture dependency substitutions."""

load("@mono_crates_rs//boss-engine-runtime:data.bzl", "all_crate_deps")
load("@rules_rust//rust:defs.bzl", "rust_library")
load("//tools/boss/engine/service-fixture-adapters:fixture_control_consumers.bzl", "CORE_RUNTIME_VISIBILITY")
load(":codex_cli_version.bzl", "CODEX_CLI_VERSION")
load(":engine_binary.bzl", "ENGINE_BINARY_BAZEL_RUN_COMMAND", "ENGINE_BINARY_TARGET")

TEST_ALIASES = {
    "//tools/boss/engine/completion": "boss_engine_completion_production",
    "//tools/boss/engine/completion:completion_test_support": "boss_engine_completion",
    "//tools/boss/engine/dispatch": "boss_engine_dispatch_production",
    "//tools/boss/engine/dispatch:dispatch_test_support": "boss_engine_dispatch",
    "//tools/boss/engine/execution-runner": "boss_execution_runner_production",
    "//tools/boss/engine/execution-runner:runner_test_support": "boss_execution_runner",
    "//tools/boss/engine/execution-contracts": "boss_execution_contracts_production",
    "//tools/boss/engine/execution-contracts:execution_contracts_test_support": "boss_execution_contracts",
    "//tools/boss/engine/live-status-runtime": "boss_engine_live_status_runtime_production",
    "//tools/boss/engine/live-status-runtime:live_status_runtime_test_support": "boss_engine_live_status_runtime",
    "//tools/boss/engine/live-worker-state": "boss_engine_live_worker_state_production",
    "//tools/boss/engine/live-worker-state:live_worker_state_test_support": "boss_engine_live_worker_state",
    "//tools/boss/engine/merge-poller": "boss_engine_merge_poller_production",
    "//tools/boss/engine/merge-poller:merge_poller_test_support": "boss_engine_merge_poller",
    "//tools/boss/engine/observation-contracts": "boss_observation_contracts_production",
    "//tools/boss/engine/observation-contracts:observation_contracts_test_support": "boss_observation_contracts",
    "//tools/boss/engine/work-db:work-db": "boss_work_db_production",
    "//tools/boss/engine/work-db:work_db_test_support": "boss_work_db",
    "//tools/boss/engine/spoke-hub": "boss_spoke_hub_production",
    "//tools/boss/engine/spoke-hub:spoke_hub_test_support": "boss_spoke_hub",
    "//tools/boss/engine/deterministic-resolvers": "boss_deterministic_resolvers_production",
    "//tools/boss/engine/deterministic-resolvers:deterministic_resolvers_test_support": "boss_deterministic_resolvers",
}

TEST_SWAPS = [
    "//tools/boss/engine/completion",
    "//tools/boss/engine/dispatch",
    "//tools/boss/engine/execution-contracts",
    "//tools/boss/engine/execution-runner",
    "//tools/boss/engine/live-status-runtime",
    "//tools/boss/engine/live-worker-state",
    "//tools/boss/engine/merge-poller",
    "//tools/boss/engine/observation-contracts",
    "//tools/boss/engine/spoke-hub",
    "//tools/boss/engine/work-db",
    "//tools/boss/engine/deterministic-resolvers",
]

TEST_DEPS = [
    "//tools/boss/engine/completion:completion_test_support",
    "//tools/boss/engine/dispatch:dispatch_test_support",
    "//tools/boss/engine/execution-contracts:execution_contracts_test_support",
    "//tools/boss/engine/execution-runner:runner_test_support",
    "//tools/boss/engine/live-status-runtime:live_status_runtime_test_support",
    "//tools/boss/engine/live-worker-state:live_worker_state_test_support",
    "//tools/boss/engine/merge-poller:merge_poller_test_support",
    "//tools/boss/engine/observation-contracts:observation_contracts_test_support",
    "//tools/boss/engine/spoke-hub:spoke_hub_test_support",
    "//tools/boss/engine/work-db:work_db_test_support",
    "//tools/boss/engine/deterministic-resolvers:deterministic_resolvers_test_support",
]

# progression-network-gate, coordinator-usage and pr-publication are visible only
# to core. Keep
# their direct test wiring here rather than in the shared lists app_test loads:
# app reaches them through runtime_test_support's re-exports, so it needs no
# direct dep.
CORE_TEST_ALIASES = TEST_ALIASES | {
    "//tools/boss/engine/coordinator-thread-lifecycle": "boss_coordinator_thread_lifecycle_production",
    "//tools/boss/engine/coordinator-thread-lifecycle:lifecycle_test_support": "boss_coordinator_thread_lifecycle",
    "//tools/boss/engine/coordinator-usage": "boss_coordinator_usage_production",
    "//tools/boss/engine/coordinator-usage:coordinator_usage_test_support": "boss_coordinator_usage",
    "//tools/boss/engine/worker-settings": "boss_worker_settings_production",
    "//tools/boss/engine/worker-settings:worker_settings_test_support": "boss_worker_settings",
    "//tools/boss/engine/progression-network-gate": "boss_progression_network_gate_production",
    "//tools/boss/engine/progression-network-gate:progression_network_gate_test_support": "boss_progression_network_gate",
    "//tools/boss/engine/pr-publication": "boss_engine_pr_publication_production",
    "//tools/boss/engine/pr-publication:pr_publication_test_support": "boss_engine_pr_publication",
}

CORE_TEST_SWAPS = TEST_SWAPS + [
    "//tools/boss/engine/coordinator-thread-lifecycle",
    "//tools/boss/engine/coordinator-usage",
    "//tools/boss/engine/worker-settings",
    "//tools/boss/engine/progression-network-gate",
    "//tools/boss/engine/pr-publication",
]

CORE_TEST_DEPS = TEST_DEPS + [
    "//tools/boss/engine/execution-fixture-recipes",
    "//tools/boss/engine/coordinator-thread-lifecycle:lifecycle_test_support",
    "//tools/boss/engine/coordinator-usage:coordinator_usage_test_support",
    "//tools/boss/engine/worker-settings:worker_settings_test_support",
    "//tools/boss/engine/progression-network-gate:progression_network_gate_test_support",
    "//tools/boss/engine/pr-publication:pr_publication_test_support",
]

# Production targets that have swapped `*_test_support` variants in the engine
# fixture graph. Mixing a production label into a fixture library or external
# runtime test suite yields distinct Rust crate identities (for example two
# incompatible `WorkDb` types), so `engine_fixture_aliases` rejects them.
def _expanded_production_labels(labels):
    expanded = []
    for label in labels:
        expanded.append(label)
        if ":" not in label:
            pkg_name = label.rsplit("/", 1)[-1]
            expanded.append("{}:{}".format(label, pkg_name))
    return expanded

ENGINE_FIXTURE_FORBIDDEN_PRODUCTION_DEPS = _expanded_production_labels(CORE_TEST_SWAPS) + [
    "//tools/boss/engine/core:runtime",
]

# Single source of truth for fixture-variant crate aliases shared across
# `runtime_test_support`, `engine-test-support`, and independent runtime suites.
ENGINE_FIXTURE_ALIASES = {
    k: v
    for k, v in CORE_TEST_ALIASES.items()
    if not v.endswith("_production")
} | {
    "//tools/boss/engine/core:runtime_test_support": "boss_engine_runtime",
}

def _normalize_core_label(label):
    if label.startswith(":"):
        return "//tools/boss/engine/core" + label
    return label

def engine_fixture_aliases(deps):
    """Validate direct deps against the engine fixture graph and return their aliases.

    Fails at load time if `deps` names any swapped production crate instead of
    its `*_test_support` counterpart.

    Args:
      deps: List of direct Bazel dependency labels for a fixture library or
        independent test suite.

    Returns:
      An alias dict keyed by the exact label strings present in `deps`.
    """
    aliases = {}
    for dep in deps:
        canonical = _normalize_core_label(dep)
        if canonical in ENGINE_FIXTURE_FORBIDDEN_PRODUCTION_DEPS:
            fail(
                "Production target '{}' cannot be mixed into the engine fixture graph; " +
                "use its `*_test_support` counterpart so Rust type identities unify.".format(dep),
            )
        if canonical in ENGINE_FIXTURE_ALIASES:
            aliases[dep] = ENGINE_FIXTURE_ALIASES[canonical]
    return aliases

# App fixture graph: engine swaps plus the RPC/spoke/utility crates app
# compiles against, and the app fixture rlib itself. Independent app suites
# and `app-test-support` share this so WorkDb / session-queue / runtime types
# unify with `:app_test_support`.
APP_TEST_ALIASES = TEST_ALIASES | {
    "//tools/boss/engine/flag-cleanup": "boss_flag_cleanup_production",
    "//tools/boss/engine/flag-cleanup:test_support": "boss_flag_cleanup",
    "//tools/boss/engine/rpc-handler-context": "boss_rpc_handler_context_production",
    "//tools/boss/engine/rpc-handler-context:rpc_handler_context_test_support": "boss_rpc_handler_context",
    "//tools/boss/engine/rpc-read-admission": "boss_rpc_read_admission_production",
    "//tools/boss/engine/rpc-read-admission:test_support": "boss_rpc_read_admission",
    "//tools/boss/engine/rpc-reporting": "boss_rpc_reporting_production",
    "//tools/boss/engine/rpc-reporting:rpc_reporting_test_support": "boss_rpc_reporting",
    "//tools/boss/engine/rpc-session-queue": "boss_rpc_session_queue_production",
    "//tools/boss/engine/rpc-session-queue:test_support": "boss_rpc_session_queue",
    "//tools/boss/engine/coordinator-thread-reconciler": "boss_coordinator_thread_reconciler_production",
    "//tools/boss/engine/coordinator-thread-reconciler:reconciler_test_support": "boss_coordinator_thread_reconciler",
    "//tools/boss/engine/coordinator-threads-cli": "boss_coordinator_threads_cli_production",
    "//tools/boss/engine/coordinator-threads-cli:cli_test_support": "boss_coordinator_threads_cli",
    "//tools/boss/engine/rpc-work-catalog": "boss_rpc_work_catalog_production",
    "//tools/boss/engine/rpc-work-catalog:rpc_work_catalog_test_support": "boss_rpc_work_catalog",
    "//tools/boss/engine/spoke-adapter": "boss_spoke_adapter_production",
    "//tools/boss/engine/spoke-adapter:spoke_adapter_test_support": "boss_spoke_adapter",
    "//tools/boss/engine/research-workspace": "boss_engine_research_workspace_production",
    "//tools/boss/engine/research-workspace:research_workspace_test_support": "boss_engine_research_workspace",
    "//tools/boss/engine/core:runtime": "boss_engine_runtime_production",
    "//tools/boss/engine/core:runtime_test_support": "boss_engine_runtime",
    "//tools/boss/engine/utility-usage": "boss_engine_utility_usage_production",
    "//tools/boss/engine/utility-usage:utility_usage_test_support": "boss_engine_utility_usage",
}

APP_TEST_SWAPS = TEST_SWAPS + [
    "//tools/boss/engine/flag-cleanup",
    "//tools/boss/engine/rpc-handler-context",
    "//tools/boss/engine/rpc-read-admission",
    "//tools/boss/engine/rpc-reporting",
    "//tools/boss/engine/rpc-session-queue",
    "//tools/boss/engine/rpc-work-catalog",
    "//tools/boss/engine/spoke-adapter",
    "//tools/boss/engine/research-workspace",
    "//tools/boss/engine/coordinator-thread-reconciler",
    "//tools/boss/engine/coordinator-threads-cli",
    "//tools/boss/engine/utility-usage",
]

APP_TEST_DEPS = TEST_DEPS + [
    "//tools/boss/engine/flag-cleanup:test_support",
    "//tools/boss/engine/rpc-handler-context:rpc_handler_context_test_support",
    "//tools/boss/engine/rpc-read-admission:test_support",
    "//tools/boss/engine/rpc-reporting:rpc_reporting_test_support",
    "//tools/boss/engine/rpc-session-queue:test_support",
    "//tools/boss/engine/rpc-work-catalog:rpc_work_catalog_test_support",
    "//tools/boss/engine/spoke-adapter:spoke_adapter_test_support",
    "//tools/boss/engine/research-workspace:research_workspace_test_support",
    "//tools/boss/engine/coordinator-thread-reconciler:reconciler_test_support",
    "//tools/boss/engine/coordinator-threads-cli:cli_test_support",
    "//tools/boss/engine/utility-usage:utility_usage_test_support",
    "//tools/boss/engine/core:runtime_test_support",
]

APP_FIXTURE_FORBIDDEN_PRODUCTION_DEPS = ENGINE_FIXTURE_FORBIDDEN_PRODUCTION_DEPS + _expanded_production_labels(APP_TEST_SWAPS) + [
    "//tools/boss/engine/app",
    "//tools/boss/engine/app:app",
]

APP_FIXTURE_ALIASES = {
    k: v
    for k, v in APP_TEST_ALIASES.items()
    if not v.endswith("_production")
} | {
    "//tools/boss/engine/app:app_test_support": "boss_engine_app",
}

def app_fixture_aliases(deps):
    """Validate direct deps against the app fixture graph and return their aliases.

    Fails at load time if `deps` names any swapped production crate instead of
    its `*_test_support` counterpart, or the production app library.

    Args:
      deps: List of direct Bazel dependency labels for a fixture library or
        independent test suite.

    Returns:
      An alias dict keyed by the exact label strings present in `deps`.
    """
    aliases = {}
    for dep in deps:
        canonical = _normalize_core_label(dep)
        if canonical in APP_FIXTURE_FORBIDDEN_PRODUCTION_DEPS:
            fail(
                "Production target '{}' cannot be mixed into the app fixture graph; " +
                "use its `*_test_support` counterpart so Rust type identities unify.".format(dep),
            )
        if canonical in APP_FIXTURE_ALIASES:
            aliases[dep] = APP_FIXTURE_ALIASES[canonical]
    return aliases

def runtime_libraries():
    """Declare production runtime and its test-only fixture variant in core."""
    attrs = dict(
        srcs = native.glob(
            ["src/**/*.rs"],
            # Keep the library in lockstep with the module tree: a hand-maintained
            # explicit list silently drifts when a new `mod` file is added (it is
            # then absent from rustc's inputs -> E0583). Every other boss crate globs.
            exclude = [
                # Crate root of the `engine` rust_binary in `core/BUILD.bazel`, not the library.
                "src/main.rs",
                "src/facade.rs",
            ],
        ),
        compile_data = native.glob([
            "src/bg_coordinator/testdata/*.jsonl",
            "src/coordinator_tmux/fixtures/*.json",
        ]) + [
            "src/bg_coordinator/card_writing.md",
            "src/bg_coordinator/classification_rules.md",
            "src/bg_coordinator/guard.py",
            "src/coordinator_tmux/coordinator_permissions.json",
            "src/coordinator_tmux/codex_external_writes.py",
            "//tools/boss/event-shim:src/main.rs",
            "//tools/boss/engine/driver:agy_blocked_marker_capture",
            "//tools/boss/engine/driver:agy_claude_sonnet_capture",
            "//tools/boss/engine/driver:agy_claude_opus_capture",
            "//tools/boss/engine/driver:kiro_acceptance_lifecycle",
            "//tools/boss/engine/driver:kiro_acceptance_permissions",
            "//tools/boss/engine/driver:kiro_throttle_turn_end_requests",
            "//tools/boss/engine/driver:kiro_throttle_turn_end_credits",
            "//tools/boss/engine/run-cost-capture:kiro_credit_fixture",
            "remote/boss-remote-run.sh",
            # Read by boss_construct_scan.rs's self-test to assert the CHECKS.yaml
            # boss-ism pattern stays byte-identical to BOSS_ID_RE.
            "//:CHECKS.yaml",
            # Reference-driver conformance goldens — include_str!'d from
            # src/conformance/claude_goldens.rs.
            "src/conformance/goldens/settings_standard.json.golden",
            "src/conformance/goldens/claude_md_standard_slim.md.golden",
            # Planner parser regressions read these live docs directly so their
            # expectations cannot drift from the source of truth.
            "//tools/boss/docs:operator_forced_dispatch_design_doc",
            "//tools/boss/docs:engine_app_rpc_design_doc",
        ],
        crate_name = "boss_engine_runtime",
        crate_root = "src/lib.rs",
        edition = "2024",
        rustc_env = {
            "BOSS_EVENT_SHIM_SOURCE": "$(execpath //tools/boss/event-shim:src/main.rs)",
            # Native conformance captures are shared by all core test variants.
            "AGY_BLOCKED_MARKER_CAPTURE": "$(execpath //tools/boss/engine/driver:agy_blocked_marker_capture)",
            "AGY_CLAUDE_SONNET_CAPTURE": "$(execpath //tools/boss/engine/driver:agy_claude_sonnet_capture)",
            "AGY_CLAUDE_OPUS_CAPTURE": "$(execpath //tools/boss/engine/driver:agy_claude_opus_capture)",
            "KIRO_ACCEPTANCE_LIFECYCLE": "$(execpath //tools/boss/engine/driver:kiro_acceptance_lifecycle)",
            "KIRO_ACCEPTANCE_PERMISSIONS": "$(execpath //tools/boss/engine/driver:kiro_acceptance_permissions)",
            "KIRO_ACCEPTANCE_CREDITS": "$(execpath //tools/boss/engine/run-cost-capture:kiro_credit_fixture)",
            "KIRO_THROTTLE_TURN_END_REQUESTS": "$(execpath //tools/boss/engine/driver:kiro_throttle_turn_end_requests)",
            "KIRO_THROTTLE_TURN_END_CREDITS": "$(execpath //tools/boss/engine/driver:kiro_throttle_turn_end_credits)",
            # Absolute path to the root CHECKS.yaml, read by
            # boss_construct_scan.rs's self-test via include_str!(env!(...)). A
            # plain relative include_str! can't cross this package boundary: the
            # source file's compile-time path is rooted under bazel-out, not the
            # real source tree, so `../../../CHECKS.yaml` doesn't resolve there.
            "BOSS_CHECKS_YAML": "$(execpath //:CHECKS.yaml)",
            # Absolute path to the real operator-forced-dispatch design doc, read
            # by the planner breakdown-authority regression test via
            # include_str!(env!(...)) — same cross-package-boundary reason as
            # BOSS_CHECKS_YAML above. Keeps the test reading the source of truth
            # instead of a testdata copy that can silently drift.
            "BOSS_OPERATOR_FORCED_DISPATCH_DESIGN_DOC": "$(execpath //tools/boss/docs:operator_forced_dispatch_design_doc)",
            # Absolute path to a live design doc with bold-bullet breakdown
            # entries, read by the planner parser regression test.
            "BOSS_ENGINE_APP_RPC_DESIGN_DOC": "$(execpath //tools/boss/docs:engine_app_rpc_design_doc)",
            # Canonical `bazel run` command for the engine target, so worker-facing
            # guidance (worker_prompt.rs, agent_launch_guard.rs) can't drift from
            # the real target label the way the pre-split `//tools/boss/engine:engine`
            # string did.
            "BOSS_ENGINE_BAZEL_RUN_COMMAND": ENGINE_BINARY_BAZEL_RUN_COMMAND,
            "BOSS_ENGINE_BAZEL_TARGET": ENGINE_BINARY_TARGET,
            # Same source of truth as the codex_test_* http_archive stanzas in
            # MODULE.bazel and the driver's config-compatibility test, so
            # PINNED_CODEX_CLI_VERSION can never drift from the release the
            # driver's test binaries are fetched from.
            "CODEX_CLI_VERSION": CODEX_CLI_VERSION,
        },
        visibility = CORE_RUNTIME_VISIBILITY,
        deps = [
            "//lib/rust/bazel_support",
            "//tools/boss/engine/execution-runner",
            "//tools/boss/engine/worker-settings",
            "//tools/boss/engine/host-execution",
            "//tools/boss/engine/execution-contracts",
            "//tools/boss/engine/observation-contracts",
            "//lib/rust/git_utils",
            # NOT "//tools/boss/build-provenance" and NOT "//tools/boss/build-info":
            # those crates' generated source embeds the commit sha / tag-derived
            # version, so they change on every commit or every boss-v* tag. They
            # are linked only by the `engine` rust_binary targets in
            # `core/BUILD.bazel`, which hand the values to
            # `build_info::install_provenance` at startup. See
            # bazel-forbidden-deps checkleft rules
            # `stamped-leaves-not-in-libraries-or-tests` and
            # `engine-binary-links-stamped-leaves`.
            "//tools/boss/backoff",
            "//tools/boss/claude_client",
            "//tools/boss/codex_auth",
            "//tools/boss/command-runner",
            "//tools/boss/comment_anchor",
            "//tools/boss/engine/attachments",
            "//tools/boss/engine/automation-schedule",
            "//tools/boss/engine/ci-log-reader",
            "//tools/boss/engine/codex-hook-trust",
            "//tools/boss/engine/codex-rollout",
            "//tools/boss/engine/comment-classifier",
            "//tools/boss/engine/merge-intent-review",
            "//tools/boss/engine/merge-intent-review-runner",
            "//tools/boss/engine/completion",
            "//tools/boss/engine/conflict-diagnosis",
            "//tools/boss/engine/shell-guard",
            "//tools/boss/engine/cost-pricing",
            "//tools/boss/engine/cost-report",
            "//tools/boss/engine/coordinator-chat",
            "//tools/boss/engine/coordinator-instances",
            "//tools/boss/engine/coordinator-prompt",
            "//tools/boss/engine/coordinator-thread-lifecycle",
            "//tools/boss/engine/coordinator-usage",
            "//tools/boss/engine/design-docs",
            "//tools/boss/engine/deterministic-resolvers",
            "//tools/boss/engine/dispatch",
            "//tools/boss/engine/dispatch-events",
            "//tools/boss/engine/dispatch-reader",
            "//tools/boss/engine/driver",
            "//tools/boss/engine/acp-worker",
            "//tools/boss/engine/driver-quota",
            "//tools/boss/engine/editorial",
            "//tools/boss/engine/effort",
            "//tools/boss/engine/event-bus",
            "//tools/boss/engine/feature-flags",
            "//tools/boss/engine/gh-invocation",
            "//tools/boss/engine/host-load",
            "//tools/boss/engine/host-suspension",
            "//tools/boss/engine/host-enrollment",
            "//tools/boss/engine/live-worker-state",
            "//tools/boss/engine/driver-home-retention",
            "//tools/boss/engine/live-status-redact",
            "//tools/boss/engine/live-status-runtime",
            "//tools/boss/engine/merge-freshness",
            "//tools/boss/engine/merge-poller",
            "//tools/boss/engine/metrics",
            "//tools/boss/engine/network-verification",
            "//tools/boss/engine/offsite-backup",
            "//tools/boss/engine/planner-validation",
            "//tools/boss/engine/pr-review",
            "//tools/boss/engine/pr-review-sources",
            "//tools/boss/engine/pr-template",
            "//tools/boss/engine/progression-network-gate",
            "//tools/boss/engine/pr-publication",
            "//tools/boss/engine/recovery",
            "//tools/boss/engine/settings",
            "//tools/boss/engine/review-guide",
            "//tools/boss/engine/review-guide-workspace",
            "//tools/boss/engine/run-cost-capture",
            "//tools/boss/engine/spoke-hub",
            "//tools/boss/engine/ssh-transport",
            "//tools/boss/engine/stdout-progress",
            "//tools/boss/engine/storage-values",
            "//tools/boss/engine/usage-report",
            "//tools/boss/engine/structured-call",
            "//tools/boss/engine/structured-output",
            "//tools/boss/engine/task-scope",
            "//tools/boss/engine/timer-wheel",
            "//tools/boss/engine/transcript-markdown:transcript_markdown",
            "//tools/boss/engine/transcript-tail",
            "//tools/boss/engine/transient-error",
            "//tools/boss/engine/utility-model",
            "//tools/boss/engine/tmux-preflight",
            "//tools/boss/engine/utils",
            "//tools/boss/engine/worker-bin",
            "//tools/boss/engine/work-db",
            "//tools/boss/gh_telemetry",
            "//tools/boss/github",
            "//tools/boss/github_tracker",
            "//tools/boss/log-files",
            "//tools/boss/protocol",
            "//tools/boss/protocol-spoke",
            "//tools/boss/tmux",
            "//tools/boss/worker-processes",
        ] + all_crate_deps(normal = True, cargo_only = True),
    )
    rust_library(name = "runtime", **attrs)
    fixture_deps = [d for d in attrs["deps"] if d not in CORE_TEST_SWAPS] + CORE_TEST_DEPS + [
        "@mono_crates_rs//tempfile",
    ]
    fixture_attrs = dict(attrs)
    fixture_attrs.update(
        testonly = True,
        aliases = engine_fixture_aliases(fixture_deps),
        crate_features = ["test-support"],
        crate_name = "boss_engine_runtime_test_support",
        visibility = [
            "//tools/boss/engine/app:__pkg__",
            "//tools/boss/engine/app-fixtures:__pkg__",
            "//tools/boss/engine/app-test-support:__pkg__",
            "//tools/boss/engine/engine-test-support:__pkg__",
            "//tools/boss/engine/spoke-adapter:__pkg__",
        ],
        deps = fixture_deps,
    )
    rust_library(name = "runtime_test_support", **fixture_attrs)
