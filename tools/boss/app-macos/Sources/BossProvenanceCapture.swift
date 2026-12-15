import AppKit
import SwiftUI

/// Real detail, popover and History views fed the same wire fixtures before and after a change.
@MainActor
enum BossProvenanceCapture {
    private static var window: NSWindow?

    static func start(path: String, state: String) {
        guard BossCaptureArgs.shared.isCaptureMode, BossEnginePaths.isIsolatedInstance else { return }
        do {
            guard let argument = CommandLine.arguments.first(where: { $0.hasPrefix("--capture-card-json=") }) else {
                throw CocoaError(.fileNoSuchFile)
            }
            let input = String(argument.dropFirst("--capture-card-json=".count))
            let data = try Data(contentsOf: URL(fileURLWithPath: input))
            guard let payloads = try JSONSerialization.jsonObject(with: data) as? [[String: Any]] else {
                throw CocoaError(.fileReadCorruptFile)
            }
            let fixtures = try payloads.map { payload -> Fixture in
                let model = ChatViewModel(paths: BossEnginePaths.production())
                model.engine.onEvent = nil
                guard let task = model.engine.parseTask(payload) else { throw CocoaError(.fileReadCorruptFile) }
                model.taskIndexByID = [task.id: task]
                model.selectedWorkProductID = task.productID
                model.choresByProductID[task.productID] = [task]
                model.navigator.selectedRootID = task.id
                model.navigator.tab = .history
                let cost = TaskCostReport(workItemId: task.id, shortId: nil, byExecution: [],
                    generatedAtEpochS: 1, name: task.name, overall: .empty, pricingGaps: [], revisionsIncluded: 0)
                var event = WorkItemHistoryEvent(id: "created", workItemId: task.id,
                    kind: "work_item_created", title: "Work item created", actor: task.createdVia,
                    occurredAtEpochS: FriendlyDate.parse(task.createdAt).map { Int64($0.timeIntervalSince1970) })
                event.links = (payload["history_links"] as? [[String: String]] ?? []).compactMap { link in
                    guard let kind = link["kind"], let label = link["label"], let target = link["target"] else { return nil }
                    return WorkItemHistoryLink(kind: kind, label: label, target: target)
                }
                var events = [event]
                for revisionPayload in payload["capture_revisions"] as? [[String: Any]] ?? [] {
                    guard let revision = model.engine.parseTask(revisionPayload) else { throw CocoaError(.fileReadCorruptFile) }
                    model.taskIndexByID?[revision.id] = revision
                    model.choresByProductID[task.productID, default: []].append(revision)
                    model.navigator.historicalDocumentByRoot[task.id] = revision.id
                    model.navigator.documentByRoot[task.id] = .historical
                    events.append(WorkItemHistoryEvent(id: revision.id + "-created", workItemId: revision.id,
                        kind: "revision_created", title: "Revision created: " + revision.name,
                        occurredAtEpochS: FriendlyDate.parse(revision.createdAt).map { Int64($0.timeIntervalSince1970) }))
                }
                if state == "origin-brief" { model.navigator.tab = .activity }
                let history = WorkItemHistory(workItemId: task.id, rootWorkItemId: task.id, events: events,
                    generatedAtEpochS: 1, name: task.name,
                    summary: WorkItemHistorySummary(cost: cost, currentStatus: task.status,
                        deleted: false, runCount: 0, elapsedSecs: nil), prUrl: task.prURL)
                model.workItemHistories[task.id] = WorkItemHistoryState(report: history)
                return Fixture(model: model, task: task)
            }
            let size = state == "origin-digest" ? CGSize(width: 1400, height: 1020)
                : CGSize(width: state == "origin-popovers" ? 1180 : 1500,
                         height: state == "origin-popovers" ? 1500 : 860)
            let grid = LazyVGrid(columns: Array(repeating: GridItem(.flexible(), alignment: .top), count: 3), spacing: 20) {
                ForEach(fixtures) { fixture in
                    panel(fixture, state: state)
                        .frame(height: state == "origin-popovers" ? 720 : 400, alignment: .topLeading)
                        .clipped()
                        .background(Color(nsColor: .controlBackgroundColor), in: RoundedRectangle(cornerRadius: 8))
                }
            }
            let view = Group {
                if state == "origin-digest" { digestPanels() } else { grid }
            }
            .padding(20)
            .frame(width: size.width, height: size.height, alignment: .topLeading)
            .background(Color(nsColor: .windowBackgroundColor))
            let captureWindow = NSWindow(contentRect: NSRect(origin: .zero, size: size),
                                         styleMask: [.titled], backing: .buffered, defer: false)
            captureWindow.contentView = NSHostingView(rootView: view)
            window = captureWindow
            DispatchQueue.main.asyncAfter(deadline: .now() + BossCaptureArgs.shared.captureAfter) {
                do {
                    try BossWindowCapture.captureWindow(captureWindow, to: path)
                    NSApp.terminate(nil)
                } catch {
                    fputs("origin capture failed: \(error)\n", stderr)
                    exit(1)
                }
            }
        } catch {
            fputs("origin capture fixture failed: \(error)\n", stderr)
            exit(1)
        }
    }

