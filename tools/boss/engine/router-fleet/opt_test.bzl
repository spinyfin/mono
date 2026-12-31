"""Run a test compiled optimized, whatever configuration the caller builds in.

The timing assertions in `tests/perf.rs` compile only without debug assertions,
and CI builds tests in fastbuild, so `perf_test` alone never checks them.
"""

load("//tools/checkleft:opt_transition.bzl", "opt_transition")

def _opt_test_impl(ctx):
    test = ctx.attr.test[0]
    out = ctx.actions.declare_file(ctx.label.name)
    ctx.actions.symlink(
        output = out,
        target_file = test[DefaultInfo].files_to_run.executable,
        is_executable = True,
    )
    providers = [DefaultInfo(executable = out, runfiles = test[DefaultInfo].default_runfiles)]
    if RunEnvironmentInfo in test:
        providers.append(test[RunEnvironmentInfo])
    return providers

opt_test = rule(
    implementation = _opt_test_impl,
    test = True,
    attrs = {
        "test": attr.label(
            mandatory = True,
            executable = True,
            cfg = opt_transition,
        ),
        "_allowlist_function_transition": attr.label(
            default = "@bazel_tools//tools/allowlists/function_transition_allowlist",
        ),
    },
)
