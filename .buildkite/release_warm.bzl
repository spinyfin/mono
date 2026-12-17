"""Warm release inputs in their original configurations, without stamped outputs."""

ReleaseWarmInfo = provider(
    "Whether a target depends on stamping, and safe outputs in its closure.",
    fields = ["stamped", "files", "outputs"],
)

def _release_warm_impl(target, ctx):
    # Follow every configured edge, including compile_data, resources, tools,
    # and Apple split transitions. Rebuilding labels selected by query would
    # instead configure them as top-level targets and can change action keys.
    children = []
    for name in dir(ctx.rule.attr):
        value = getattr(ctx.rule.attr, name)
        values = value if type(value) == "list" else [value]
        if type(value) == "dict":
            values = value.keys() + value.values()
        for dep in values:
            if type(dep) == "Target":
                children.append(dep)
            elif type(dep) == "list":
                children.extend([item for item in dep if type(item) == "Target"])

    # Inspect actual status inputs: native rules' tristate stamp attributes
    # are not exposed through ctx.rule.attr. This also respects exec configs.
    stamped = False
    needed = {f: True for f in target[DefaultInfo].files.to_list()}
    outputs = [target[DefaultInfo].files]
    actions = getattr(target, "actions", [])

    # Provider-only groups (including swift_library_group) forward their
    # children without exposing DefaultInfo files or actions of their own.
    forwarder = not actions and not target[DefaultInfo].files.to_list()
    for action in actions:
        outputs.append(action.outputs)
        for f in action.inputs.to_list():
            needed[f] = True
            if f == ctx.info_file or f == ctx.version_file:
                stamped = True
    transitive = []
    for child in children:
        if ReleaseWarmInfo in child:
            info = child[ReleaseWarmInfo]

            # Declared dependencies can contain unused toolchain alternatives
            # (e.g. rules_rust's nightly allocator). Only warm outputs actually
            # consumed by an action or forwarded by a filegroup/alias.
            if forwarder or any([f in needed for f in info.outputs.to_list()]):
                stamped = stamped or info.stamped
                transitive.append(info.files)
                if forwarder:
                    outputs.append(info.outputs)
    files = depset(
        transitive = transitive + ([] if stamped else [target[DefaultInfo].files]),
    )
    return [
        ReleaseWarmInfo(stamped = stamped, files = files, outputs = depset(transitive = outputs)),
        OutputGroupInfo(boss_release_unstamped = files),
    ]

release_warm = aspect(
    implementation = _release_warm_impl,
    attr_aspects = ["*"],
    apply_to_generating_rules = True,
)
