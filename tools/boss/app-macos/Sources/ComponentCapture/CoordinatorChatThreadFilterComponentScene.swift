import SwiftUI

/// Unfiltered badged chat, a multi-session filtered thread, and the
/// off-filter permission warning — the visual states this change adds.
@MainActor
enum CoordinatorChatThreadFilterComponentScene {
    static let scene = ComponentCaptureScene(
        name: "coordinator-chat-thread-filter",
        summary: "Thread badges, filtered multi-session timeline, off-filter permission banner, peer card, and background-agents popover",
        defaultSize: CGSize(width: 560, height: 640),
        states: [
            "unfiltered-badged",
            "filtered-multi-session",
            "filtered-activity",
            "off-filter-permission",
            "peer-turn-source",
            "background-agents",
            "filtered-loading",
            "filtered-empty",
            "filtered-thread-merged",
        ]
    ) { context in
        let state = context.state ?? "unfiltered-badged"
        let model = makeModel(state: state)
        if state == "background-agents" {
            let now = Date()
            return AnyView(
                CoordinatorChatBackgroundAgentsList(
                    snapshot: model.backgroundAgentsSnapshot(now: now),
                    now: now,
                    badgesFor: { uid in model.threadBadges(forItemUid: uid) }
                )
                .padding(16)
                .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
                .background(Color(nsColor: .windowBackgroundColor))
            )
        }
        return AnyView(HostedCoordinatorChatPanel(model: model))
    }

    private static let productId = "prod_cache"
    private static let labels = ["proj_cas": "P7", "task_backend": "T12"]

