import Combine
import Foundation
import XCTest
@testable import Boss

final class WorkProvenanceTests: XCTestCase {
    private let stamp = "2026-12-14T18:00:00Z"

    private func decode(_ fields: [String: Any] = [:]) throws -> WorkProvenance {
        var payload: [String: Any] = ["creator_kind": "human_cli", "creator_label": "CLI",
                                    "created_at": stamp, "summary": "Created from the CLI"]
        payload.merge(fields) { _, new in new }
        return try XCTUnwrap(WorkProvenance.parse(payload))
    }

    func testCompactAndFutureCreatorRecordsKeepEngineWording() throws {
        let compact = try decode()
        XCTAssertEqual(WorkOriginPresentation(provenance: compact, createdAt: "").text, "Created from the CLI")
        let future = try decode(["creator_kind": "future_creator", "summary": "Created by a new engine workflow",
                                 "sources": [["kind": "future_source", "future_id": "source"]]])
        XCTAssertEqual(WorkOriginPresentation(provenance: future, createdAt: "").text, "Created by a new engine workflow")
    }

    func testBackgroundFilingLinksHandledItemAndExactDigestEvent() throws {
        let provenance = try decode([
            "creator_kind": "background_coordinator", "reason": "Compiler exited without diagnostics",
            "parts": [["kind": "text", "text": "Filed by background coordinator while handling "],
                      ["kind": "source", "source_index": 0, "label": "Fix failing CI"]],
            "sources": [["kind": "digest_event", "event_id": "old-event", "handled_work_item_id": "ci-fix",
                         "handled_work_item_name": "Fix failing CI"]]
        ])
        let presentation = WorkOriginPresentation(provenance: provenance, createdAt: "")
        XCTAssertEqual(presentation.text, "Filed by background coordinator while handling Fix failing CI · Digest entry")
        XCTAssertEqual(presentation.segments.compactMap(\.target), [.workItem("ci-fix"), .digest("old-event")])
        XCTAssertTrue(presentation.tooltip().contains("Compiler exited without diagnostics"))
    }

    func testReviewPreservesFindingCountAndLinksPRWithoutParsingSummary() throws {
        let provenance = try decode([
            "parts": [["kind": "text", "text": "Created from "],
                      ["kind": "source", "source_index": 0, "label": "PR #42"],
                      ["kind": "text", "text": " post-merge review (4 findings)"]],
            "sources": [["kind": "pull_request", "repo": "acme/widget", "number": 42],
                        ["kind": "review_batch", "phase": "post_merge", "finding_count": 4]]
        ])
        let presentation = WorkOriginPresentation(provenance: provenance, createdAt: "")
        XCTAssertEqual(presentation.text, "Created from PR #42 post-merge review (4 findings)")
        XCTAssertEqual(presentation.segments.compactMap(\.target), [.web(try XCTUnwrap(URL(string: "https://github.com/acme/widget/pull/42")))])
    }

    func testRecordedTriggerDesignDocAndBuildSourcesAreLinks() throws {
        let provenance = try decode([
            "parts": [["kind": "text", "text": "Created from the approved plan in "],
                      ["kind": "source", "source_index": 0, "label": "docs/design.md"],
                      ["kind": "text", "text": " after "],
                      ["kind": "source", "source_index": 1, "label": "build 42"]],
            "sources": [["kind": "design_doc", "path": "docs/design.md",
                         "web_url": "https://github.com/acme/widget/blob/main/docs/design.md"],
                        ["kind": "ci_build", "number": 42, "url": "https://ci.example.com/builds/42"]]
        ])
        let presentation = WorkOriginPresentation(provenance: provenance, createdAt: "")
        XCTAssertEqual(presentation.text, "Created from the approved plan in docs/design.md after build 42")
        XCTAssertEqual(presentation.segments.compactMap(\.target), [
            .web(try XCTUnwrap(URL(string: "https://github.com/acme/widget/blob/main/docs/design.md"))),
            .web(try XCTUnwrap(URL(string: "https://ci.example.com/builds/42"))),
        ])
    }

