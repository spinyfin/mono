"""Expose both real Wasmtime artifacts under pipelined compilation."""

def _pipelined_impl(_settings, _attr):
    return {"@rules_rust//rust/settings:pipelined_compilation": True}

_pipelined = transition(
    implementation = _pipelined_impl,
    inputs = [],
    outputs = ["@rules_rust//rust/settings:pipelined_compilation"],
)

def _impl(ctx):
    dep = ctx.attr.dep[0]
    files = depset(transitive = [dep[DefaultInfo].files, dep[OutputGroupInfo].build_metadata])
    return [DefaultInfo(files = files)]

paired_metadata = rule(
    implementation = _impl,
    attrs = {
        "dep": attr.label(mandatory = True, cfg = _pipelined),
        "_allowlist_function_transition": attr.label(default = "@bazel_tools//tools/allowlists/function_transition_allowlist"),
    },
)
