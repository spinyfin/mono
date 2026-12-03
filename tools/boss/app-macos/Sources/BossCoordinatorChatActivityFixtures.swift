import Foundation

/// Fixture conversation for the `coordinator-chat-activity` capture: every tool
/// status and every permission outcome the panel can show. Capture mode only.
@MainActor
enum BossCoordinatorChatActivityFixtures {
    static func load(into model: CoordinatorChatModel) {
        model.loadFixture(
            items: items(),
            state: CoordinatorChatConnectionState(
                authState: .authenticated,
                cancelRequested: false,
                lastSeq: 100,
                phase: .waitingForPermission,
                supportsAsyncTasks: true,
                supportsBackgroundSubagents: true,
                agentName: "claude-agent-acp",
                agentVersion: "0.110.0",
                mode: "auto",
                model: "claude-opus-4-6",
                sessionId: "fixture-session-activity",
                usage: nil
            )
        )
        model.loadPermissionAnswerFixture([
            "perm-sending": .sending(optionId: "allow-once"),
            "perm-failed": .failed(
                optionId: "allow-once",
                reason: "The coordinator chat is not running."
            ),
        ])
    }

    static func items() -> [CoordinatorChatItem] {
        var seq: UInt64 = 0
        func next() -> UInt64 {
            seq += 1
            return seq
        }
        func tool(
            _ id: String,
            status: CoordinatorChatToolStatus,
            title: String,
            kind: CoordinatorChatToolKind,
            name: String,
            input: String?,
            output: String? = nil,
            nonExecutionKind: String? = nil,
            parent: String? = nil
        ) -> CoordinatorChatItem {
            let n = next()
            return CoordinatorChatItem(
                id: id,
                seq: n,
                updatedSeq: n,
                tsMs: 1_795_000_000_000 + n,
                kind: .toolCall(CoordinatorChatToolCallItem(
                    toolCallId: "call-\(id)",
                    blockedByAutoMode: false,
                    status: status,
                    title: title,
                    toolKind: kind,
                    input: input,
                    nonExecutionKind: nonExecutionKind,
                    output: output,
                    parentToolCallId: parent,
                    toolName: name
                ))
            )
        }
        func permission(
            _ id: String,
            title: String,
            resolution: CoordinatorChatPermissionResolution
        ) -> CoordinatorChatItem {
            let n = next()
            return CoordinatorChatItem(
                id: id,
                seq: n,
                updatedSeq: n,
                tsMs: 1_795_000_000_000 + n,
                kind: .permissionRequest(CoordinatorChatPermissionRequestItem(
                    requestId: id.replacingOccurrences(of: "item-", with: ""),
                    options: [
                        CoordinatorChatPermissionOption(
                            optionId: "allow-once", optionKind: .allowOnce, name: "Yes"
                        ),
                        CoordinatorChatPermissionOption(
                            optionId: "allow-always", optionKind: .allowAlways, name: "Always allow"
                        ),
                        CoordinatorChatPermissionOption(
                            optionId: "reject-once", optionKind: .rejectOnce, name: "No"
                        ),
                    ],
                    resolution: resolution,
                    title: title,
                    toolKind: .execute,
                    input: title,
                    toolCallId: nil
                ))
            )
        }

        let longListing = (1...6).map { "drwxr-xr-x  staff  dir-\($0)" }.joined(separator: "\n")
        let thoughtSeq = next()
        return [
            tool("pending", status: .pending, title: "Read CLAUDE.md", kind: .read, name: "Read",
                 input: #"{"file_path":"CLAUDE.md"}"#),
            tool("running", status: .inProgress, title: "boss work list --json", kind: .execute,
                 name: "Bash", input: #"{"command":"boss work list --json"}"#),
            tool("completed", status: .completed, title: "ls -l tools/boss", kind: .execute,
                 name: "Bash", input: #"{"command":"ls -l tools/boss"}"#,
                 output: "```\n\(longListing)\n```"),
            tool("failed", status: .failed, title: "cat missing.txt", kind: .execute, name: "Bash",
                 input: #"{"command":"cat missing.txt"}"#,
                 output: "```\ncat: missing.txt: No such file or directory\n```"),
            tool("truncated", status: .completed, title: "git log --stat", kind: .execute,
                 name: "Bash", input: #"{"command":"git log --stat"}"#,
                 output: "```\ncommit 0a1b2c3\ncommit 4d5e6f7\n```\n… truncated: 2000 of 48211 characters shown"),
            tool("not-run", status: .failed, title: "rm -rf build", kind: .execute, name: "Bash",
                 input: #"{"command":"rm -rf build"}"#, output: "Permission denied.",
                 nonExecutionKind: "permission-rule"),
            tool("nested", status: .completed, title: "Grep TODO", kind: .search, name: "Grep",
                 input: #"{"pattern":"TODO"}"#, output: "```\n3 matches\n```", parent: "call-running"),
            CoordinatorChatItem(
                id: "thought",
                seq: thoughtSeq,
                updatedSeq: thoughtSeq,
                tsMs: 1_795_000_000_000 + thoughtSeq,
                kind: .thought(CoordinatorChatThoughtItem(
                    text: "Fixture reasoning text, shown only when the agent sends some."
                ))
            ),
            permission("item-perm-pending", title: "touch probe.txt", resolution: .pending),
            permission("item-perm-sending", title: "touch sending.txt", resolution: .pending),
            permission("item-perm-failed", title: "touch failed.txt", resolution: .pending),
            permission("item-perm-allowed", title: "touch allowed.txt",
                       resolution: .selected(optionId: "allow-once", optionName: "Yes")),
            permission("item-perm-rejected", title: "touch rejected.txt",
                       resolution: .selected(optionId: "reject-once", optionName: "No")),
            permission("item-perm-withdrawn", title: "touch withdrawn.txt",
                       resolution: .cancelled(withdrawn: true)),
            permission("item-perm-cancelled", title: "touch cancelled.txt",
                       resolution: .cancelled(withdrawn: false)),
        ]
    }
}
