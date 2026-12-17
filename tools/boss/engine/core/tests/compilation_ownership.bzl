"""Rust sources for the hermetic compilation ownership test.

The test needs every source that a target in the `core` and `app` compile
closures reads. An aspect collects them from the real graph, so that neither the
sources nor the targets are listed by hand.
"""

_ATTRS = ["actual", "compile_data", "crate", "crate_root", "data", "deps", "proc_macro_deps", "srcs", "tools"]

_SOURCE_ATTRS = ["compile_data", "crate_root", "srcs"]

_RUST_RULES = [
    "rust_binary",
    "rust_library",
    "rust_proc_macro",
    "rust_shared_library",
    "rust_static_library",
    "rust_test",
]

_EngineSourcesInfo = provider(
    doc = "Engine Rust sources reachable from a target.",
    fields = ["files"],
)

def _dependencies(ctx, attr):
    value = getattr(ctx.rule.attr, attr, None)
    if type(value) == "Target":
        return [value]
    if type(value) == "list":
        return [item for item in value if type(item) == "Target"]
    return []

def _is_engine_source(file):
    return file.is_source and file.extension == "rs" and file.short_path.startswith("tools/boss/engine/")

def _engine_sources_impl(_target, ctx):
    direct = []
    transitive = []
    for attr in _ATTRS:
        for dependency in _dependencies(ctx, attr):
            if _EngineSourcesInfo in dependency:
                transitive.append(dependency[_EngineSourcesInfo].files)
            if attr in _SOURCE_ATTRS:
                direct.extend([file for file in dependency.files.to_list() if _is_engine_source(file)])
    return [_EngineSourcesInfo(files = depset(direct, transitive = transitive))]

_engine_sources = aspect(
    implementation = _engine_sources_impl,
    attr_aspects = _ATTRS,
)

def _source_bundle_impl(ctx):
    files = depset(transitive = [dependency[_EngineSourcesInfo].files for dependency in ctx.attr.deps])
    return [DefaultInfo(files = files, runfiles = ctx.runfiles(transitive_files = files))]

_source_bundle = rule(
    implementation = _source_bundle_impl,
    attrs = {"deps": attr.label_list(aspects = [_engine_sources])},
)

def compilation_sources(name, visibility = None):
    """Bundles the sources behind every Rust target of the calling package.

    Call it at the end of a BUILD file: it sees the targets declared above it.
    `manual` targets are left out because they need not be analyzable on every
    platform. The checkleft run of the same checker covers them.

    Args:
      name: the bundle target.
      visibility: who may depend on the bundle.
    """
    _source_bundle(
        name = name,
        testonly = True,
        deps = sorted([
            ":" + rule["name"]
            for rule in native.existing_rules().values()
            if rule["kind"] in _RUST_RULES and "manual" not in rule.get("tags", ())
        ]),
        visibility = visibility,
    )
