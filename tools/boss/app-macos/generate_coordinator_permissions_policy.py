#!/usr/bin/env python3
"""Generate CoordinatorPermissionsPolicy.swift from coordinator_permissions.json.

Keeps Claude's permissions.allow and autoMode.allow lists and Codex's
project_doc_max_bytes budget tied to the single canonical JSON source read by codex_policy.rs.
"""
import json
import sys
from pathlib import Path


def swift_string_literal(value: str) -> str:
    escaped = (
        value.replace("\\", "\\\\")
        .replace('"', '\\"')
        .replace("\n", "\\n")
        .replace("\r", "\\r")
        .replace("\t", "\\t")
    )
    return f'"{escaped}"'


def main() -> int:
    if len(sys.argv) != 3:
        print(f"Usage: {sys.argv[0]} <coordinator_permissions.json> <out.swift>", file=sys.stderr)
        return 2

    src = Path(sys.argv[1])
    out = Path(sys.argv[2])
    data = json.loads(src.read_text(encoding="utf-8"))

    max_bytes = int(data["codex_project_doc_max_bytes"])
    claude_rules = [entry["claude_rule"] for entry in data["shell_allow"]] + list(
        data["claude_tools_allow"]
    )

    lines = [
        "// Generated from tools/boss/engine/core/src/coordinator_tmux/coordinator_permissions.json.",
        "// Do not edit by hand; update the JSON and regenerate.",
        "enum CoordinatorPermissionsPolicy {",
        f"    static let codexProjectDocMaxBytes: Int = {max_bytes}",
        "",
        "    static let claudeBaselinePermissionsAllow: [String] = [",
    ]
    for rule in claude_rules:
        lines.append(f"        {swift_string_literal(rule)},")
    lines.extend(
        [
            "    ]",
            "",
            "    static let claudeAutoModeAllow: [String] = [",
            *(f"        {swift_string_literal(rule)}," for rule in data["claude_auto_mode_allow"]),
            "    ]",
            "}",
            "",
        ]
    )

    tmp = out.with_suffix(out.suffix + ".tmp")
    tmp.write_text("\n".join(lines), encoding="utf-8")
    tmp.replace(out)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
