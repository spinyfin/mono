"""Analysis test that checkleft_opt builds checkleft in opt with pipelining off."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts")
load("@bazel_skylib//rules:common_settings.bzl", "BuildSettingInfo")

# Inspect settings directly: output directory mnemonics also encode transition
# history, so equal compiler settings can have different directory names.
def _opt_unpipelined_impl(_settings, _attr):
    return {
        "//command_line_option:compilation_mode": "opt",
        "@rules_rust//rust/settings:pipelined_compilation": False,
    }

def _opt_pipelined_impl(_settings, _attr):
    return {
        "//command_line_option:compilation_mode": "opt",
        "@rules_rust//rust/settings:pipelined_compilation": True,
    }

_opt_unpipelined = transition(
    implementation = _opt_unpipelined_impl,
    inputs = [],
    outputs = ["//command_line_option:compilation_mode", "@rules_rust//rust/settings:pipelined_compilation"],
)

_opt_pipelined = transition(
    implementation = _opt_pipelined_impl,
    inputs = [],
    outputs = ["//command_line_option:compilation_mode", "@rules_rust//rust/settings:pipelined_compilation"],
)

CompilerSettingsInfo = provider("Compiler settings and executable at each side of the opt wrapper.", fields = ["mode", "pipelined", "inner", "executable"])

def _compiler_settings_impl(target, ctx):
    inner = None
    if ctx.rule.kind == "opt_binary":
        inner = ctx.rule.attr.binary[0][CompilerSettingsInfo]
    return [CompilerSettingsInfo(
        mode = ctx.var["COMPILATION_MODE"],
        pipelined = ctx.attr._pipelined[BuildSettingInfo].value,
        inner = inner,
        executable = target[DefaultInfo].files_to_run.executable,
    )]

_compiler_settings = aspect(
    implementation = _compiler_settings_impl,
    attr_aspects = ["binary"],
    attrs = {
        "_pipelined": attr.label(default = "@rules_rust//rust/settings:pipelined_compilation"),
    },
)

def _impl(ctx):
    errors = []
    wrapper = ctx.attr.target_under_test[0][CompilerSettingsInfo]
    inner = wrapper.inner
    if inner == None:
        return [AnalysisTestResultInfo(success = False, message = "checkleft_opt has no inner compiler settings")]
    if not wrapper.executable or not inner.executable:
        errors.append("wrapper and inner checkleft must have executables")
    if wrapper.mode != "fastbuild" or not wrapper.pipelined:
        errors.append("checkleft_opt wrapper should stay fastbuild with pipelining enabled")
    if inner.mode != "opt" or inner.pipelined:
        errors.append("transitioned checkleft should be opt with pipelining disabled, got %s / %s" % (inner.mode, inner.pipelined))

    unpipelined = ctx.attr.opt_unpipelined[0][CompilerSettingsInfo]
    pipelined = ctx.attr.opt_pipelined[0][CompilerSettingsInfo]
    if not unpipelined.executable or not pipelined.executable:
        errors.append("opt control binaries missing executables")
    if unpipelined.mode != "opt" or unpipelined.pipelined:
        errors.append("unpipelined control should be opt with pipelining disabled")
    if pipelined.mode != "opt" or not pipelined.pipelined:
        errors.append("pipelined control should be opt with pipelining enabled")
    return [AnalysisTestResultInfo(success = not errors, message = "\n".join(errors) if errors else "OK")]

checkleft_opt_config_test = rule(
    implementation = _impl,
    analysis_test = True,
    attrs = {
        "_allowlist_function_transition": attr.label(default = "@bazel_tools//tools/allowlists/function_transition_allowlist"),
        "target_under_test": attr.label(
            mandatory = True,
            aspects = [_compiler_settings],
            cfg = analysis_test_transition(settings = {
                "//command_line_option:compilation_mode": "fastbuild",
                "@rules_rust//rust/settings:pipelined_compilation": True,
            }),
        ),
        "opt_unpipelined": attr.label(
            mandatory = True,
            aspects = [_compiler_settings],
            cfg = _opt_unpipelined,
        ),
        "opt_pipelined": attr.label(
            mandatory = True,
            aspects = [_compiler_settings],
            cfg = _opt_pipelined,
        ),
    },
)

def _materialized_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)
    executable = target[DefaultInfo].files_to_run.executable
    runfiles = target[DefaultInfo].default_runfiles.files.to_list()
    producers = [action for action in analysistest.target_actions(env) if executable in action.outputs.to_list()]
    asserts.equals(env, 1, len(producers))
    if producers:
        asserts.equals(env, "CopyOptExecutable", producers[0].mnemonic, "the downloaded executable must contain bytes, not a symlink to an intermediate output")
        for intermediate in producers[0].inputs.to_list():
            asserts.false(
                env,
                intermediate in runfiles,
                "checkleft_opt runfiles must not reference intermediate transitioned input %s" % intermediate.short_path,
            )
    return analysistest.end(env)

checkleft_opt_materialized_test = analysistest.make(_materialized_impl)

def _symlink_fixture_binary_impl(ctx):
    exe = ctx.actions.declare_file(ctx.label.name + ".sh")
    ctx.actions.write(exe, "#!/bin/sh\nexit 0\n", is_executable = True)
    data = ctx.actions.declare_file(ctx.label.name + ".data")
    ctx.actions.write(data, "payload\n")
    return [
        DefaultInfo(
            executable = exe,
            runfiles = ctx.runfiles(
                files = [exe, data],
                symlinks = {
                    "linked/data": data,
                    "linked/self": exe,
                },
                root_symlinks = {
                    "root_linked/data": data,
                    "root_linked/self": exe,
                },
            ),
        ),
    ]

symlink_fixture_binary = rule(
    implementation = _symlink_fixture_binary_impl,
    executable = True,
)

def _runfiles_symlinks_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)
    executable = target[DefaultInfo].files_to_run.executable
    rf = target[DefaultInfo].default_runfiles
    symlinks = {s.path: s.target_file for s in rf.symlinks.to_list()}
    root_symlinks = {s.path: s.target_file for s in rf.root_symlinks.to_list()}
    asserts.equals(env, ["linked/data", "linked/self"], sorted(symlinks.keys()))
    asserts.equals(env, ["root_linked/data", "root_linked/self"], sorted(root_symlinks.keys()))
    asserts.equals(env, executable, symlinks["linked/self"])
    asserts.equals(env, executable, root_symlinks["root_linked/self"])
    return analysistest.end(env)

opt_binary_runfiles_symlinks_test = analysistest.make(_runfiles_symlinks_impl)
