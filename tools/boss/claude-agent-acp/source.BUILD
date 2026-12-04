package(default_visibility = ["@@//tools/boss/claude-agent-acp:__pkg__"])

filegroup(
    name = "sources",
    srcs = glob(["src/**", "node_modules/**"]) + ["package.json", "tsconfig.json", "tsconfig.boss.json"],
)

exports_files(
    ["src/v1/acp-agent.ts", "package.json", "src/binary-entry.ts", "node_modules/typescript/bin/tsc", "tsconfig.boss.json"],
    visibility = ["@@//tools/boss/claude-agent-acp:__pkg__"],
)
