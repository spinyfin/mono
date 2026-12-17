"""Exercise warming across stamped leaves, consumers, and safe siblings."""

load("//.buildkite:release_warm.bzl", "release_warm")

def _resource_impl(ctx):
    out = ctx.actions.declare_file(ctx.label.name + ".txt")
    ctx.actions.write(out, "resource")
    return [DefaultInfo(files = depset([out]))]

# Like a toolchain, this can declare alternatives that no action consumes.
resource = rule(
    implementation = _resource_impl,
    attrs = {"unused": attr.label()},
)

def _selection_test_impl(ctx):
    files = ctx.attr.root[OutputGroupInfo].boss_release_unstamped.to_list()
    missing = [f.path for f in ctx.files.safe if f not in files]
    forbidden = [f.path for f in ctx.files.stamped if f in files]
    errors = []
    if missing:
        errors.append("unstamped sibling outputs missing: %s" % missing)
    if forbidden:
        errors.append("stamped outputs or their consumers selected: %s" % forbidden)
    return [AnalysisTestResultInfo(success = not errors, message = "\n".join(errors))]

selection_test = rule(
    implementation = _selection_test_impl,
    analysis_test = True,
    attrs = {
        "root": attr.label(aspects = [release_warm]),
        "safe": attr.label_list(allow_files = True),
        "stamped": attr.label_list(allow_files = True),
    },
)

ForwardedFilesInfo = provider("Files exposed only through a custom provider.", fields = ["files"])

def _forwarder_impl(ctx):
    return [DefaultInfo(), ForwardedFilesInfo(files = depset(transitive = [
        dep[ForwardedFilesInfo].files if ForwardedFilesInfo in dep else dep[DefaultInfo].files
        for dep in ctx.attr.deps
    ]))]

forwarder = rule(
    implementation = _forwarder_impl,
    attrs = {"deps": attr.label_list()},
)

def _consumer_impl(ctx):
    out = ctx.actions.declare_file(ctx.label.name + ".txt")
    ctx.actions.run_shell(
        inputs = ctx.attr.dep[ForwardedFilesInfo].files,
        outputs = [out],
        command = "echo consumed > %s" % out.path,
    )
    return [DefaultInfo(files = depset([out]))]

consumer = rule(
    implementation = _consumer_impl,
    attrs = {"dep": attr.label(providers = [ForwardedFilesInfo])},
)
