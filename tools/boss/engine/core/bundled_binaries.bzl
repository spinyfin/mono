"""Production set of files copied into Boss.app.

macos_application additional_contents is this dict. The stamp-isolation
genquery in this package walks the Resources/bin rust_binary entries so a
new bundled rust_binary is guarded without a second hand list.

This file lives in engine/core rather than app-macos because Linux
bazel-build-test analyzes the genquery as part of //... and loading a
.bzl from the app-macos package also loads that package's BUILD, which
pulls macos_application into the Linux graph.
"""

load(":engine_binary.bzl", "ENGINE_BINARY_TARGET")

# Destination keys match macos_application additional_contents.
BUNDLED_APP_ADDITIONAL_CONTENTS = {
    ENGINE_BINARY_TARGET: "Resources/bin",
    "//tools/boss/claude-agent-acp:adapter": "Resources/bin",
    "//tools/boss/claude-agent-acp:license": "Resources/licenses/claude-agent-acp",
    "//tools/boss/codex-agent-acp:adapter": "Resources/bin",
    "//tools/boss/codex-agent-acp:codex_cli": "Resources/bin",
    "//tools/boss/codex-agent-acp:codex_code_mode_host": "Resources/bin",
    "//tools/boss/codex-agent-acp:license": "Resources/licenses/codex-agent-acp",
    "//tools/boss/codex-agent-acp:cli_license": "Resources/licenses/codex-cli",
    "//tools/boss/codex-agent-acp:cli_notice": "Resources/licenses/codex-cli",
    "//tools/boss/cli:boss": "Resources/bin",
    "//tools/boss/bossctl:bossctl": "Resources/bin",
    "//tools/boss/event-shim:boss-event": "Resources/bin",
    "//tools/boss/agent-host:boss-agent-host": "Resources/bin",
    "//tools/cube:cube": "Resources/bin",
    "//tools/repobin:repobin": "Resources/bin",
    "//tools/boss/app-macos/Sources/Resources/TrekIcons:trek_icons": "Resources/TrekIcons",
    # relaunch-helper.sh: detached swap/relaunch watchdog. Bundled at
    # Resources/ so the app resolves it with Bundle.main.url(forResource:
    # "relaunch-helper", withExtension: "sh").
    "//tools/boss/app-macos/Sources/Resources/RelaunchHelper:relaunch_helper": "Resources",
    # exit-observer: kqueue NOTE_EXITSTATUS probe. Lives in Resources/bin/
    # with the other bundled Mach-Os so release.sh signs it before notarization.
    "//tools/boss/app-macos/Sources/Resources/RelaunchHelper:exit-observer": "Resources/bin",
}

BUNDLED_BIN_EXECUTABLES = [
    label
    for label, dest in BUNDLED_APP_ADDITIONAL_CONTENTS.items()
    if dest == "Resources/bin"
]

# Labels the stamp genquery cannot put in scope. These are still in
# BUNDLED_APP_ADDITIONAL_CONTENTS / BUNDLED_BIN_EXECUTABLES. The guard is
# for rust_binary stamp = 0; these are genrules or a cc_binary.
# - ACP adapters and Codex CLI/host: macOS-only genrules.
# - exit-observer: kqueue cc_binary under app-macos; putting it in genquery
#   scope loads that package from engine/core and pulls macos_application
#   into Linux //... .
_STAMP_GUARD_SKIP = {
    "//tools/boss/claude-agent-acp:adapter": True,
    "//tools/boss/codex-agent-acp:adapter": True,
    "//tools/boss/codex-agent-acp:codex_cli": True,
    "//tools/boss/codex-agent-acp:codex_code_mode_host": True,
    "//tools/boss/app-macos/Sources/Resources/RelaunchHelper:exit-observer": True,
}

BUNDLED_STAMP_GUARD_BINARIES = [
    label
    for label in BUNDLED_BIN_EXECUTABLES
    if label not in _STAMP_GUARD_SKIP
]

def bundled_binaries_default_stamp_query():
    return 'attr("stamp", "^-1$", set(%s))' % " ".join(BUNDLED_STAMP_GUARD_BINARIES)
