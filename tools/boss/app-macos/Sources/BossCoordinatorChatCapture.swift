import AppKit
import SwiftUI

/// Quiet fixture capture for the native SwiftUI coordinator chat panel:
/// - `--capture-reveal-state=coordinator-chat --capture-to <png>`: renders the
///   conversation list populated from fixture items (session start, engine
///   brief, coordinator markdown with work-item links and code blocks, generic
///   collapsed tool/unknown rows, operator and peer messages, compaction and
///   login/error notices, turn boundaries, and a split streaming tail), plus
///   the status row, a composer draft with image chips (one rejected inline),
///   a queued and a failed message, and a sent operator thumbnail.
/// - `--capture-reveal-state=coordinator-chat-failed --capture-to <png>`:
///   renders the inline failure state with its "Switch to terminal coordinator"
///   action.
/// - `--capture-reveal-state=coordinator-chat-activity --capture-to <png>`:
///   renders tool rows in every status (pending, running, completed, failed,
///   not run, nested, truncated output, expanded input/output) and permission
///   cards in every outcome (pending, sending, send failed, answered, rejected,
///   withdrawn, cancelled with the turn).
/// Add `--capture-background-agents` to capture agent lifecycle rows; the
/// activity scenario expands their nested tools and the conversation scenario
/// keeps them collapsed. `--capture-background-agents-popover` renders the
/// status row's background-agents popover content over the same fixture.
/// - `--capture-reveal-state=coordinator-chat-reveal-picker --capture-to <png>`:
///   renders the short-id picker banner when a `T<n>` link matches more than
///   one product.
/// Add `--capture-composer-draft=wrapped|newlines|overflow` to inspect composer
/// growth at the normal pane width, including its internal scrolling cap.
@MainActor
enum BossCoordinatorChatCapture {
    static let conversationStateName = "coordinator-chat"
    static let failedStateName = "coordinator-chat-failed"
    static let activityStateName = "coordinator-chat-activity"
    static let revealPickerStateName = "coordinator-chat-reveal-picker"

    enum Scenario {
        case conversation
        case failed
        case activity
        case revealPicker
    }

    private static var window: NSWindow?

    private static func fixtureUsage() -> CoordinatorChatUsage {
        let arg = CommandLine.arguments.first { $0.hasPrefix("--capture-context-limit=") }
            .map { String($0.dropFirst("--capture-context-limit=".count)) }
        switch arg {
        case "window":
            return CoordinatorChatUsage(
                size: 1_000_000,
                used: 161_042,
                limitKind: .contextWindow,
                costAmount: 0.14,
                costCurrency: "USD",
                model: "claude-opus-4-6"
            )
        case "unreported":
            return CoordinatorChatUsage(
                size: 0,
                used: 161_042,
                limitKind: nil,
                costAmount: 0.14,
                costCurrency: "USD",
                model: "claude-opus-4-6"
            )
        default:
            return CoordinatorChatUsage(
                size: 367_000,
                used: 161_042,
                limitKind: .autoCompact,
                costAmount: 0.14,
                costCurrency: "USD",
                model: "claude-opus-4-6"
            )
        }
    }

