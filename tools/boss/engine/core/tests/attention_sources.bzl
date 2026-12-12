"""Collect declared Rust inputs through the engine's dependency graph."""

_EngineSourcesInfo = provider("Rust source inputs in the engine dependency graph.", fields = ["files"])

def _sources_impl(_target, ctx):
    direct = []
    transitive = []
    if hasattr(ctx.rule.attr, "srcs"):
        for src in ctx.rule.attr.srcs:
            direct.extend([f for f in src.files.to_list() if f.extension == "rs" and f.short_path.startswith("tools/boss/")])
    if hasattr(ctx.rule.attr, "deps"):
        for dep in ctx.rule.attr.deps:
            if _EngineSourcesInfo in dep:
                transitive.append(dep[_EngineSourcesInfo].files)
    return [_EngineSourcesInfo(files = depset(direct, transitive = transitive))]

_sources = aspect(implementation = _sources_impl, attr_aspects = ["deps"])

def _bundle_impl(ctx):
    files = depset(transitive = [dep[_EngineSourcesInfo].files for dep in ctx.attr.deps])
    return [DefaultInfo(files = files, runfiles = ctx.runfiles(transitive_files = files))]

attention_sources = rule(
    implementation = _bundle_impl,
    attrs = {"deps": attr.label_list(aspects = [_sources])},
)