    func testProjectSourceIsNamedAndLinksTheProject() throws {
        let provenance = try decode([
            "parts": [["kind": "text", "text": "Created as the design task of project "],
                      ["kind": "source", "source_index": 0, "label": "proj_1"]],
            "sources": [["kind": "project", "id": "proj_1", "name": "Search"]]
        ])
        let presentation = WorkOriginPresentation(provenance: provenance, createdAt: "")
        XCTAssertEqual(presentation.text, "Created as the design task of project Search")
        XCTAssertEqual(presentation.segments.compactMap(\.target), [.project("proj_1")])
    }

    func testUnavailableSourceIsReadableAndNeverClickable() throws {
        let provenance = try decode([
            "availability": "unavailable",
            "parts": [["kind": "text", "text": "Split from "],
                      ["kind": "source", "source_index": 0, "label": "Deleted source"]],
            "sources": [["kind": "split_followup", "origin_work_item_id": "deleted", "unavailable": true]]
        ])
        let presentation = WorkOriginPresentation(provenance: provenance, createdAt: "")
        XCTAssertEqual(presentation.text, "Split from Deleted source")
        XCTAssertTrue(presentation.segments.compactMap(\.target).isEmpty)
        XCTAssertEqual(presentation.availability, "unavailable")
        XCTAssertEqual(WorkOriginPresentation(provenance: nil, createdAt: stamp).text, "Origin unavailable")
    }

    func testSourceTitlesReplaceOpaqueLabelsAndDeletedHandledItemKeepsDigestLink() throws {
        let provenance = try decode([
            "parts": [["kind": "text", "text": "Filed while handling "],
                      ["kind": "source", "source_index": 0, "label": "short reference"]],
            "sources": [["kind": "digest_event", "event_id": "digest", "handled_work_item_id": "deleted",
                         "handled_work_item_name": "Repair CI", "handled_work_item_unavailable": true]]
        ])
        let presentation = WorkOriginPresentation(provenance: provenance, createdAt: "")
        XCTAssertEqual(presentation.text, "Filed while handling Repair CI · Digest entry")
        XCTAssertEqual(presentation.segments.compactMap(\.target), [.digest("digest")])
    }

    func testChatRetainsAddressAndShowsLocalRequestTimeWithoutFalseLink() throws {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = try XCTUnwrap(TimeZone(identifier: "America/Chicago"))
        let now = try XCTUnwrap(FriendlyDate.parse(stamp))
        let provenance = try decode([
            "summary": "Created by Coordinator chat",
            "sources": [["kind": "coordinator_chat", "transport": "chat", "session_id": "session", "generation_id": "generation",
                         "message_id": "message", "sent_at": stamp]]
        ])
        let presentation = WorkOriginPresentation(provenance: provenance, createdAt: "", now: now, calendar: calendar)
        XCTAssertTrue(presentation.text.contains("Today 12:00 PM"))
        XCTAssertFalse(presentation.text.contains(stamp))
        let targets = presentation.segments.compactMap(\.target)
        XCTAssertEqual(targets.count, 1)
        guard case .coordinatorChat(let target)? = targets.first else {
            return XCTFail("expected a coordinator chat target, got \(targets)")
        }
        XCTAssertTrue(target.contains("\"session_id\":\"session\""))
        XCTAssertEqual(provenance.sources?.first?.messageId, "message")
        XCTAssertTrue(presentation.tooltip(calendar: calendar).contains("12:00:00 PM GMT-06:00"))
    }

    func testSourcesOmittedFromPartsRemainReachableWithoutDuplicateLinks() throws {
        let provenance = try decode([
            "summary": "Revision requested from a PR comment",
            "sources": [["kind": "pr_comment", "url": "https://github.com/acme/widget/pull/1#issuecomment-1"],
                        ["kind": "work_item", "id": "parent", "name": "Parent work"],
                        ["kind": "work_item", "id": "parent", "name": "Parent work"]]
        ])
        let presentation = WorkOriginPresentation(provenance: provenance, createdAt: "")
        XCTAssertEqual(presentation.segments.compactMap(\.target).count, 2)
        XCTAssertTrue(presentation.text.contains("PR comment"))
        XCTAssertEqual(presentation.segments.last?.target, .workItem("parent"))
    }

