"""Host tools scoped to the opt-in coordinator ACP integration test."""

def _chat_live_tools_impl(ctx):
    node = ctx.which("node")
    adapter = ctx.which("claude-agent-acp")
    if node:
        ctx.symlink(node.realpath, "node")
    else:
        ctx.file("node", "#!/bin/sh\necho 'Install Node before running the live ACP test' >&2\nexit 127\n", executable = True)
    if adapter:
        # Preserve the installed package layout so relative JS imports and
        # its package-local node_modules resolve from the declared entry point.
        entry = adapter.realpath
        package = entry.dirname
        for _ in range(8):
            if package.get_child("package.json").exists:
                break
            package = package.dirname
        if not package.get_child("package.json").exists:
            fail("claude-agent-acp must resolve inside its installed package: " + str(entry))
        ctx.symlink(package, "adapter")
        entry_path = "adapter/" + str(entry).removeprefix(str(package) + "/")
    else:
        entry_path = "adapter/missing.js"
        ctx.file(entry_path, "throw new Error('Install @agentclientprotocol/claude-agent-acp >= 0.110.0 before running the live ACP test');\n")
    ctx.file("BUILD.bazel", """
package(default_visibility = ["@@//tools/boss/engine/core:__pkg__"])
exports_files(["node", %r], visibility = ["@@//tools/boss/engine/core:__pkg__"])
filegroup(name = "adapter_entry", srcs = [%r])
filegroup(name = "runtime", srcs = ["node"] + glob(["adapter/**"]))
""" % (entry_path, entry_path))

chat_live_tools = repository_rule(implementation = _chat_live_tools_impl, local = True)
