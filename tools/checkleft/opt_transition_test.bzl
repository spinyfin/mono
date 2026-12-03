"""Analysis test that checkleft_opt builds checkleft in opt with pipelining off."""

# The wrapper's ordinary transition clears Bazel's analysis-test marker. Use
# ordinary transitions for controls too, so configuration-path comparisons
# measure compiler settings rather than that bookkeeping flag.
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

def _config_mnemonic(path):
    parts = path.split("/")
    if len(parts) < 2 or parts[0] != "bazel-out":
        fail("expected bazel-out/<config>/... path, got: " + path)
    return parts[1]

def _has_mode(mnemonic, mode):
    return mode in mnemonic.split("-")

def _inner_checkleft_path(target):
    paths = []
    seen = {}
    for action in target.actions:
        for f in action.inputs.to_list():
            if f.basename == "checkleft" and f.path not in seen:
                seen[f.path] = True
                paths.append(f.path)
    return paths

def _impl(ctx):
    errors = []
    wrapper = ctx.attr.target_under_test[0]
    inner_paths = _inner_checkleft_path(wrapper)
    if len(inner_paths) != 1:
        errors.append("expected one inner checkleft input on checkleft_opt, got %s" % inner_paths)
        return [AnalysisTestResultInfo(success = False, message = "\n".join(errors))]

    inner_mn = _config_mnemonic(inner_paths[0])
    wrapper_exec = wrapper[DefaultInfo].files_to_run.executable
    if not wrapper_exec:
        errors.append("checkleft_opt has no executable")
        return [AnalysisTestResultInfo(success = False, message = "\n".join(errors))]
    wrapper_mn = _config_mnemonic(wrapper_exec.path)

    if not _has_mode(wrapper_mn, "fastbuild"):
        errors.append("checkleft_opt wrapper should stay in the fastbuild top-level config, got %s" % wrapper_mn)
    if not _has_mode(inner_mn, "opt"):
        errors.append("transitioned checkleft should be compilation_mode=opt, got %s" % inner_mn)
    if _has_mode(inner_mn, "fastbuild"):
        errors.append("transitioned checkleft must not remain fastbuild, got %s" % inner_mn)

    unpipelined = ctx.attr.opt_unpipelined[0][DefaultInfo].files_to_run.executable
    pipelined = ctx.attr.opt_pipelined[0][DefaultInfo].files_to_run.executable
    if not unpipelined or not pipelined:
        errors.append("opt control binaries missing executables")
        return [AnalysisTestResultInfo(success = False, message = "\n".join(errors))]
    unpipelined_mn = _config_mnemonic(unpipelined.path)
    pipelined_mn = _config_mnemonic(pipelined.path)

    if inner_mn != unpipelined_mn:
        errors.append(
            "transitioned checkleft config %s should match opt + pipelined_compilation=False (%s)" % (
                inner_mn,
                unpipelined_mn,
            ),
        )
    if inner_mn == pipelined_mn:
        errors.append(
            "transitioned checkleft config %s should not match opt + pipelined_compilation=True" % inner_mn,
        )
    if unpipelined_mn == pipelined_mn:
        errors.append("control configs should differ; both %s" % unpipelined_mn)

    return [AnalysisTestResultInfo(success = not errors, message = "\n".join(errors) if errors else "OK")]

checkleft_opt_config_test = rule(
    implementation = _impl,
    analysis_test = True,
    attrs = {
        "_allowlist_function_transition": attr.label(default = "@bazel_tools//tools/allowlists/function_transition_allowlist"),
        "target_under_test": attr.label(
            mandatory = True,
            cfg = analysis_test_transition(settings = {
                "//command_line_option:compilation_mode": "fastbuild",
                "@rules_rust//rust/settings:pipelined_compilation": True,
            }),
        ),
        "opt_unpipelined": attr.label(
            mandatory = True,
            cfg = _opt_unpipelined,
        ),
        "opt_pipelined": attr.label(
            mandatory = True,
            cfg = _opt_pipelined,
        ),
    },
)