    func testMissingChatTimeDoesNotPretendCreationTimeWasRequestTime() throws {
        let provenance = try decode(["summary": "Created by Coordinator",
                                     "sources": [["kind": "coordinator_chat", "transport": "chat", "session_id": "session"]]])
        let presentation = WorkOriginPresentation(provenance: provenance, createdAt: "")
        XCTAssertEqual(presentation.createdAt, stamp)
        XCTAssertTrue(presentation.text.contains("Chat request"))
        XCTAssertFalse(presentation.text.contains("Request:"))
        XCTAssertEqual(presentation.segments.compactMap(\.target).count, 1)
    }

    func testMalformedIndexAndUnsafeURLNeverCreateAFalseDestination() throws {
        let provenance = try decode([
            "parts": [["kind": "source", "source_index": -1, "label": "Unresolved source"]],
            "sources": [["kind": "pull_request", "url": "file:///private/data"]]
        ])
        let presentation = WorkOriginPresentation(provenance: provenance, createdAt: "")
        XCTAssertTrue(presentation.text.contains("Unresolved source"))
        XCTAssertTrue(presentation.segments.compactMap(\.target).isEmpty)
    }

    func testAutomationIdeaFollowupAndWorkerSourcesHaveTypedDestinations() throws {
        let provenance = try decode(["sources": [
            ["kind": "automation", "automation_id": "daily", "name": "Daily maintenance"],
            ["kind": "split_followup", "idea_id": "idea", "origin_name": "Draft idea"],
            ["kind": "split_followup", "origin_work_item_id": "parent", "origin_name": "Accepted follow-up"],
            ["kind": "worker_execution", "execution_id": "run", "work_item_id": "worker-task"]
        ]])
        XCTAssertEqual(WorkOriginPresentation(provenance: provenance, createdAt: "").segments.compactMap(\.target),
                       [.automation("daily"), .idea("idea"), .workItem("parent"), .execution("run", workItemId: "worker-task")])
    }

    @MainActor func testWireParsingAndTaskRefreshWhenOnlySourceChanges() throws {
        let client = EngineClient(socketPath: "/tmp/origin-parser-test.sock")
        var payload: [String: Any] = ["id": "child", "product_id": "product", "kind": "chore", "name": "Child",
                                     "description": "This prose must not control origin", "status": "todo",
                                     "created_at": stamp, "updated_at": stamp]
        let old = try XCTUnwrap(client.parseTask(payload))
        XCTAssertNil(old.provenance)
        var source = ["kind": "work_item", "id": "parent", "name": "Parent"]
        var provenance: [String: Any] = ["creator_kind": "followup", "creator_label": "Follow-up", "created_at": stamp,
                                         "summary": "Accepted follow-up", "sources": [source]]
        payload["provenance"] = provenance
        let first = try XCTUnwrap(client.parseTask(payload))
        source["id"] = "other-parent"
        provenance["sources"] = [source]
        payload["provenance"] = provenance
        let next = try XCTUnwrap(client.parseTask(payload))
        let model = ChatViewModel(socketPath: "/tmp/origin-row-refresh-test.sock")
        model.navigator.mode = .kanban
        // Unselected cards strip description/updatedAt, so select the card to
        // assert the popover path that still carries those fields.
        model.selectedWorkCardID = first.id
        model.choresByProductID = ["product": [first]]
        model.presentationUpdates.flush()
        let row = WorkCardRenderState(model: model, id: first.id, column: .backlog, style: .classic)
        let initialSnapshot = try XCTUnwrap(row.value?.snapshot)
        var publishedTasks: [WorkTask] = []
        let subscription = row.$value.dropFirst().sink { value in
            if let value { publishedTasks.append(value.task) }
        }
        model.choresByProductID = ["product": [next]]
        model.presentationUpdates.flush()
        XCTAssertEqual(publishedTasks, [next], "A source-only change must reach the card popover")
        XCTAssertEqual(row.value?.snapshot, initialSnapshot, "The card snapshot does not contain provenance")
        XCTAssertEqual(row.value?.task.provenance?.sources?.first?.id, "other-parent")
        withExtendedLifetime(subscription) {}
        XCTAssertEqual(first.provenance?.summary, "Accepted follow-up")
    }