    private static func digestPanels() -> some View {
        let loaded = BossGatekeeperDigestCapture.makeFixtureModel(scene: .window, now: Date())
        let detail = loaded.gatekeeperDigest.events[0]
        loaded.gatekeeperEventDetailsByID[detail.event.id] = detail
        let loading = ChatViewModel(paths: BossEnginePaths.production())
        loading.engine.onEvent = nil
        loading.engine.simulateConnectedForTesting = true
        loading.isConnected = true
        loading.gatekeeperEventLoadingIDs.insert("loading")
        let offline = ChatViewModel(paths: BossEnginePaths.production())
        let failed = ChatViewModel(paths: BossEnginePaths.production())
        failed.engine.onEvent = nil
        failed.engine.simulateConnectedForTesting = true
        failed.isConnected = true
        failed.engine.outboundRecorder = { payload in
            guard payload["type"] as? String == "get_gatekeeper_event" else { return }
            DispatchQueue.main.async {
                _ = failed.settleGatekeeperRequestError(message: "The source event is unavailable.", requestId: nil, eventId: "missing")
            }
        }
        failed.gatekeeperEventErrorsByID["missing"] = "The source event is unavailable."
        return VStack(spacing: 16) {
            HStack(spacing: 16) {
                WorkOriginDigestView(model: loaded, eventID: detail.event.id)
                WorkOriginDigestView(model: loading, eventID: "loading")
            }
            HStack(spacing: 16) {
                WorkOriginDigestView(model: offline, eventID: "offline")
                WorkOriginDigestView(model: failed, eventID: "missing")
            }
        }
    }

    private struct Fixture: Identifiable {
        let model: ChatViewModel
        let task: WorkTask
        var id: String { task.id }
    }

    private static func briefRegistry() -> NavigatorDetailRegistry {
        var registry = NavigatorDetailRegistry()
        registry.register(.activity) { AnyView(WorkNavigatorBrief(context: $0)) }
        return registry
    }

    @ViewBuilder private static func panel(_ fixture: Fixture, state: String) -> some View {
        if state == "origin-popovers" {
            WorkCardPopoverView(model: fixture.model, task: fixture.task)
        } else if state == "origin-history" {
            VStack(alignment: .leading, spacing: 12) {
                Text(fixture.task.name).font(.headline)
                WorkNavigatorHistory(context: NavigatorDetailContext(
                    model: fixture.model, root: fixture.task, ask: nil, isReadOnly: true))
            }.padding(12)
        } else {
            let registry = briefRegistry()
            WorkNavigatorDetail(model: fixture.model, registry: registry)
        }
    }
}
