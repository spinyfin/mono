package(default_visibility = ["@@//tools/boss/codex-agent-acp:__pkg__"])

filegroup(
    name = "sources",
    srcs = glob(
        ["src/**", "node_modules/**"],
        exclude = ["src/__tests__/**"],
    ) + ["package.json", "tsconfig.json"],
)

exports_files(
    ["src/index.ts", "package.json"],
    visibility = ["@@//tools/boss/codex-agent-acp:__pkg__"],
)
