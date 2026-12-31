"""Collect real first-party source inputs from the production dependency graph."""

def _production_sources_impl(ctx):
    files = depset(ctx.files.srcs)
    manifest = ctx.actions.declare_file(ctx.label.name + ".txt")
    ctx.actions.write(manifest, "\n".join(sorted([f.short_path for f in files.to_list()])) + "\n")
    return [DefaultInfo(files = depset([manifest]), runfiles = ctx.runfiles(transitive_files = files))]

production_sources = rule(
    implementation = _production_sources_impl,
    attrs = {"srcs": attr.label_list(allow_files = [".rs"])},
)