    static func start(path: String, scenario: Scenario) {
        guard BossCaptureArgs.shared.isCaptureMode, BossEnginePaths.isIsolatedInstance else { return }
        let model = CoordinatorChatModel()
        let captureBackgroundAgentsPopover = CommandLine.arguments.contains("--capture-background-agents-popover")
        let captureAgents = CommandLine.arguments.contains("--capture-background-agents")
            || captureBackgroundAgentsPopover
        let captureAutoUpgradeNotice = CommandLine.arguments.contains("--capture-auto-upgrade-notice")
        let captureCodeBlocks = CommandLine.arguments.contains("--capture-code-blocks")
        let captureCrossSessionHistory = CommandLine.arguments.contains("--capture-cross-session-history")
        let captureCrossSessionLoading = CommandLine.arguments.contains("--capture-cross-session-loading")
        if captureCrossSessionHistory || captureCrossSessionLoading {
            loadCrossSessionHistoryFixture(into: model, loadingOlder: captureCrossSessionLoading)
        } else if captureCodeBlocks {
            model.loadFixture(
                items: codeBlockFixtureItems(),
                state: CoordinatorChatConnectionState(
                    authState: .authenticated,
                    cancelRequested: false,
                    lastSeq: 3,
                    phase: .idle,
                    supportsAsyncTasks: true,
                    supportsBackgroundSubagents: true,
                    agentName: "claude-agent-acp",
                    agentVersion: "0.110.0-boss.2",
                    mode: "auto",
                    model: "claude-opus-4-6",
                    sessionId: "fixture-session-code-blocks",
                    usage: fixtureUsage()
                ),
                inProgress: nil
            )
        } else if captureAutoUpgradeNotice {
            model.loadFixture(
                items: [
                    CoordinatorChatItem(
                        id: "notice-1",
                        seq: 1,
                        updatedSeq: 1,
                        tsMs: 1_795_000_000_001,
                        kind: .notice(CoordinatorChatNoticeItem(
                            noticeKind: .sessionStarted,
                            text: "Coordinator session started",
                            postTokens: nil,
                            preTokens: nil,
                            trigger: nil
                        ))
                    ),
                    CoordinatorChatItem(
                        id: "intent-notice-1",
                        seq: 2,
                        updatedSeq: 2,
                        tsMs: 1_795_000_000_002,
                        kind: .notice(CoordinatorChatNoticeItem(
                            noticeKind: .info,
                            text: "Coordinator upgraded automatically from 2.1.300 to 2.1.337 while idle.",
                            postTokens: nil,
                            preTokens: nil,
                            trigger: nil
                        ))
                    ),
                    CoordinatorChatItem(
                        id: "intent-notice-2",
                        seq: 3,
                        updatedSeq: 3,
                        tsMs: 1_795_000_000_003,
                        kind: .notice(CoordinatorChatNoticeItem(
                            noticeKind: .info,
                            text: "Coordinator upgraded automatically while idle (Claude Code 2.1.300 to 2.1.337, ACP adapter 0.110.0-boss.1 to 0.110.0-boss.2).",
                            postTokens: nil,
                            preTokens: nil,
                            trigger: nil
                        ))
                    ),
                    CoordinatorChatItem(
                        id: "msg-4",
                        seq: 4,
                        updatedSeq: 4,
                        tsMs: 1_795_000_000_004,
                        kind: .message(CoordinatorChatMessageItem(
                            role: .coordinator,
                            text: "Ready on the upgraded session with your latest handoff loaded.",
                            clientMessageId: nil,
                            messageId: "m-4",
                            sender: nil
                        ))
                    ),
                ],
                state: CoordinatorChatConnectionState(
                    authState: .authenticated,
                    cancelRequested: false,
                    lastSeq: 4,
                    phase: .idle,
                    supportsAsyncTasks: true,
                    supportsBackgroundSubagents: true,
                    agentName: "claude-agent-acp",
                    agentVersion: "0.110.0-boss.2",
                    mode: "auto",
                    model: "claude-opus-4-6",
                    sessionId: "fixture-session-upgraded",
                    usage: fixtureUsage()
                ),
                inProgress: nil
            )
        } else if CommandLine.arguments.contains("--capture-agent-messages") {
            model.loadFixture(items: BossCoordinatorChatSourceFixtures.items())
        } else if captureAgents || CommandLine.arguments.contains("--capture-foreground-agents") {
            BossCoordinatorChatAgentFixtures.load(
                into: model, foreground: CommandLine.arguments.contains("--capture-foreground-agents")
            )
        } else if CommandLine.arguments.contains("--capture-engine-control") {
            // `--capture-engine-control-unflagged` sets hidden_from_chat=false
            // to show how an unflagged engine control message appears.
            let flagged = !CommandLine.arguments.contains("--capture-engine-control-unflagged")
            func message(_ seq: UInt64, _ role: CoordinatorChatMessageRole, _ text: String, hidden: Bool = false)
                -> CoordinatorChatItem {
                CoordinatorChatItem(
                    id: "msg-\(seq)", seq: seq, updatedSeq: seq, tsMs: 1_795_000_000_000 + seq,
                    kind: .message(CoordinatorChatMessageItem(
                        role: role, text: text, clientMessageId: nil, messageId: nil, sender: nil,
                        hiddenFromChat: hidden
                    ))
                )
            }
            model.loadFixture(items: [
                message(1, .operator, "Reset the coordinator and keep my handoff."),
                message(
                    2, .engine,
                    "[Boss handoff authorization id=fde29c1a] Run boss handoff verify --authorization fde29c1a. "
                        + "Only if it succeeds, use boss handoff write --authorization [redacted] - for rolling handoff writes.",
                    hidden: flagged
                ),
                CoordinatorChatItem(
                    id: "tool-3", seq: 3, updatedSeq: 3, tsMs: 1_795_000_000_003,
                    kind: .toolCall(CoordinatorChatToolCallItem(
                        toolCallId: "tc-3", blockedByAutoMode: false, status: .completed,
                        title: "boss handoff verify --authorization fde29c1a", toolKind: .execute,
                        input: nil, nonExecutionKind: nil, output: nil, parentToolCallId: nil, toolName: "Bash"
                    ))
                ),
                message(4, .coordinator, "Handoff authorization verified; I will write the handoff now."),
            ])
        } else if scenario == .activity {
            BossCoordinatorChatActivityFixtures.load(into: model)
        } else if scenario == .revealPicker {
            model.loadFixture(
                items: [
                    CoordinatorChatItem(
                        id: "msg-coord-1",
                        seq: 1,
                        updatedSeq: 1,
                        tsMs: 1_700_000_000_000,
                        kind: .message(CoordinatorChatMessageItem(
                            role: .coordinator,
                            text: "Filed T42 for the digest fix.",
                            clientMessageId: nil,
                            messageId: "m-coord-1",
                            sender: nil
                        ))
                    )
                ],
                inProgress: nil,
                failureReason: nil
            )
            model.loadRevealPickerFixture(
                message: "T42 exists in Flunge, Boss and isse — which one?",
                candidates: [
                    WorkItemRevealChoice(
                        id: "task_flunge",
                        name: "Automated PR review found 5 finding(s) requiring attention.",
                        productName: "Flunge",
                        status: "done"
                    ),
                    WorkItemRevealChoice(
                        id: "task_boss",
                        name: "Native chat: short id links across products",
                        productName: "Boss",
                        status: "done"
                    ),
                    WorkItemRevealChoice(
                        id: "task_isse",
                        name: "Fix stale content manifest digest on main that fails the release build",
                        productName: "isse",
                        status: "active"
                    )
                ]
            )
        } else if scenario == .failed {
            model.loadFixture(
                items: [],
                state: CoordinatorChatConnectionState(
                    authState: .unauthenticated,
                    cancelRequested: false,
                    lastSeq: 1,
                    phase: .failed(
                        reason: "Claude login required: run `claude login` in a terminal, or verify `claude-agent-acp` is installed."
                    ),
                    supportsAsyncTasks: false,
                    supportsBackgroundSubagents: false,
                    agentName: nil,
                    agentVersion: nil,
                    mode: nil,
                    model: nil,
                    sessionId: nil,
                    usage: nil
                ),
                inProgress: nil,
                failureReason: "Claude login required: run `claude login` in a terminal, or verify `claude-agent-acp` is installed."
            )
        } else {
            let screenshot = writeFixturePNG()
            if let screenshot,
               let stored = CoordinatorChatImagePaths.fileURL(
                   generation: "fixture-gen-1",
                   relativePath: "images/1-0.image"
               )
            {
                try? FileManager.default.createDirectory(
                    at: stored.deletingLastPathComponent(),
                    withIntermediateDirectories: true
                )
                if !FileManager.default.fileExists(atPath: stored.path) {
                    try? FileManager.default.copyItem(at: screenshot, to: stored)
                }
            }
            model.loadFixture(
                items: fixtureItems(),
                state: CoordinatorChatConnectionState(
                    authState: .authenticated,
                    cancelRequested: false,
                    lastSeq: 40,
                    phase: .working,
                    supportsAsyncTasks: true,
                    supportsBackgroundSubagents: true,
                    agentName: "claude-agent-acp",
                    agentVersion: "0.110.0-boss.2",
                    mode: "auto",
                    model: "claude-opus-4-6",
                    sessionId: "fixture-session-1",
                    usage: fixtureUsage()
                ),
                inProgress: CoordinatorChatInProgressMessage(
                    itemId: "msg-38",
                    startedSeq: 38,
                    updatedSeq: 40,
                    role: .coordinator,
                    text: """
                    Completed paragraph settled into its own block before the tail grows.

                    Checking remaining tasks under P7 and streaming the final summary…
                    """
                )
            )
            // Input side: one message queued behind the running turn, one that
            // failed, and a draft in the composer.
            let chipURL = screenshot ?? URL(fileURLWithPath: "/tmp/boss-chat-capture-missing.png")
            model.loadSendFixture(
                draft: "Also check whether the PR still needs a review before the rebase.",
                draftAttachments: [
                    CoordinatorChatDraftAttachment(
                        id: "chip-ok",
                        fileURL: chipURL,
                        filename: "screenshot.png",
                        isStaged: false
                    ),
                    CoordinatorChatDraftAttachment(
                        id: "chip-rejected",
                        fileURL: chipURL,
                        filename: "notes.pdf",
                        isStaged: false,
                        rejection: .unsupportedFormat
                    ),
                ],
                outgoing: [
                    CoordinatorChatOutgoingMessage(
                        clientMessageId: "fixture-queued",
                        text: "/compact keep the project notes",
                        status: .queued,
                        attachments: screenshot.map {
                            [CoordinatorChatDraftAttachment(
                                id: "queued-shot",
                                fileURL: $0,
                                filename: "screenshot.png",
                                isStaged: false
                            )]
                        } ?? []
                    ),
                    CoordinatorChatOutgoingMessage(
                        clientMessageId: "fixture-failed",
                        text: "Then rebase the branch onto main.",
                        status: .failed(reason: "The coordinator chat is not running.")
                    ),
                ]
            )
        }

        let draftScenario = CommandLine.arguments.first { $0.hasPrefix("--capture-composer-draft=") }
            .map { String($0.dropFirst("--capture-composer-draft=".count)) }
        switch draftScenario {
        case "wrapped":
            model.draft = "Please check that this longer message grows as the words wrap onto a third line, with the entire final line visible above the bottom border."
        case "newlines":
            model.draft = "First line\nSecond line\nThird line\n"
        case "overflow":
            model.draft = (1...20).map { "Line \($0): a long draft scrolls internally." }.joined(separator: "\n")
        default:
            break
        }

        let size: NSSize
        if captureCrossSessionHistory || captureCrossSessionLoading {
            size = NSSize(width: 440, height: 920)
        } else if captureCodeBlocks {
            size = NSSize(width: 440, height: 760)
        } else if captureAutoUpgradeNotice {
            size = NSSize(width: 420, height: 520)
        } else if captureBackgroundAgentsPopover {
            size = NSSize(width: 480, height: 640)
        } else if captureAgents {
            size = NSSize(width: 480, height: scenario == .activity ? 1900 : 1100)
        } else {
            size = switch scenario {
            case .failed: NSSize(width: 420, height: 420)
            case .conversation: NSSize(width: 420, height: 1020)
            case .activity: NSSize(width: 420, height: 2000)
            case .revealPicker: NSSize(width: 420, height: 560)
            }
        }
        if CommandLine.arguments.contains("--capture-api-retry") {
            var state = model.connectionState
            state.apiRetry = CoordinatorChatApiRetry(
                attempt: 3, maxRetries: 10, retryDelayMs: 534,
                message: "Connection dropped (ECONNRESET)"
            )
            model.apply(CoordinatorChatTopicEvent(generation: model.generation ?? "fixture", update: .state(state)))
        }

        let captureUpdateBanner = CommandLine.arguments.contains("--capture-update-banner")
        let captureWindow = NSWindow(
            contentRect: NSRect(origin: .zero, size: size),
            styleMask: [.titled],
            backing: .buffered,
            defer: false
        )
        captureWindow.title = "Boss [agent capture]"
        let rootView = VStack(spacing: 0) {
            if captureUpdateBanner {
                CoordinatorUpdateBanner(
                    installedClaudeVersion: "2.1.337",
                    installedAdapterVersion: "0.110.0-boss.3",
                    willAutoUpgradeWhenIdle: true,
                    onReset: {}
                )
            }
            CoordinatorChatPanel(model: model)
                .environment(\.coordinatorChatDetailsStartExpanded, scenario == .activity)
        }
        .overlay(alignment: .bottomLeading) {
            // A real popover lives in its own window, which a window capture
            // does not include; render its content where it anchors instead.
            if captureBackgroundAgentsPopover {
                CoordinatorChatBackgroundAgentsPopover(model: model)
                    .background(.regularMaterial, in: RoundedRectangle(cornerRadius: 10))
                    .overlay(RoundedRectangle(cornerRadius: 10).stroke(Color.primary.opacity(0.15)))
                    .shadow(color: .black.opacity(0.2), radius: 8, y: 3)
                    .padding(.leading, 40)
                    .padding(.bottom, 130)
            }
        }
        .frame(width: size.width, height: size.height)
        captureWindow.contentView = NSHostingView(rootView: rootView)
        window = captureWindow
        captureWindow.contentView?.layoutSubtreeIfNeeded()

        DispatchQueue.main.asyncAfter(deadline: .now() + BossCaptureArgs.shared.captureAfter) {
            do {
                try BossWindowCapture.captureWindow(captureWindow, to: path)
                NSApp.terminate(nil)
            } catch {
                fputs("coordinator chat capture failed: \(error)\n", stderr)
                exit(1)
            }
        }
    }