    private static func makeModel(state: String) -> CoordinatorChatModel {
        // The stubbed fetch leaves the filtered initial page pending.
        let model = CoordinatorChatModel()
        model.fetchHistory = { _, _, _ in "hist-pending" }
        let threads = model.threads
        threads.revealLabel = { link in labels[link.targetId] }
        threads.loadFixture(
            threads: fixtureThreads(),
            selectedProductId: productId,
            productSlugs: [productId: "cache", "prod_rollout": "rollout"]
        )

        let olderAsk = message("old-ask", 1, .operator, "Should we split the CAS backends before the cache cutover?", tsMs: 1_700_000_000_000)
        let olderReply = message("old-reply", 2, .coordinator, "Yes. Keep the old shard up until both new backends pass compare.", tsMs: 1_700_000_100_000)
        let flagsAsk = message("flags-ask", 3, .operator, "Can we delete the unused rollout flags this week?", tsMs: 1_700_000_200_000)
        let liveAsk = message("ask", 1, .operator, "How is the cache migration going?")
        let liveReply = message("reply", 2, .coordinator, "Both CAS backends are provisioned. Compare is waiting on one review.")
        let notice = CoordinatorChatItem(
            id: "done", seq: 3, updatedSeq: 3, tsMs: 1_700_000_400_000,
            kind: .notice(CoordinatorChatNoticeItem(
                noticeKind: .info,
                text: "[cache/P7](boss-work-item://reveal/cache/P7) finished · [Pull request](https://github.com/example/cache/pull/42).",
                postTokens: nil, preTokens: nil, trigger: nil
            ))
        )
        let permission = CoordinatorChatItem(
            id: "perm", seq: 4, updatedSeq: 4, tsMs: 1_700_000_500_000,
            kind: .permissionRequest(CoordinatorChatPermissionRequestItem(
                requestId: "perm-1",
                options: [
                    CoordinatorChatPermissionOption(optionId: "allow-once", optionKind: .allowOnce, name: "Allow once"),
                    CoordinatorChatPermissionOption(optionId: "reject-once", optionKind: .rejectOnce, name: "Reject"),
                ],
                resolution: .pending,
                title: "touch /tmp/cache-probe",
                toolKind: .execute,
                input: "touch /tmp/cache-probe",
                toolCallId: "toolu_perm"
            ))
        )

        let liveItems: [CoordinatorChatItem]
        let phase: CoordinatorChatConnectionPhase
        let nowMs = UInt64(Date().timeIntervalSince1970 * 1_000)
        switch state {
        case "off-filter-permission":
            liveItems = [liveAsk, liveReply, notice, permission]
            phase = .waitingForPermission
        case "filtered-activity":
            let tool = CoordinatorChatItem(
                id: "tool", seq: 3, updatedSeq: 3, tsMs: 1_700_000_350_000,
                kind: .toolCall(CoordinatorChatToolCallItem(
                    toolCallId: "toolu_read", blockedByAutoMode: false, status: .completed,
                    title: "Read cache/config.toml", toolKind: .read, input: nil,
                    nonExecutionKind: nil, output: nil, parentToolCallId: nil, toolName: "Read"
                ))
            )
            let thought = CoordinatorChatItem(
                id: "thought", seq: 4, updatedSeq: 4, tsMs: 1_700_000_360_000,
                kind: .thought(CoordinatorChatThoughtItem(text: "Compare the two shards first."))
            )
            let agent = CoordinatorChatItem(
                id: "agent", seq: 5, updatedSeq: 5, tsMs: 1_700_000_370_000,
                kind: .agent(CoordinatorChatAgentItem(
                    sessionId: "sess-done", name: "Verify CAS shard parity", status: .completed,
                    parentSessionId: nil, endedTsMs: 1_700_000_380_000, latestActivity: "Shards match",
                    launchMode: .background, durationMs: 10_000
                ))
            )
            liveItems = [liveAsk, tool, thought, agent, permission]
            phase = .waitingForPermission
        case "peer-turn-source":
            let peerItem = CoordinatorChatItem(
                id: "peer-1", seq: 4, updatedSeq: 4, tsMs: 1_700_000_450_000,
                kind: .message(CoordinatorChatMessageItem(
                    role: .peer,
                    text: "Compare run finished cleanly on both shards.",
                    clientMessageId: nil,
                    messageId: nil,
                    sender: "CAS compare worker"
                ))
            )
            liveItems = [liveAsk, peerItem, liveReply]
            phase = .idle
        case "background-agents":
            let runningAgent = CoordinatorChatItem(
                id: "agent-run", seq: 4, updatedSeq: 4, tsMs: nowMs - 185_000,
                kind: .agent(CoordinatorChatAgentItem(
                    sessionId: "sess-run",
                    name: "Verify CAS shard parity",
                    status: .running,
                    parentSessionId: nil,
                    endedTsMs: nil,
                    latestActivity: "Running compare job",
                    launchMode: .background,
                    durationMs: nil
                ))
            )
            let doneAgent = CoordinatorChatItem(
                id: "agent-done", seq: 5, updatedSeq: 5, tsMs: nowMs - 600_000,
                kind: .agent(CoordinatorChatAgentItem(
                    sessionId: "sess-done",
                    name: "Audit rollout flags",
                    status: .completed,
                    parentSessionId: nil,
                    endedTsMs: nowMs - 120_000,
                    latestActivity: "No stale flags remaining",
                    launchMode: .background,
                    durationMs: 480_000
                ))
            )
            liveItems = [liveAsk, liveReply, runningAgent, doneAgent]
            phase = .idle
        default:
            liveItems = [liveAsk, liveReply, notice]
            phase = .idle
        }

        model.loadCrossSessionFixture(
            historyItems: [
                historical("gen:gen-older", olderAsk),
                historical("gen:gen-older", olderReply),
                historical("gen:gen-older", flagsAsk),
            ],
            sessionDividers: [
                CoordinatorChatSessionDivider(
                    sessionId: "gen:gen-older",
                    driver: "claude",
                    sourceKind: "chat_generation",
                    startedAtMs: 1_700_000_000_000,
                    generationId: "gen-older",
                    startReason: "recreate_context_size_rotation"
                ),
            ],
            liveGeneration: "fixture-gen-1",
            liveItems: liveItems,
            state: CoordinatorChatConnectionState(
                authState: .authenticated, cancelRequested: false, lastSeq: 10, phase: phase,
                supportsAsyncTasks: true, supportsBackgroundSubagents: true,
                agentName: "claude-agent-acp", agentVersion: "0.110.0",
                mode: "auto", model: "claude-opus-4-6",
                sessionId: "fixture-session", usage: nil
            )
        )

        // The placeholder states need a listed thread with nothing tagged to it.
        let showsPlaceholder = state == "filtered-loading" || state == "filtered-empty"
        if !showsPlaceholder {
            threads.applyItemThreads([
                CoordinatorChatItemThreadTags(itemUid: "gen:gen-older:old-ask", threadIds: ["thr_a"]),
                CoordinatorChatItemThreadTags(itemUid: "gen:gen-older:old-reply", threadIds: ["thr_a"]),
                CoordinatorChatItemThreadTags(itemUid: "gen:gen-older:flags-ask", threadIds: ["thr_b"]),
                CoordinatorChatItemThreadTags(itemUid: "gen:fixture-gen-1:ask", threadIds: ["thr_a", "thr_b"]),
                CoordinatorChatItemThreadTags(itemUid: "gen:fixture-gen-1:reply", threadIds: ["thr_a"]),
                CoordinatorChatItemThreadTags(itemUid: "gen:fixture-gen-1:done", threadIds: ["thr_a"]),
                CoordinatorChatItemThreadTags(itemUid: "gen:fixture-gen-1:peer-1", threadIds: ["thr_a", "thr_b"]),
                CoordinatorChatItemThreadTags(itemUid: "gen:fixture-gen-1:agent-run", threadIds: ["thr_a"]),
                CoordinatorChatItemThreadTags(itemUid: "gen:fixture-gen-1:agent-done", threadIds: ["thr_b"]),
            ])
            if state == "filtered-activity" {
                threads.applyItemThreads(["tool", "thought", "agent", "perm"].map {
                    CoordinatorChatItemThreadTags(itemUid: "gen:fixture-gen-1:\($0)", threadIds: ["thr_a"])
                })
            }
        }
        model.invalidateThreadFilterCaches()

        if state == "filtered-multi-session" || state == "off-filter-permission" || state == "filtered-activity"
            || state == "filtered-thread-merged" {
            model.selectThreadFilter("thr_a", unfilteredFollowing: true)
            model.apply(
                .history(CoordinatorChatHistoryPage(
                    items: [
                        historical("gen:gen-older", olderAsk),
                        historical("gen:gen-older", olderReply),
                    ],
                    sessionDividers: [
                        CoordinatorChatSessionDivider(
                            sessionId: "gen:gen-older",
                            driver: "claude",
                            sourceKind: "chat_generation",
                            startedAtMs: 1_700_000_000_000,
                            generationId: "gen-older",
                            startReason: "recreate_context_size_rotation"
                        ),
                    ],
                    nextCursor: nil
                )),
                requestId: nil
            )
            model.consumeScrollJump()
        }
        if state == "filtered-thread-merged" {
            mergeFilteredThread(model)
        }
        if showsPlaceholder {
            model.selectThreadFilter("thr_b", unfilteredFollowing: true)
            if state == "filtered-empty" {
                model.apply(
                    .history(CoordinatorChatHistoryPage(items: [], sessionDividers: [], nextCursor: nil)),
                    requestId: nil
                )
            }
            model.consumeScrollJump()
        }
        return model
    }

