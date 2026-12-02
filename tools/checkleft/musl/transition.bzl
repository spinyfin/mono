"""Starlark platform transition for building checkleft for musl targets."""

def _musl_x86_64_transition_impl(_settings, _attr):
    return {"//command_line_option:platforms": str(Label("//platforms:linux_x86_64_musl"))}

musl_x86_64_transition = transition(
    implementation = _musl_x86_64_transition_impl,
    inputs = [],
    outputs = ["//command_line_option:platforms"],
)

def _musl_binary_impl(ctx):
    # Forward the transitioned binary's output files.
    # Built natively on Linux for x86_64-unknown-linux-musl (the wrapping
    # target is Linux-only via target_compatible_with). Not declared
    # executable: consume it via `bazel build` and pick it up from bazel-bin/.
    bin_info = ctx.attr.binary[0][DefaultInfo]
    return [
        DefaultInfo(
            files = bin_info.files,
        ),
    ]

musl_binary = rule(
    implementation = _musl_binary_impl,
    attrs = {
        "binary": attr.label(
            mandatory = True,
            cfg = musl_x86_64_transition,
        ),
        "_allowlist_function_transition": attr.label(
            default = "@bazel_tools//tools/allowlists/function_transition_allowlist",
        ),
    },
)