    private static func codeBlockFixtureItems() -> [CoordinatorChatItem] {
        [
            CoordinatorChatItem(
                id: "cb-engine-1",
                seq: 1,
                updatedSeq: 1,
                tsMs: 1_795_000_000_001,
                kind: .message(CoordinatorChatMessageItem(
                    role: .engine,
                    text: """
                    Environment check:
                    ```bash
                    export CACHE_DIR="/var/lib/buildkite-agent"
                    ```
                    """,
                    clientMessageId: nil,
                    messageId: nil,
                    sender: nil
                ))
            ),
            CoordinatorChatItem(
                id: "cb-user-2",
                seq: 2,
                updatedSeq: 2,
                tsMs: 1_795_000_000_002,
                kind: .message(CoordinatorChatMessageItem(
                    role: .operator,
                    text: """
                    Run this setup command:
                    ```bash
                    sudo install -d -o nativelink-publisher -m 0700 /etc/buildkite-agent-nativelink-cache
                    ```
                    """,
                    clientMessageId: "client-cb-2",
                    messageId: nil,
                    sender: nil
                ))
            ),
            CoordinatorChatItem(
                id: "cb-coord-3",
                seq: 3,
                updatedSeq: 3,
                tsMs: 1_795_000_000_003,
                kind: .message(CoordinatorChatMessageItem(
                    role: .coordinator,
                    text: """
                    Here is the multi-line script with a long line and heredoc:

                    ```bash
                    sudo install -d -o nativelink-publisher -m 0700 /etc/buildkite-agent-nativelink-cache && echo "ready"
                    cat <<'EOF' > /etc/buildkite-agent-nativelink-cache/env
                    ENDPOINT="https://cache.internal.example:443"
                    EOF
                    ```
                    """,
                    clientMessageId: nil,
                    messageId: "m-cb-3",
                    sender: nil
                ))
            ),
        ]
    }

