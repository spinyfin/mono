import SwiftUI

/// The product-scoped Threads pane mounted at the top of the real coordinator
/// chat panel, in each state the pane can be in.
@MainActor
enum CoordinatorThreadsPaneComponentScene {
    static let scene = ComponentCaptureScene(
        name: "coordinator-threads-pane",
        summary: "Product-scoped Threads pane and Closed popover in the coordinator chat panel",
        defaultSize: CGSize(width: 520, height: 420),
        states: ["empty", "single", "three", "many", "multi-product", "attention", "reported", "closed-only", "closed-search", "mixed", "long-name", "awaiting-reply"]
    ) { context in
        let state = context.state ?? "many"
        let model = CoordinatorChatModel()
        let threads = model.threads
        threads.revealLabel = { link in labels[link.targetId] }
        let fixtures = try context.fixtureFile.map { path in
            let client = EngineClient(socketPath: "/tmp/unused-thread-completion-capture.sock")
            return try client.parseCoordinatorThreadSummaries(
                JSONSerialization.jsonObject(with: Data(contentsOf: URL(fileURLWithPath: path)))
            )
        } ?? fixtureThreads(for: state)
        threads.loadFixture(
            threads: fixtures,
            selectedProductId: fixtures.first?.primaryProductId ?? productId,
            productSlugs: [productId: "cache", otherProductId: "rollout", thirdProductId: "docs"]
        )
        if state == "closed-search" {
            return AnyView(
                CoordinatorClosedThreadsPopover(threads: threads, initialSearch: "cache")
                    .background(Color(nsColor: .windowBackgroundColor))
                    .padding(20)
                    .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
            )
        }
        model.loadFixture(items: [
            message("ask", 1, .operator, "How is the cache migration going?"),
            message("reply", 2, .coordinator, "Both CAS backends are provisioned. The rollout is waiting on one review."),
        ])
        return AnyView(CoordinatorChatPanel(model: model))
    }

    private static let productId = "prod_cache"
    private static let otherProductId = "prod_rollout"
    private static let thirdProductId = "prod_docs"
    private static let labels = ["proj_cas": "P7", "task_backend": "T12", "task_flags": "T15", "proj_docs": "P3"]

    private static func message(
        _ id: String, _ seq: UInt64, _ role: CoordinatorChatMessageRole, _ text: String
    ) -> CoordinatorChatItem {
        CoordinatorChatItem(
            id: id, seq: seq, updatedSeq: seq, tsMs: 1_700_000_000_000,
            kind: .message(CoordinatorChatMessageItem(
                role: role, text: text, clientMessageId: nil, messageId: nil, sender: nil
            ))
        )
    }

    private static let nowMs = UInt64(Date().timeIntervalSince1970 * 1_000)
    private static let hourMs: UInt64 = 3_600_000

    private static func thread(
        _ id: String,
        _ title: String,
        status: String = "",
        state: CoordinatorThreadStatus = .active,
        trigger: CoordinatorThreadCreationTrigger = .workItem,
        agoHours: UInt64 = 1,
        products: [String] = [productId],
        links: [CoordinatorThreadLink] = [],
        reported: Bool = false,
        seen: Bool = false,
        awaitingOwnerReply: Bool = false
    ) -> CoordinatorThreadSummary {
        let activity = nowMs - agoHours * hourMs
        return CoordinatorThreadSummary(
            id: id,
            primaryProductId: productId,
            title: title,
            statusLine: status,
            status: state,
            creationTrigger: trigger,
            primaryProjectId: links.first { $0.kind == .project }?.targetId,
            createdAtMs: activity,
            updatedAtMs: activity,
            lastActivityAtMs: activity,
            reportedAtMs: reported ? activity : nil,
            lastSeenAtMs: seen ? activity : nil,
            closedAtMs: state.isArchived ? activity : nil,
            productIds: products,
            links: links,
            awaitingOwnerReply: awaitingOwnerReply
        )
    }

    private static let backendLink = CoordinatorThreadLink(kind: .workItem, targetId: "task_backend")
    private static let flagsLink = CoordinatorThreadLink(kind: .workItem, targetId: "task_flags")
    private static let projectLink = CoordinatorThreadLink(kind: .project, targetId: "proj_cas")

