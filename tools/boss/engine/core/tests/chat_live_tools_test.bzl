"""Repository lookup regressions using synthetic installed-tool layouts."""

load("@bazel_skylib//lib:unittest.bzl", "asserts", "unittest")
load(":tests/chat_live_tools.bzl", "chat_live_tools_impl")

def _missing_child(_name):
    return struct(exists = False)

def _existing_child(_name):
    return struct(exists = True)

def _repository(adapter, node = None):
    files = {}
    links = {}
    executables = []

    def which(name):
        return adapter if name == "claude-agent-acp" else node

    def file(name, content, executable = False):
        files[name] = content
        if executable:
            executables.append(name)

    def symlink(source, destination):
        links[destination] = source

    chat_live_tools_impl(struct(which = which, file = file, symlink = symlink))
    return struct(files = files, links = links, executables = executables)

def _layouts_impl(ctx):
    env = unittest.begin(ctx)
    root = struct(dirname = None, get_child = _missing_child)
    entry = struct(dirname = root)
    standalone = _repository(struct(realpath = entry))
    asserts.true(env, "launch-adapter" in standalone.executables)
    asserts.equals(env, entry, standalone.links["adapter/claude-agent-acp"])
    asserts.true(env, 'exec "$root/adapter/claude-agent-acp" "$@"' in standalone.files["launch-adapter"])
    asserts.false(env, '"$root/node"' in standalone.files["launch-adapter"])

    package = struct(dirname = root, get_child = _existing_child)
    dist = struct(dirname = package, get_child = _missing_child)
    npm = _repository(struct(realpath = struct(dirname = dist)), struct(realpath = "node-binary"))
    asserts.true(env, "launch-adapter" in npm.executables)
    asserts.equals(env, package, npm.links["adapter"])
    asserts.equals(env, "node-binary", npm.links["node"])
    asserts.true(env, 'exec "$root/node"' in npm.files["launch-adapter"])
    asserts.true(env, ' "$@"' in npm.files["launch-adapter"])

    asserts.true(env, "glob([\"adapter/**\"])" in npm.files["BUILD.bazel"])
    asserts.false(env, "glob(" in standalone.files["BUILD.bazel"])
    asserts.true(env, "[\"adapter/claude-agent-acp\"]" in standalone.files["BUILD.bazel"])

    missing = _repository(None)
    asserts.true(env, "Install claude-agent-acp" in missing.files["launch-adapter"])
    asserts.true(env, "exit 127" in missing.files["launch-adapter"])
    asserts.equals(env, {}, missing.links)
    asserts.true(env, "srcs = [\"launch-adapter\", \"node\"])" in missing.files["BUILD.bazel"])
    asserts.false(env, "glob(" in missing.files["BUILD.bazel"])
    return unittest.end(env)

chat_live_tools_test = unittest.make(_layouts_impl)
