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
    # Copy the bytes into the declared output so that it is self-contained, and
    # omit `src` from runfiles so `.runfiles_manifest` never references the
    # intermediate transitioned executable under `--remote_download_outputs=toplevel`.
    ctx.actions.run_shell(
        inputs = [src],
        outputs = [out],
        arguments = [src.path, out.path],
        command = 'cp "$1" "$2" && chmod +x "$2"',
        mnemonic = "CopyOptExecutable",
    )
    orig_runfiles = binary[DefaultInfo].default_runfiles
    runfile_files = [
        f
        for f in orig_runfiles.files.to_list()
        if f != src
    ]

    # Keep runfiles paths that alias the wrapped executable, but point them
    # at the copied output. Dropping those entries would hide names such as
    # `linked/self` from the opt binary's runfiles.
    symlinks = {
        s.path: (out if s.target_file == src else s.target_file)
        for s in orig_runfiles.symlinks.to_list()
    }
    root_symlinks = {
        s.path: (out if s.target_file == src else s.target_file)
        for s in orig_runfiles.root_symlinks.to_list()
    }
    return [
        DefaultInfo(
            executable = out,
            runfiles = ctx.runfiles(
                files = runfile_files,
                symlinks = symlinks,
                root_symlinks = root_symlinks,
            ),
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