    static func fixtureItems() -> [CoordinatorChatItem] {
        [
            CoordinatorChatItem(
                id: "notice-1",
                seq: 1,
                updatedSeq: 1,
                tsMs: 1_795_000_000_001,
                kind: .notice(CoordinatorChatNoticeItem(
                    noticeKind: .sessionStarted,
                    text: "Coordinator session started",
                    postTokens: nil,
                    preTokens: nil,
                    trigger: nil
                ))
            ),
            CoordinatorChatItem(
                id: "intent-notice-1",
                seq: 1,
                updatedSeq: 1,
                tsMs: 1_795_000_000_001,
                kind: .notice(CoordinatorChatNoticeItem(
                    noticeKind: .info,
                    text: "Coordinator upgraded automatically from 2.1.300 to 2.1.337 while idle.",
                    postTokens: nil,
                    preTokens: nil,
                    trigger: nil
                ))
            ),
            CoordinatorChatItem(
                id: "msg-2",
                seq: 2,
                updatedSeq: 2,
                tsMs: 1_795_000_000_002,
                kind: .message(CoordinatorChatMessageItem(
                    role: .engine,
                    text: "**Session-start brief:** Fresh handoff loaded for project P7. Review open work items and confirm readiness.",
                    clientMessageId: nil,
                    messageId: nil,
                    sender: nil
                ))
            ),
            CoordinatorChatItem(
                id: "tool-5",
                seq: 5,
                updatedSeq: 7,
                tsMs: 1_795_000_000_005,
                kind: .toolCall(CoordinatorChatToolCallItem(
                    toolCallId: "toolu_1",
                    blockedByAutoMode: false,
                    status: .completed,
                    title: "boss work list --json",
                    toolKind: .execute,
                    input: #"{"command":"boss work list --json"}"#,
                    nonExecutionKind: nil,
                    output: "[]",
                    parentToolCallId: nil,
                    toolName: "Bash"
                ))
            ),
            CoordinatorChatItem(
                id: "msg-10",
                seq: 10,
                updatedSeq: 10,
                tsMs: 1_795_000_000_010,
                kind: .message(CoordinatorChatMessageItem(
                    role: .coordinator,
                    text: """
                    Ready. Reviewed P7 and found T42 waiting for verification.

                    Inline code like `boss task show T42` stays plain text while T42 and (P7) become clickable reveal links:

                    ```swift
                    let untouched = "T42"
                    ```
                    """,
                    clientMessageId: nil,
                    messageId: "m-10",
                    sender: nil
                ))
            ),
            CoordinatorChatItem(
                id: "turn-12",
                seq: 12,
                updatedSeq: 12,
                tsMs: 1_795_000_000_012,
                kind: .turnBoundary(CoordinatorChatTurnBoundaryItem(
                    agentInitiated: false,
                    error: nil,
                    origin: .engine,
                    stopReason: "end_turn"
                ))
            ),
            CoordinatorChatItem(
                id: "msg-15",
                seq: 15,
                updatedSeq: 15,
                tsMs: 1_795_000_000_015,
                kind: .message(CoordinatorChatMessageItem(
                    role: .operator,
                    text: "Summarize what is blocked in P7 and check if T18 needs a rebase.",
                    clientMessageId: "client-1",
                    messageId: nil,
                    sender: nil,
                    images: [
                        CoordinatorChatMessageImage(
                            path: "images/1-0.image",
                            mimeType: "image/png",
                            filename: "screenshot.png",
                            byteLen: 1200,
                            pixelWidth: 80,
                            pixelHeight: 48
                        ),
                    ]
                ))
            ),
            CoordinatorChatItem(
                id: "notice-20",
                seq: 20,
                updatedSeq: 21,
                tsMs: 1_795_000_000_020,
                kind: .notice(CoordinatorChatNoticeItem(
                    noticeKind: .compaction,
                    text: "Context compacted (manual: 42602 → 7073 tokens)",
                    postTokens: 7073,
                    preTokens: 42602,
                    trigger: "manual"
                ))
            ),
            CoordinatorChatItem(
                id: "msg-24",
                seq: 24,
                updatedSeq: 24,
                tsMs: 1_795_000_000_024,
                kind: .message(CoordinatorChatMessageItem(
                    role: .peer,
                    text: "Cross-session update: rebase check completed on T18.",
                    clientMessageId: nil,
                    messageId: nil,
                    sender: "worker-peer"
                ))
            ),
            CoordinatorChatItem(
                id: "msg-26",
                seq: 26,
                updatedSeq: 26,
                tsMs: 1_795_000_000_026,
                kind: .message(CoordinatorChatMessageItem(
                    role: .coordinator,
                    text: "Noted peer status for T18.",
                    clientMessageId: nil,
                    messageId: "m-26",
                    sender: nil
                ))
            ),
            CoordinatorChatItem(
                id: "turn-28",
                seq: 28,
                updatedSeq: 29,
                tsMs: 1_795_000_000_028,
                kind: .turnBoundary(CoordinatorChatTurnBoundaryItem(
                    agentInitiated: true,
                    error: nil,
                    origin: .peer,
                    stopReason: "completed"
                ))
            ),
            CoordinatorChatItem(
                id: "future-32",
                seq: 32,
                updatedSeq: 32,
                tsMs: 1_795_000_000_032,
                kind: .unknown(rawType: "structured_card_v2")
            ),
            CoordinatorChatItem(
                id: "notice-34",
                seq: 34,
                updatedSeq: 34,
                tsMs: 1_795_000_000_034,
                kind: .notice(CoordinatorChatNoticeItem(
                    noticeKind: .error,
                    text: "Transient adapter warning recovered.",
                    postTokens: nil,
                    preTokens: nil,
                    trigger: nil
                ))
            ),
            CoordinatorChatItem(
                id: "notice-36",
                seq: 36,
                updatedSeq: 36,
                tsMs: 1_795_000_000_036,
                kind: .notice(CoordinatorChatNoticeItem(
                    noticeKind: .loginRequired,
                    text: "Claude CLI is not authenticated.",
                    postTokens: nil,
                    preTokens: nil,
                    trigger: nil
                ))
            ),
        ]
    }

