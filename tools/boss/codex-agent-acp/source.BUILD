package(default_visibility = ["@@//tools/boss/codex-agent-acp:__pkg__"])

filegroup(
    name = "sources",
    srcs = glob(
        ["src/**", "node_modules/**"],
        exclude = ["src/__tests__/**"],
    ) + ["package.json", "tsconfig.json", "tsconfig.boss.json"],
)

exports_files(
    [
        "src/index.ts",
        "package.json",
        "node_modules/typescript/bin/tsc",
        "tsconfig.boss.json",
    ],
    visibility = ["@@//tools/boss/codex-agent-acp:__pkg__"],
)
