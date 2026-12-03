"""Allowlisted projections of private Kiro captures; never export raw reasoning."""

import argparse
import hashlib
import json
from pathlib import Path
import re


def project(case):
    aliases = {}

    def alias(value):
        if not value:
            return value
        if value not in aliases:
            aliases[value] = f"identity-{len(aliases) + 1}"
        return aliases[value]

    def redact(value):
        return value.replace(str(case.resolve()), "/TRIAL/" + case.name).replace(str(case), "/TRIAL/" + case.name)

    identity = json.loads((case.parent / "identity.json").read_text())
    rows = [{"source": "identity", **{k: identity[k] for k in ["version", "sha256"]}}]
    for path in sorted(case.glob("*/controller.json")):
        launch = path.parent.name
        rows.append({"source": "capture", "launch": launch,
                     "raw_sha256": hashlib.sha256(path.with_name("terminal.raw").read_bytes()).hexdigest()})
        for event in json.loads(path.read_text()):
            event = dict(event)
            if event.get("label") == "bracketed paste":
                event.pop("bytes_hex", None)  # Text is in the preceding prompt, with paths redacted.
            if "text" in event:
                event["text"] = redact(event["text"])
            rows.append({"source": "controller", "launch": launch, **event})
        # Observed terminal lines, selected by literal public fixture markers/UI text.
        seen = set()
        for line in path.with_name("terminal.txt").read_text().splitlines():
            line = redact(line.strip())
            if any(marker in line for marker in ["• KIRO_TERMINAL_", "• Cancelled", "queued prompt",
                                                 "Switched to Queue", "requires approval", "Allow once",
                                                 "again to exit", "Session ended", "Effort set to low"]):
                if line not in seen:
                    rows.append({"source": "screen", "launch": launch, "text": line})
                    seen.add(line)
    for path in sorted((case / "profile" / "sessions").glob("*/*/messages.jsonl")):
        session = alias(path.parent.name)
        for line in path.read_text().splitlines():
            record = json.loads(line)
            payload = record.get("payload", {})
            kind = payload.get("type")
            if kind not in {"turn_start", "turn_end", "assistant", "user", "tool_call", "tool_result",
                            "pending_interaction", "interaction_resolved", "ContextualHookInvoked"}:
                continue
            fields = {k: payload[k] for k in ["type", "stopReason", "boundarySource", "toolName", "success",
                                              "status", "name", "exitCode", "interactionType", "outcome",
                                              "selectedOption"] if k in payload}
            for key in ["turnId", "executionId", "toolCallId"]:
                if key in payload:
                    fields[key] = alias(payload[key])
            if kind in {"assistant", "user", "tool_result"}:
                fields["markers"] = sorted(set(re.findall(r"KIRO_TERMINAL_[A-Z_]+", str(payload.get("content", "")))))
            rows.append({"source": "native", "session": session, "timestamp": record["timestamp"], **fields})
    for event in ["SessionStart", "UserPromptSubmit", "Stop", "SessionEnd", "PostToolUse"]:
        path = case / (event + ".jsonl")
        if path.exists():
            for line in path.read_text().splitlines():
                hook = json.loads(line)
                fields = {k: hook[k] for k in ["hook_event_name", "reason", "tool_name"] if k in hook}
                rows.append({"source": "hook_stdin", "session": alias(hook["session_id"]),
                             "fields_present": sorted(hook), **fields})
    return [{"case": case.name, **row} for row in rows]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--case", action="append", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    rows = [row for case in args.case for row in project(case)]
    args.output.write_text("".join(json.dumps(row, ensure_ascii=False) + "\n" for row in rows))
    print(f"Wrote {len(rows)} allowlisted rows to {args.output}")


if __name__ == "__main__":
    main()
