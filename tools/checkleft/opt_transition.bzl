"""Starlark transition to build checkleft optimized while preserving the caller's top-level config.

`checkleft_opt_config_test` asserts that under a fastbuild + pipelined top-level
config the wrapped `:checkleft` still compiles with `compilation_mode=opt` and
`pipelined_compilation=False`.
"""

_PIPELINED_COMPILATION = str(Label("@rules_rust//rust/settings:pipelined_compilation"))

def _opt_transition_impl(_settings, _attr):
    return {
        "//command_line_option:compilation_mode": "opt",
        _PIPELINED_COMPILATION: False,
    }

opt_transition = transition(
    implementation = _opt_transition_impl,
    inputs = [],
    outputs = [
        "//command_line_option:compilation_mode",
        _PIPELINED_COMPILATION,
    ],
)

def _opt_binary_impl(ctx):
    binary = ctx.attr.binary[0]
    src = binary[DefaultInfo].files_to_run.executable
    out = ctx.actions.declare_file(ctx.label.name)

    # Repobin downloads top-level outputs before executing them. A symlink here
    # can leave its intermediate target remote and therefore dangling locally.
    # Copy the bytes into the declared output so that it is self-contained.
    ctx.actions.run_shell(
        inputs = [src],
        outputs = [out],
        arguments = [src.path, out.path],
        command = 'cp "$1" "$2" && chmod +x "$2"',
        mnemonic = "CopyOptExecutable",
    )
    return [
        DefaultInfo(
            executable = out,
            runfiles = binary[DefaultInfo].default_runfiles,
        ),
    ]

opt_binary = rule(
    implementation = _opt_binary_impl,
    executable = True,
    attrs = {
        "binary": attr.label(
            mandatory = True,
            executable = True,
            cfg = opt_transition,
        ),
        "_allowlist_function_transition": attr.label(
            default = "@bazel_tools//tools/allowlists/function_transition_allowlist",
        ),
    },
)