    @MainActor func testWorkItemRevealAndOldDigestFetchUseCanonicalIDs() {
        let model = ChatViewModel(socketPath: "/tmp/origin-navigation-test.sock")
        model.isConnected = true
        model.engine.simulateConnectedForTesting = true
        var sent: [[String: Any]] = []
        model.engine.outboundRecorder = { sent.append($0) }
        model.revealWorkOrigin(.workItem("source-item"), productID: "product")
        model.loadGatekeeperEventDetail(eventId: "event-outside-recent-digest")
        XCTAssertTrue(sent.contains { $0["type"] as? String == "reveal_work_item" && $0["id"] as? String == "source-item" })
        XCTAssertTrue(sent.contains { $0["type"] as? String == "get_gatekeeper_event" && $0["event_id"] as? String == "event-outside-recent-digest" })
        XCTAssertTrue(model.gatekeeperDigest.events.isEmpty)
    }

    @MainActor func testBackgroundWireDecoderDeliversProvenance() {
        let client = EngineClient(socketPath: "/tmp/origin-background-decode.sock")
        let delivered = expectation(description: "created item delivered from the background decoder")
        client.onEvent = { event in
            guard case .workItemCreated(let item) = event, case .chore(let task) = item else {
                XCTFail("expected a created chore")
                delivered.fulfill()
                return
            }
            XCTAssertEqual(task.provenance?.summary, "Created from the CLI")
            delivered.fulfill()
        }
        DispatchQueue(label: "origin.decode.test").async {
            client.consumeLineForTesting("""
            {"payload":{"type":"work_item_created","item":{"item_type":"chore","id":"child","product_id":"product","kind":"chore","name":"Child","description":"","status":"todo","created_at":"100","updated_at":"100","provenance":{"creator_kind":"human_cli","creator_label":"CLI","created_at":"100","summary":"Created from the CLI"}}}}
            """)
        }
        wait(for: [delivered], timeout: 5)
    }

    func testTerminalAndRecoveredCoordinatorOriginsDoNotInventChatMessages() throws {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = try XCTUnwrap(TimeZone(identifier: "America/Chicago"))
        let terminal = try decode(["summary": "Created by Coordinator",
            "sources": [["kind": "coordinator_chat", "transport": "terminal", "sent_at": stamp]]])
        XCTAssertEqual(WorkOriginPresentation(provenance: terminal, createdAt: "",
            now: try XCTUnwrap(FriendlyDate.parse(stamp)), calendar: calendar).text,
            "Created by Coordinator · Request: Today 12:00 PM")
        let recovered = try decode(["summary": "Created by Coordinator",
            "sources": [["kind": "coordinator_chat"]]])
        XCTAssertEqual(WorkOriginPresentation(provenance: recovered, createdAt: "").text, "Created by Coordinator")
        let unavailable = try decode(["summary": "Accepted follow-up (source unavailable)",
            "parts": [["kind": "text", "text": "Accepted follow-up (source unavailable)"]],
            "sources": [["kind": "split_followup", "origin_work_item_id": "deleted", "unavailable": true]]])
        XCTAssertEqual(WorkOriginPresentation(provenance: unavailable, createdAt: "").text,
                       "Accepted follow-up (source unavailable)")
    }

    func testMissingAndLegacyOriginsHaveOnlyOneLabel() throws {
        let missing = WorkOriginPresentation(provenance: nil, createdAt: stamp)
        XCTAssertEqual(missing.labelPrefix + missing.text, "Origin unavailable")
        XCTAssertTrue(missing.tooltip().hasPrefix("Origin unavailable\n"))
        let legacy = WorkOriginPresentation(provenance: try decode(["summary": "Origin unavailable (legacy item)"]),
                                            createdAt: stamp)
        XCTAssertEqual(legacy.labelPrefix + legacy.text, "Origin unavailable (legacy item)")
        XCTAssertTrue(legacy.tooltip().hasPrefix("Origin unavailable (legacy item)\n"))
        let normal = WorkOriginPresentation(provenance: try decode(), createdAt: stamp)
        XCTAssertEqual(normal.labelPrefix + normal.text, "Origin: Created from the CLI")
    }

