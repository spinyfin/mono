"""Guard the dependency inputs and arguments of non-linking Clippy actions."""

load("@rules_rust//rust:defs.bzl", "rust_clippy_aspect")

def _is_metadata(name):
    # Pipelined compilation emits `.rmeta` or hollow `*_meta.rlib` metadata
    # artifacts.
    return name.endswith(".rmeta") or name.endswith("_meta.rlib")

def _is_object_rlib(name):
    return name.endswith(".rlib") and not name.endswith("_meta.rlib")

def _impl(ctx):
    actions = [a for a in ctx.attr.target_under_test[0].actions if a.mnemonic == "Clippy"]
    errors = []
    if len(actions) != 1:
        errors.append("expected one Clippy action, got %s" % len(actions))
    expect_metadata = ctx.attr.metadata
    for action in actions:
        if "-Dwarnings" not in action.argv or any([arg.startswith("--cap-lints") for arg in action.argv]):
            errors.append("Clippy must deny warnings without capping lint severity")
        if "--stderr-file" in action.argv or "--error-format=human" not in action.argv:
            errors.append("Clippy must print human-readable diagnostics to the build log")
        if ctx.attr.target_under_test[0].label.name == "unit_test" and "--test" not in action.argv:
            errors.append("Clippy must check cfg(test) code in rust_test targets")
        inputs = [f.basename for f in action.inputs.to_list() if f.basename.startswith("libdependency-")]
        predicate = _is_metadata if expect_metadata else _is_object_rlib
        if not inputs or any([not predicate(f) for f in inputs]):
            errors.append("Clippy must consume dependency %s, got %s" % (
                "metadata" if expect_metadata else "objects",
                inputs,
            ))
        externs = [arg for arg in action.argv if arg.startswith("--extern=dependency=")]
        if len(externs) != 1 or not predicate(externs[0]):
            errors.append("Clippy extern must name %s, got %s" % (
                "metadata" if expect_metadata else "objects",
                externs,
            ))
        macros = [arg for arg in action.argv if arg.startswith("--extern=fixture_macro=")]
        if len(macros) != 1 or not any([macros[0].endswith(ext) for ext in [".dylib", ".so", ".dll"]]):
            errors.append("procedural macros must remain executable, got %s" % macros)
    ordinary = [a for a in ctx.attr.target_under_test[0].actions if a.mnemonic == "Rustc"]
    if not ordinary:
        errors.append("expected ordinary Rustc actions as a linking control")
    for action in ordinary:
        externs = [arg for arg in action.argv if arg.startswith("--extern=dependency=")]
        if len(externs) != 1 or not _is_object_rlib(externs[0]):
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
        execroot_relative = manifest.startswith("external/") and "$" not in manifest
        checks_output = "--check-output-for-working-dir" in action.argv
        if not execroot_relative and not checks_output:
            errors.append(
                "witx must set an execroot-relative CARGO_MANIFEST_DIR or run " +
                "process_wrapper with --check-output-for-working-dir, got env=%s" % manifest,
            )
    return [AnalysisTestResultInfo(success = not errors, message = "\n".join(errors))]

witx_manifest_test = rule(
    implementation = _witx_manifest_test_impl,
    analysis_test = True,
    attrs = {"target_under_test": attr.label(mandatory = True)},
)
