package(default_visibility = ["@@//tools/boss/claude-agent-acp:__pkg__"])

filegroup(
    name = "sources",
    srcs = glob(["src/**", "node_modules/**"]) + ["package.json", "tsconfig.json", "tsconfig.boss.json"],
)

exports_files(
    ["src/binary-entry.ts", "src/boss-contract.ts", "node_modules/typescript/bin/tsc", "tsconfig.boss.json"],
    visibility = ["@@//tools/boss/claude-agent-acp:__pkg__"],
)