    func testHistoryKeepsDocumentAndOtherDestinationsWhileDeduplicatingOriginLinks() throws {
        let document = WorkItemHistoryLink(kind: "document", label: "Document", target: "design.md")
        let compact = WorkOriginPresentation(provenance: try decode(["sources": []]), createdAt: stamp)
        XCTAssertEqual(compact.supplementalLinks([document]), [document])
        let prURL = "https://github.com/acme/widget/pull/42"
        let origin = WorkOriginPresentation(provenance: try decode(["sources": [
            ["kind": "pull_request", "url": prURL], ["kind": "work_item", "id": "parent"]
        ]]), createdAt: stamp)
        let other = WorkItemHistoryLink(kind: "pull_request", label: "Other PR", target: prURL + "0")
        XCTAssertEqual(origin.supplementalLinks([
            document, WorkItemHistoryLink(kind: "pull_request", label: "PR", target: prURL),
            WorkItemHistoryLink(kind: "origin", label: "Parent", target: "parent"), other
        ]), [document, other])
    }

    @MainActor func testParentAndRevisionUseTheirOwnOriginsInBriefAndHistory() throws {
        let model = ChatViewModel(socketPath: "/tmp/revision-origin-test.sock")
        let client = model.engine
        func task(_ id: String, summary: String, createdAt: String) throws -> WorkTask {
            try XCTUnwrap(client.parseTask([
                "id": id, "product_id": "product", "kind": "chore", "name": id,
                "description": "", "status": "todo", "created_at": createdAt, "updated_at": createdAt,
                "provenance": ["creator_kind": "human_cli", "creator_label": "CLI",
                               "created_at": createdAt, "summary": summary]
            ]))
        }
        var parent = try task("parent", summary: "Created from the CLI", createdAt: stamp)
        let revision = try task("revision", summary: "CI fix for PR #42", createdAt: "2026-12-14T19:00:00Z")
        parent.navigator = NavigatorProjection.parse([
            "version": 1, "root_task_id": parent.id, "root": [
                "section": "working", "sort_key": "", "default_detail": "activity",
                "reason": ["type": "working"], "reason_label": "Working",
                "revisions": ["open": 1, "total": 1, "current_task_id": revision.id]
            ]
        ])
        model.taskIndexByID = [parent.id: parent, revision.id: revision]
        model.setNavigatorDocument(.currentAsk, rootID: parent.id)
        XCTAssertEqual(model.navigatorDocumentTask(for: parent).provenance?.summary, "CI fix for PR #42")
        model.navigator.historicalDocumentByRoot[parent.id] = revision.id
        model.setNavigatorDocument(.historical, rootID: parent.id)
        XCTAssertEqual(model.navigatorDocumentTask(for: parent).createdAt, revision.createdAt)
        let rootEvent = WorkItemHistoryEvent(id: "root-created", workItemId: parent.id,
                                             kind: "work_item_created", title: "Created")
        let revisionEvent = WorkItemHistoryEvent(id: "revision-created", workItemId: revision.id,
                                                 kind: "revision_created", title: "Revision created")
        let rootOrigin = WorkNavigatorHistory.creationItem(for: rootEvent, rootID: parent.id,
                                                           lookup: { model.task(withID: $0) })
        let revisionOrigin = WorkNavigatorHistory.creationItem(for: revisionEvent, rootID: parent.id,
                                                               lookup: { model.task(withID: $0) })
        XCTAssertEqual(rootOrigin?.provenance?.summary, "Created from the CLI")
        XCTAssertEqual(revisionOrigin?.provenance?.summary, "CI fix for PR #42")
        XCTAssertEqual(revisionOrigin?.createdAt, revision.createdAt)
        XCTAssertNil(WorkNavigatorHistory.creationItem(for: revisionEvent, rootID: parent.id, lookup: { _ in nil }))
        XCTAssertNil(WorkNavigatorHistory.creationItem(for: rootEvent, rootID: "other", lookup: { model.task(withID: $0) }))
    }

    func testStructuredTimestampUsesLocalTimeAndInvalidTimeStaysFriendly() throws {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = try XCTUnwrap(TimeZone(identifier: "America/Chicago"))
        let provenance = try decode([
            "parts": [["kind": "text", "text": "Requested "], ["kind": "timestamp", "value": stamp],
                      ["kind": "text", "text": "; previous request: "], ["kind": "timestamp", "value": "invalid"]]
        ])
        let presentation = WorkOriginPresentation(provenance: provenance, createdAt: "",
                                                  now: try XCTUnwrap(FriendlyDate.parse(stamp)), calendar: calendar)
        XCTAssertEqual(presentation.text, "Requested Today 12:00 PM; previous request: Time not recorded")
    }
}