    static func writeFixturePNG() -> URL? {
        let width = 80
        let height = 48
        guard let rep = NSBitmapImageRep(
            bitmapDataPlanes: nil,
            pixelsWide: width,
            pixelsHigh: height,
            bitsPerSample: 8,
            samplesPerPixel: 4,
            hasAlpha: true,
            isPlanar: false,
            colorSpaceName: .deviceRGB,
            bytesPerRow: 0,
            bitsPerPixel: 0
        ) else { return nil }
        NSGraphicsContext.saveGraphicsState()
        NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: rep)
        NSColor.systemBlue.setFill()
        NSBezierPath(rect: NSRect(x: 0, y: 0, width: width, height: height)).fill()
        NSGraphicsContext.restoreGraphicsState()
        let image = NSImage(size: NSSize(width: width, height: height))
        image.addRepresentation(rep)
        return CoordinatorChatImageStaging.stagePNG(image, filename: "screenshot.png")?.fileURL
    }

    private static func loadCrossSessionHistoryFixture(
        into model: CoordinatorChatModel,
        loadingOlder: Bool
    ) {
        let baseTs: UInt64 = 1_795_000_000_000
        func msg(
            id: String,
            seq: UInt64,
            tsOffsetMs: UInt64,
            role: CoordinatorChatMessageRole,
            text: String
        ) -> CoordinatorChatItem {
            CoordinatorChatItem(
                id: id,
                seq: seq,
                updatedSeq: seq,
                tsMs: baseTs + tsOffsetMs,
                kind: .message(CoordinatorChatMessageItem(
                    role: role,
                    text: text,
                    clientMessageId: nil,
                    messageId: nil,
                    sender: nil
                ))
            )
        }

        let dividers: [CoordinatorChatSessionDivider] = [
            CoordinatorChatSessionDivider(
                sessionId: "chs_claude_imported",
                driver: "claude",
                sourceKind: "claude_transcript",
                startedAtMs: baseTs,
                endedAtMs: baseTs + 300_000,
                generationId: nil,
                handoffWriteId: nil,
                spawnToken: nil,
                startReason: nil
            ),
            CoordinatorChatSessionDivider(
                sessionId: "gen:gen-rotated",
                driver: "claude",
                sourceKind: "chat_generation",
                startedAtMs: baseTs + 600_000,
                endedAtMs: baseTs + 900_000,
                generationId: "gen-rotated",
                handoffWriteId: "hw_9f2a1c",
                spawnToken: "tok-2",
                startReason: "recreate_context_size_rotation"
            ),
            CoordinatorChatSessionDivider(
                sessionId: "gen:gen-codex",
                driver: "codex",
                sourceKind: "chat_generation",
                startedAtMs: baseTs + 1_200_000,
                endedAtMs: baseTs + 1_500_000,
                generationId: "gen-codex",
                handoffWriteId: "hw_b41d0e",
                spawnToken: "tok-3",
                startReason: "recreate_model_mismatch"
            ),
            CoordinatorChatSessionDivider(
                sessionId: "gen:gen-live",
                driver: "claude",
                sourceKind: "chat_generation",
                startedAtMs: baseTs + 1_800_000,
                endedAtMs: nil,
                generationId: "gen-live",
                handoffWriteId: nil,
                spawnToken: "tok-4",
                startReason: "recreate_operator_reset_without_handoff"
            ),
        ]

        let historyItems: [CoordinatorChatHistoricalItem] = [
            CoordinatorChatHistoricalItem(
                itemUid: "chs_claude_imported:msg-1",
                sessionId: "chs_claude_imported",
                turnUid: "chs_claude_imported:turn:1",
                compactionBefore: false,
                createdAtMs: baseTs + 1_000,
                item: msg(
                    id: "msg-1", seq: 1, tsOffsetMs: 1_000, role: .operator,
                    text: "Audit the Buildkite cache latency before we switch storage backends."
                ),
                itemSeq: 1
            ),
            CoordinatorChatHistoricalItem(
                itemUid: "chs_claude_imported:msg-2",
                sessionId: "chs_claude_imported",
                turnUid: "chs_claude_imported:turn:1",
                compactionBefore: false,
                createdAtMs: baseTs + 5_000,
                item: msg(
                    id: "msg-2", seq: 2, tsOffsetMs: 5_000, role: .coordinator,
                    text: "Collected baseline p95 download timings across the macOS and Linux runners."
                ),
                itemSeq: 2
            ),
            CoordinatorChatHistoricalItem(
                itemUid: "chs_claude_imported:msg-3",
                sessionId: "chs_claude_imported",
                turnUid: "chs_claude_imported:turn:2",
                compactionBefore: true,
                createdAtMs: baseTs + 120_000,
                item: msg(
                    id: "msg-3", seq: 3, tsOffsetMs: 120_000, role: .operator,
                    text: "Great — keep the dual-CAS migration notes in the handoff."
                ),
                itemSeq: 3
            ),
            CoordinatorChatHistoricalItem(
                itemUid: "gen:gen-rotated:msg-1",
                sessionId: "gen:gen-rotated",
                turnUid: "gen:gen-rotated:turn:1",
                compactionBefore: false,
                createdAtMs: baseTs + 601_000,
                item: msg(
                    id: "msg-1", seq: 1, tsOffsetMs: 601_000, role: .coordinator,
                    text: "Picked up after the 150k context rotation with the saved handoff. Ready to continue."
                ),
                itemSeq: 1
            ),
            CoordinatorChatHistoricalItem(
                itemUid: "gen:gen-codex:msg-1",
                sessionId: "gen:gen-codex",
                turnUid: "gen:gen-codex:turn:1",
                compactionBefore: false,
                createdAtMs: baseTs + 1_201_000,
                item: msg(
                    id: "msg-1", seq: 1, tsOffsetMs: 1_201_000, role: .coordinator,
                    text: "Switched to Codex and verified the remote cache health check."
                ),
                itemSeq: 1
            ),
        ]

        let liveItems: [CoordinatorChatItem] = [
            CoordinatorChatItem(
                id: "notice-1",
                seq: 1,
                updatedSeq: 1,
                tsMs: baseTs + 1_800_100,
                kind: .notice(CoordinatorChatNoticeItem(
                    noticeKind: .sessionStarted,
                    text: "Coordinator session started",
                    postTokens: nil,
                    preTokens: nil,
                    trigger: nil
                ))
            ),
            msg(
                id: "msg-1", seq: 2, tsOffsetMs: 1_801_000, role: .operator,
                text: "Confirm the earlier sessions are still visible above this reset."
            ),
            msg(
                id: "msg-2", seq: 3, tsOffsetMs: 1_802_000, role: .coordinator,
                text: "Everything from the imported transcript, context rotation, and Codex switch remains in the timeline above."
            ),
        ]

        model.loadCrossSessionFixture(
            historyItems: historyItems,
            sessionDividers: dividers,
            nextCursor: "1795000001000:1:chs_claude_imported:msg-1",
            liveGeneration: "gen-live",
            liveItems: liveItems,
            state: CoordinatorChatConnectionState(
                authState: .authenticated,
                cancelRequested: false,
                lastSeq: 3,
                phase: .idle,
                supportsAsyncTasks: true,
                supportsBackgroundSubagents: true,
                agentName: "claude-agent-acp",
                agentVersion: "0.110.0-boss.2",
                mode: "auto",
                model: "claude-opus-4-6",
                sessionId: "fixture-session-live",
                usage: fixtureUsage()
            ),
            isLoadingOlderHistory: loadingOlder
        )
    }
}
