"""Guard the dependency inputs and arguments of non-linking Clippy actions."""

load("@rules_rust//rust:defs.bzl", "rust_clippy_aspect")

def _impl(ctx):
    actions = [a for a in ctx.attr.target_under_test[0].actions if a.mnemonic == "Clippy"]
    errors = []
    if len(actions) != 1:
        errors.append("expected one Clippy action, got %s" % len(actions))

    # rules_rs's rules_rust emits "hollow" `*_meta.rlib` files as dependency
    # metadata; the pipelined rules_rust it replaced emitted `.rmeta`.
    def is_metadata(name):
        return name.endswith(".rmeta") or name.endswith("_meta.rlib")

    def matches(name):
        return is_metadata(name) if ctx.attr.metadata else (name.endswith(".rlib") and not is_metadata(name))

    for action in actions:
        inputs = [f.basename for f in action.inputs.to_list() if f.basename.startswith("libdependency-")]
        if not inputs or any([not matches(f) for f in inputs]):
            errors.append("Clippy must consume dependency metadata, got %s" % inputs)
        externs = [arg for arg in action.argv if arg.startswith("--extern=dependency=")]
        if len(externs) != 1 or not matches(externs[0]):
            errors.append("Clippy extern must name metadata, got %s" % externs)
        macros = [arg for arg in action.argv if arg.startswith("--extern=fixture_macro=")]
        if len(macros) != 1 or not any([macros[0].endswith(ext) for ext in [".dylib", ".so", ".dll"]]):
            errors.append("procedural macros must remain executable, got %s" % macros)
    ordinary = [a for a in ctx.attr.target_under_test[0].actions if a.mnemonic == "Rustc"]
    if not ordinary:
        errors.append("expected ordinary Rustc actions as a linking control")
    for action in ordinary:
        externs = [arg for arg in action.argv if arg.startswith("--extern=dependency=")]
        if len(externs) != 1 or not externs[0].endswith(".rlib"):
            errors.append("ordinary binary/test compilation must still use objects")
    return [AnalysisTestResultInfo(success = not errors, message = "\n".join(errors))]

def _test_rule(metadata):
    return rule(
        implementation = _impl,
        analysis_test = True,
        attrs = {
            "metadata": attr.bool(default = metadata),
            "target_under_test": attr.label(
                mandatory = True,
                aspects = [rust_clippy_aspect],
                cfg = analysis_test_transition(settings = {"@rules_rust//rust/settings:pipelined_compilation": metadata}),
            ),
        },
    )

clippy_metadata_test = _test_rule(True)
clippy_objects_test = _test_rule(False)

def _witx_manifest_test_impl(ctx):
    actions = [a for a in ctx.attr.target_under_test.actions if a.mnemonic == "Rustc"]
    errors = []
    if not actions:
        errors.append("expected witx compilation actions")
    for action in actions:
        manifest = action.env.get("CARGO_MANIFEST_DIR", "")
        if not manifest.startswith("external/") or "$" in manifest:
            errors.append("witx must embed an execroot-relative package path, got %s" % manifest)
    return [AnalysisTestResultInfo(success = not errors, message = "\n".join(errors))]

witx_manifest_test = rule(
    implementation = _witx_manifest_test_impl,
    analysis_test = True,
    attrs = {"target_under_test": attr.label(mandatory = True)},
)
