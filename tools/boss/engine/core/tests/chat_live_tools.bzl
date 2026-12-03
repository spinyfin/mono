"""Host tools scoped to the opt-in coordinator ACP integration test."""

def _chat_live_tools_impl(ctx):
    node = ctx.which("node")
    adapter = ctx.which("claude-agent-acp")
    if node:
        ctx.symlink(node.realpath, "node")
    else:
        ctx.file("node", "#!/bin/sh\necho 'Install Node before running the live ACP test' >&2\nexit 127\n", executable = True)
    adapter_sources = ""
    if adapter:
        # Preserve the installed package layout so relative JS imports and
        # its package-local node_modules resolve from the declared entry point.
        entry = adapter.realpath
        package = entry.dirname
        for _ in range(8):
            if not package or package.get_child("package.json").exists:
                break
            package = package.dirname
        if package and package.get_child("package.json").exists:
            ctx.symlink(package, "adapter")
            adapter_sources = " + glob([\"adapter/**\"])"
            entry_path = "adapter/" + str(entry).removeprefix(str(package) + "/")
            command = '"$root/node" "$root/"' + _shell_quote(entry_path)
        else:
            # Boss bundles a standalone executable, without package.json or Node.
            ctx.symlink(entry, "adapter/claude-agent-acp")
            adapter_sources = " + [\"adapter/claude-agent-acp\"]"
            command = '"$root/adapter/claude-agent-acp"'
        ctx.file("launch-adapter", '#!/bin/sh\nroot=$(dirname "$0")\nexec ' + command + ' "$@"\n', executable = True)
    else:
        ctx.file("launch-adapter", "#!/bin/sh\necho 'Install claude-agent-acp >= 0.110.0 before running the live ACP test' >&2\nexit 127\n", executable = True)
    ctx.file("BUILD.bazel", """
package(default_visibility = ["@@//tools/boss/engine/core:__pkg__"])
filegroup(name = "adapter_entry", srcs = ["launch-adapter"])
filegroup(name = "runtime", srcs = ["launch-adapter", "node"]%s)
""" % adapter_sources)

def _shell_quote(value):
    return "'" + value.replace("'", "'\"'\"'") + "'"

# Exercise repository layout handling without depending on host installations.
chat_live_tools_impl = _chat_live_tools_impl

chat_live_tools = repository_rule(implementation = _chat_live_tools_impl, local = True)