    private static func closedThreads() -> [CoordinatorThreadSummary] {
        [
            thread("thr_old1", "Cache eviction tuning", status: "Done · PR #4812 merged", state: .resolved, agoHours: 30),
            thread("thr_old2", "CAS shard sizing question", status: "Answered", state: .closed, agoHours: 96),
            thread("thr_old3", "Remote cache flake triage", status: "Agent running · triage", state: .expired, agoHours: 300),
            thread("thr_old4", "Docs link checker", status: "Done · PR #4790 merged", state: .resolved, agoHours: 200),
        ]
    }

    private static func fixtureThreads(for state: String) -> [CoordinatorThreadSummary] {
        switch state {
        case "empty":
            return []
        case "single":
            return [thread("thr_a", "Migrate cache to two CAS backends", status: "Running · claude", links: [backendLink])]
        case "three":
            // The first three open threads of "many", with the same header.
            let many = fixtureThreads(for: "many")
            return Array(many.filter { !$0.status.isArchived }.prefix(3)) + closedThreads()
        case "multi-product":
            return [
                thread(
                    "thr_a", "Roll out cache config to staging",
                    status: "Design in review · PR #4821",
                    trigger: .ongoingEffort,
                    products: [productId, otherProductId, thirdProductId],
                    links: [projectLink]
                ),
                thread("thr_b", "Flag cleanup", status: "Queued", links: [flagsLink]),
            ]
        case "attention":
            return [
                thread(
                    "thr_a", "Migrate cache to two CAS backends",
                    status: "Needs attention · T12 question open",
                    links: [backendLink]
                ),
                thread("thr_b", "Flag cleanup", status: "Running · claude", links: [flagsLink]),
            ]
        case "reported":
            return [
                thread(
                    "thr_a", "Migrate cache to two CAS backends",
                    status: "Done · PR #4812 merged", state: .reported,
                    links: [backendLink], reported: true
                ),
                thread(
                    "thr_b", "Flag cleanup", status: "Result reported in chat", state: .reported,
                    trigger: .subagent, agoHours: 3, reported: true, seen: true
                ),
            ]
        case "closed-only":
            return closedThreads()
        case "mixed":
            return [
                thread(
                    "thr_board", "Migrate cache to two CAS backends",
                    status: "Needs attention · question open",
                    agoHours: 2, links: [backendLink]
                ),
                thread("thr_run", "Flag cleanup", status: "Running · claude", agoHours: 3, links: [flagsLink]),
                thread(
                    "thr_ask", "Upload retry policy", status: "Waiting for a reply",
                    trigger: .followup, agoHours: 4, awaitingOwnerReply: true
                ),
                thread(
                    "thr_unread", "Eviction policy research", status: "Result reported in chat",
                    state: .reported, trigger: .subagent, agoHours: 1, reported: true
                ),
                thread(
                    "thr_read", "Docs link checker", status: "Answered",
                    state: .reported, trigger: .followup, agoHours: 5, reported: true, seen: true
                ),
            ]
        case "long-name":
            return [thread(
                "thr_long",
                "NativeLink worker rollout: skip only when a newer build is healthy",
                status: "Running · claude",
                links: [backendLink]
            )]
        case "awaiting-reply":
            return [
                thread(
                    "thr_ask", "Upload retry policy", status: "Waiting for a reply",
                    trigger: .followup, agoHours: 2, awaitingOwnerReply: true
                ),
                thread("thr_run", "Flag cleanup", status: "Running · claude", agoHours: 1, links: [flagsLink]),
            ]
        default:
            return [
                thread(
                    "thr_a", "Roll out cache config to staging",
                    status: "Needs attention · T12 question open",
                    trigger: .ongoingEffort, agoHours: 1,
                    products: [productId, otherProductId],
                    links: [projectLink, backendLink]
                ),
                thread("thr_b", "Flag cleanup", status: "Running · claude", agoHours: 2, links: [flagsLink]),
                thread(
                    "thr_c", "Eviction policy research", status: "Agent running · Explore",
                    trigger: .subagent, agoHours: 3
                ),
                thread(
                    "thr_d", "Migrate cache to two CAS backends",
                    status: "Done · PR #4812 merged", state: .reported, agoHours: 4,
                    links: [backendLink], reported: true
                ),
                thread("thr_e", "Docs link checker", status: "Queued", agoHours: 5),
                thread("thr_f", "Shard sizing follow-up", status: "Answered", trigger: .followup, agoHours: 6),
            ] + closedThreads()
        }
    }
}