    /// The filtered thread is combined into another while it is on screen.
    private static func mergeFilteredThread(_ model: CoordinatorChatModel) {
        model.apply(CoordinatorChatTopicEvent(
            generation: "fixture-gen-1",
            update: .threads(
                upserted: [],
                removedIds: ["thr_a"],
                mergedIds: ["thr_a": "thr_b"],
                itemThreads: ["gen:fixture-gen-1:ask", "gen:fixture-gen-1:reply"].map {
                    CoordinatorChatItemThreadTags(itemUid: $0, threadIds: ["thr_b"])
                },
                threadsEnabled: true
            )
        ))
        model.apply(
            .history(CoordinatorChatHistoryPage(items: [], sessionDividers: [], nextCursor: nil)),
            requestId: nil
        )
        model.consumeScrollJump()
    }

    private static func message(
        _ id: String, _ seq: UInt64, _ role: CoordinatorChatMessageRole, _ text: String, tsMs: UInt64 = 1_700_000_300_000
    ) -> CoordinatorChatItem {
        CoordinatorChatItem(
            id: id, seq: seq, updatedSeq: seq, tsMs: tsMs,
            kind: .message(CoordinatorChatMessageItem(
                role: role, text: text, clientMessageId: nil, messageId: nil, sender: nil
            ))
        )
    }

    private static func historical(_ sessionId: String, _ item: CoordinatorChatItem) -> CoordinatorChatHistoricalItem {
        CoordinatorChatHistoricalItem(
            itemUid: "\(sessionId):\(item.id)",
            sessionId: sessionId,
            turnUid: "\(sessionId):turn:1",
            createdAtMs: item.tsMs,
            item: item,
            itemSeq: item.seq
        )
    }

    private static func fixtureThreads() -> [CoordinatorThreadSummary] {
        let nowMs = UInt64(Date().timeIntervalSince1970 * 1_000)
        return [
            CoordinatorThreadSummary(
                id: "thr_a",
                primaryProductId: productId,
                title: "Migrate cache to two CAS backends",
                statusLine: "Needs attention · T12 question open",
                status: .active,
                creationTrigger: .ongoingEffort,
                lastActivityAtMs: nowMs - 3_600_000,
                productIds: [productId],
                links: [CoordinatorThreadLink(kind: .workItem, targetId: "task_backend")]
            ),
            CoordinatorThreadSummary(
                id: "thr_b",
                primaryProductId: productId,
                title: "Flag cleanup",
                statusLine: "Queued",
                status: .active,
                lastActivityAtMs: nowMs - 7_200_000,
                productIds: [productId]
            ),
        ]
    }
}
