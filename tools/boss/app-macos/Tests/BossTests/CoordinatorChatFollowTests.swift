import AppKit
import SwiftUI
import XCTest
@testable import Boss

@MainActor
final class CoordinatorChatFollowTests: XCTestCase {
    private func geometry(_ offset: CGFloat, height: CGFloat = 1000, viewport: CGFloat = 400)
        -> CoordinatorChatScrollGeometry
    {
        CoordinatorChatScrollGeometry(
            offsetY: offset,
            contentSize: CGSize(width: 420, height: height),
            containerSize: CGSize(width: 420, height: viewport)
        )
    }

    func testLayoutGrowthAndComposerResizeNeverUnpin() {
        let follow = CoordinatorChatFollowState()
        follow.geometryChanged(geometry(600))
        follow.pinToBottom()
        // Send, streamed deltas, tool output, and turn end all grow the document
        // before its offset catches up. None represents a user scrolling up.
        for height: CGFloat in [1100, 1250, 1500, 1700] {
            follow.geometryChanged(geometry(600, height: height))
            XCTAssertTrue(follow.shouldFollowLayout)
        }
        follow.geometryChanged(geometry(600, height: 1700, viewport: 500))
        XCTAssertTrue(follow.isFollowing)
    }

    func testScrollUpDuringStreamStaysUnpinnedUntilSendOrJump() {
        let follow = CoordinatorChatFollowState()
        follow.geometryChanged(geometry(600))
        follow.phaseChanged(.interacting, geometry: geometry(600))
        follow.geometryChanged(geometry(400))
        XCTAssertFalse(follow.isFollowing)
        follow.phaseChanged(.decelerating, geometry: geometry(350))
        follow.phaseChanged(.idle, geometry: geometry(300))
        for height: CGFloat in [1100, 1250, 1500, 1700] {
            follow.geometryChanged(geometry(300, height: height))
            XCTAssertFalse(follow.isFollowing)
            XCTAssertFalse(follow.shouldFollowLayout)
        }
        follow.pinToBottom()
        XCTAssertTrue(follow.shouldFollowLayout)
        follow.geometryChanged(geometry(300, height: 1800))
        XCTAssertTrue(follow.isFollowing)
    }

    func testScrollingDownWhileContentGrowsDoesNotUnpin() {
        let follow = CoordinatorChatFollowState()
        follow.geometryChanged(geometry(600))
        follow.phaseChanged(.interacting, geometry: geometry(600))
        follow.geometryChanged(geometry(600, height: 1200))
        follow.geometryChanged(geometry(650, height: 1200))
        follow.phaseChanged(.idle, geometry: geometry(650, height: 1200))
        XCTAssertTrue(follow.shouldFollowLayout)
    }

    func testPauseFollowingUnpinsUntilExplicitPinOrScrollToBottom() {
        let follow = CoordinatorChatFollowState()
        follow.geometryChanged(geometry(600))
        XCTAssertTrue(follow.shouldFollowLayout)

        follow.pauseFollowing()
        XCTAssertFalse(follow.isFollowing)
        XCTAssertFalse(follow.shouldFollowLayout)

        // Subsequent layout growth (such as expanding a collapsed message) stays unpinned.
        follow.geometryChanged(geometry(600, height: 2400))
        XCTAssertFalse(follow.isFollowing)
        XCTAssertFalse(follow.shouldFollowLayout)

        follow.pinToBottom()
        XCTAssertTrue(follow.shouldFollowLayout)
    }

    func testExplicitPinSupersedesAnActiveGesture() {
        let follow = CoordinatorChatFollowState()
        follow.geometryChanged(geometry(600))
        follow.phaseChanged(.interacting, geometry: geometry(400))
        XCTAssertFalse(follow.isFollowing)
        follow.pinToBottom()
        follow.geometryChanged(geometry(600))
        follow.phaseChanged(.idle, geometry: geometry(600))
        XCTAssertTrue(follow.shouldFollowLayout)
    }

    func testLayoutDuringGestureAndProgrammaticScrollingDoNotUnpin() {
        let follow = CoordinatorChatFollowState()
        follow.geometryChanged(geometry(600))
        follow.phaseChanged(.interacting, geometry: geometry(600))
        follow.geometryChanged(geometry(700, height: 1200))
        XCTAssertTrue(follow.isFollowing)
        XCTAssertFalse(follow.shouldFollowLayout)
        follow.phaseChanged(.idle, geometry: geometry(700, height: 1200))
        follow.phaseChanged(.animating, geometry: geometry(700, height: 1200))
        follow.geometryChanged(geometry(750, height: 1200))
        XCTAssertTrue(follow.isFollowing)
    }

    func testScrollingBackToBottomRepinsIncludingFinalPhaseMovement() {
        let follow = CoordinatorChatFollowState()
        follow.geometryChanged(geometry(600))
        follow.phaseChanged(.interacting, geometry: geometry(400))
        XCTAssertFalse(follow.isFollowing)
        follow.phaseChanged(.idle, geometry: geometry(590))
        XCTAssertTrue(follow.shouldFollowLayout)
    }

    func testOnlyExplicitSendsRequestRepinning() throws {
        let model = CoordinatorChatModel()
        model.appSessionRegistered()
        model.loadFixture(items: [])
        model.sendMessage = { _, _, _, _ in "send" }
        XCTAssertEqual(model.sendScrollVersion, 0)
        XCTAssertFalse(model.send(text: "  "))
        XCTAssertEqual(model.sendScrollVersion, 0)
        XCTAssertTrue(model.send(text: "hello"))
        XCTAssertEqual(model.sendScrollVersion, 1)
        let outgoing = try XCTUnwrap(model.outgoing.first)
        model.apply(.sent(clientMessageId: outgoing.clientMessageId), requestId: "send")
        XCTAssertEqual(model.sendScrollVersion, 1)
        model.sendMessage = { _, _, _, _ in nil }
        XCTAssertFalse(model.send(text: "cannot deliver"))
        XCTAssertEqual(model.sendScrollVersion, 1)
    }

    func testHostedPanelFollowsSendStreamToolAndTurnEnd() throws {
        try checkHostedPanel(scrollUp: false)
    }

    func testElasticOverscrollPastBottomKeepsFollowing() {
        let follow = CoordinatorChatFollowState()
        follow.geometryChanged(geometry(600))
        follow.phaseChanged(.interacting, geometry: geometry(600))
        follow.geometryChanged(geometry(660))
        XCTAssertTrue(geometry(660).isAtBottom)
        XCTAssertTrue(follow.isFollowing)
        // Elastic rebound decreases offsetY while still past the bottom edge.
        follow.geometryChanged(geometry(630))
        XCTAssertTrue(geometry(630).isAtBottom)
        XCTAssertTrue(follow.isFollowing)
        follow.phaseChanged(.decelerating, geometry: geometry(625))
        XCTAssertTrue(follow.isFollowing)
        // Content growth coinciding with the final rebound sample must not leave follow paused.
        follow.phaseChanged(.idle, geometry: geometry(605, height: 1100))
        XCTAssertTrue(follow.isFollowing)
        XCTAssertTrue(follow.shouldFollowLayout)
    }

    func testScrollUpAcrossLazyHeightChangeUnpinsImmediately() {
        let follow = CoordinatorChatFollowState()
        follow.geometryChanged(geometry(17_250, height: 17_970, viewport: 720))
        follow.phaseChanged(.interacting, geometry: geometry(0, height: 67_050, viewport: 720))
        XCTAssertFalse(follow.isFollowing)
        follow.phaseChanged(.idle, geometry: geometry(0, height: 67_050, viewport: 720))
        XCTAssertFalse(follow.isFollowing)
        XCTAssertFalse(follow.shouldFollowLayout)
    }

    func testPrePhaseClipMovementStillUpdatesPinInBothDirections() {
        let probe = CoordinatorChatRenderProbe()
        let follow = CoordinatorChatFollowState()
        follow.renderProbe = probe
        follow.geometryChanged(geometry(17_250, height: 17_970, viewport: 720))
        // Discrete wheel moves clip bounds and triggers lazy row measurement
        // before SwiftUI commits the interacting phase at BeforeWaiting. A
        // catch-up already queued before the wheel jump must defer past
        // BeforeWaiting so that phase update cancels it.
        var queuedScrolls = 0
        follow.scheduleCatchUpIfNeeded { queuedScrolls += 1 }
        follow.clipBoundsChanged(geometry(0, height: 17_970, viewport: 720))
        follow.geometryChanged(geometry(0, height: 67_050, viewport: 720))
        let observer = CFRunLoopObserverCreateWithHandler(
            nil, CFRunLoopActivity.beforeWaiting.rawValue, false, 2_000_000
        ) { _, _ in
            MainActor.assumeIsolated {
                follow.phaseChanged(.interacting, geometry: self.geometry(0, height: 67_050, viewport: 720))
            }
        }
        CFRunLoopAddObserver(CFRunLoopGetMain(), observer, .commonModes)
        defer { CFRunLoopRemoveObserver(CFRunLoopGetMain(), observer, .commonModes) }
        drainFollowActions()
        let deadline = Date().addingTimeInterval(5)
        while follow.isFollowing, Date() < deadline {
            RunLoop.current.run(until: Date().addingTimeInterval(0.01))
        }
        XCTAssertEqual(queuedScrolls, 0)
        XCTAssertFalse(follow.isFollowing)
        follow.phaseChanged(.idle, geometry: geometry(0, height: 67_050, viewport: 720))
        XCTAssertFalse(follow.shouldFollowLayout)
        XCTAssertGreaterThanOrEqual(probe.followStateUpdates, 1)

        // Scrolling back to the bottom in one discrete wheel event repins even
        // if clip bounds reach the bottom before the interacting phase arrives.
        follow.geometryChanged(geometry(66_330, height: 67_050, viewport: 720))
        follow.phaseChanged(.interacting, geometry: geometry(66_330, height: 67_050, viewport: 720))
        follow.phaseChanged(.idle, geometry: geometry(66_330, height: 67_050, viewport: 720))
        XCTAssertTrue(follow.shouldFollowLayout)
    }

    func testNativeLiveScrollUnpinsSynchronouslyEvenIfSwiftUIPhaseCoalesces() {
        let probe = CoordinatorChatRenderProbe()
        let follow = CoordinatorChatFollowState()
        follow.renderProbe = probe
        follow.geometryChanged(geometry(760, height: 1380, viewport: 620))
        follow.nativeLiveScrolled(geometry(460, height: 1380, viewport: 620))
        XCTAssertFalse(follow.isFollowing)
        XCTAssertFalse(follow.shouldFollowLayout)
        XCTAssertEqual(probe.followStateUpdates, 1)

        // If SwiftUI later delivers the interacting/idle callbacks, the pin
        // decision is idempotent and does not emit extra follow-state updates.
        follow.phaseChanged(.interacting, geometry: geometry(460, height: 1380, viewport: 620))
        follow.phaseChanged(.idle, geometry: geometry(460, height: 1380, viewport: 620))
        XCTAssertFalse(follow.shouldFollowLayout)
        XCTAssertGreaterThanOrEqual(probe.followStateUpdates, 1)
    }

    func testPrePhaseClipJumpWithoutUserPhaseStillCatchesUp() {
        let follow = CoordinatorChatFollowState()
        follow.geometryChanged(geometry(600))
        let caughtUp = expectation(description: "Catch-up after the phase commit opportunity")
        var scrolls = 0
        follow.scheduleCatchUpIfNeeded {
            scrolls += 1
            caughtUp.fulfill()
        }
        // A clip movement can also be a layout correction without a user phase.
        follow.clipBoundsChanged(geometry(400))
        wait(for: [caughtUp], timeout: 5)
        XCTAssertEqual(scrolls, 1)
        XCTAssertTrue(follow.shouldFollowLayout)
    }

    func testHeightCollapseDuringUpwardGestureDoesNotRepinUnpinnedUser() {
        let follow = CoordinatorChatFollowState()
        var scrolls = 0
        follow.geometryChanged(geometry(600))
        follow.phaseChanged(.interacting, geometry: geometry(400))
        XCTAssertFalse(follow.isFollowing)
        follow.geometryChanged(geometry(300, height: 800))
        XCTAssertFalse(follow.isFollowing)
        follow.scheduleCatchUpIfNeeded { scrolls += 1 }
        follow.phaseChanged(.idle, geometry: geometry(300, height: 800))
        drainFollowActions()
        XCTAssertFalse(follow.shouldFollowLayout)
        XCTAssertEqual(scrolls, 0)
    }

    func testEndingNativeLiveScrollWhilePinnedRequestsCatchUp() {
        let follow = CoordinatorChatFollowState()
        var layoutRequests = 0
        follow.layoutChanged = { layoutRequests += 1 }
        follow.setNativeLiveScrolling(true)
        follow.setNativeLiveScrolling(false)
        XCTAssertEqual(layoutRequests, 1)
    }

    func testViewportWidthReflowShrinkingOffsetDoesNotUnpin() {
        let follow = CoordinatorChatFollowState()
        let narrow = CoordinatorChatScrollGeometry(
            offsetY: 49_300,
            contentSize: CGSize(width: 420, height: 50_000),
            containerSize: CGSize(width: 420, height: 700)
        )
        let wide = CoordinatorChatScrollGeometry(
            offsetY: 34_441,
            contentSize: CGSize(width: 640, height: 36_305),
            containerSize: CGSize(width: 640, height: 700)
        )
        follow.geometryChanged(narrow)
        follow.nativeLiveScrolled(wide)
        XCTAssertTrue(follow.isFollowing)
        follow.phaseChanged(.interacting, geometry: wide)
        follow.phaseChanged(.idle, geometry: wide)
        XCTAssertTrue(follow.shouldFollowLayout)
    }

    func testCollapsingLazyEstimateWhileApproachingBottomDoesNotUnpin() {
        let follow = CoordinatorChatFollowState()
        follow.geometryChanged(geometry(99_919, height: 120_752, viewport: 720))
        follow.phaseChanged(.interacting, geometry: geometry(17_327, height: 19_135, viewport: 720))
        XCTAssertTrue(follow.isFollowing)
        follow.phaseChanged(.idle, geometry: geometry(17_327, height: 19_135, viewport: 720))
        XCTAssertTrue(follow.shouldFollowLayout)

        // When unpinned at the top, a collapse of the inflated lazy height
        // estimate does not re-establish following, including when AppKit
        // reports the pre-collapse live scroll before SwiftUI delivers the
        // interacting phase callback after layout. Only reaching the bottom
        // repins.
        follow.phaseChanged(.interacting, geometry: geometry(0, height: 120_752, viewport: 720))
        follow.phaseChanged(.idle, geometry: geometry(0, height: 120_752, viewport: 720))
        XCTAssertFalse(follow.isFollowing)
        follow.nativeLiveScrolled(geometry(99_919, height: 120_752, viewport: 720))
        follow.phaseChanged(.interacting, geometry: geometry(17_327, height: 19_135, viewport: 720))
        follow.phaseChanged(.idle, geometry: geometry(17_327, height: 19_135, viewport: 720))
        XCTAssertFalse(follow.shouldFollowLayout)
    }

    func testInformationalNoticeCanBeSelectedAndCopied() throws {
        let noticeText = "Engine notice: selectable informational message"
        let model = CoordinatorChatModel()
        model.appSessionRegistered()
        model.loadFixture(items: [
            CoordinatorChatItem(
                id: "notice-info",
                seq: 1,
                updatedSeq: 1,
                tsMs: 0,
                kind: .notice(CoordinatorChatNoticeItem(
                    noticeKind: .info,
                    text: noticeText,
                    postTokens: nil,
                    preTokens: nil,
                    trigger: nil
                ))
            ),
        ])
        let host = NSHostingView(rootView: CoordinatorChatPanel(model: model).frame(width: 420, height: 320))
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 420, height: 320),
            styleMask: [.titled],
            backing: .buffered,
            defer: false
        )
        window.contentView = host
        defer { window.contentView = nil }
        settle(host)

        func descendants(_ view: NSView) -> [NSView] {
            [view] + view.subviews.flatMap(descendants)
        }
        let scroll = try XCTUnwrap(CoordinatorChatFollowFixture.findScroll(in: host))
        let candidates = descendants(scroll).filter { view in
            !(view is CoordinatorChatComposerNSTextView)
                && view.responds(to: #selector(NSText.selectAll(_:)))
                && view.responds(to: #selector(NSText.copy(_:)))
        }
        let target = try XCTUnwrap(
            candidates.first,
            "Informational notice must render a selectable responder view inside the conversation list"
        )
        XCTAssertTrue(window.makeFirstResponder(target))
        target.perform(#selector(NSText.selectAll(_:)), with: nil)
        let copyItem = NSMenuItem(title: "Copy", action: #selector(NSText.copy(_:)), keyEquivalent: "")
        copyItem.target = target
        let menu = NSMenu()
        menu.addItem(copyItem)
        menu.update()
        XCTAssertTrue(copyItem.isEnabled)
        // Export the rendered responder's selection through AppKit's Services
        // API so concurrent test processes never share the general pasteboard.
        let pasteboard = NSPasteboard.withUniqueName()
        defer { pasteboard.releaseGlobally() }
        pasteboard.clearContents()
        let requestor = try XCTUnwrap(target as? NSServicesMenuRequestor)
        XCTAssertEqual(requestor.writeSelection?(to: pasteboard, types: [.string]), true)
        XCTAssertEqual(pasteboard.string(forType: .string), noticeText)
    }

    func testCatchUpCoalescesAndRechecksUserIntent() {
        let tracker = CoordinatorChatFollowState()
        tracker.geometryChanged(geometry(600))
        var requests: [String] = []
        for label in ["first", "second", "latest"] {
            tracker.scheduleCatchUpIfNeeded { requests.append(label) }
        }
        XCTAssertTrue(requests.isEmpty, "Follow corrections must never scroll synchronously")
        drainFollowActions()
        XCTAssertEqual(requests, ["latest"])

        tracker.scheduleCatchUpIfNeeded { requests.append("cancelled") }
        tracker.phaseChanged(.interacting, geometry: geometry(600))
        tracker.geometryChanged(geometry(400))
        drainFollowActions()
        XCTAssertEqual(requests, ["latest"], "A queued follow must not override a new user scroll")
    }

    func testLaterLayoutGrowthCanFollowAfterReachingBottom() {
        let tracker = CoordinatorChatFollowState()
        var scrolls = 0
        for index in 0..<5 {
            let height = CGFloat(1000 + index * 100)
            tracker.geometryChanged(geometry(height - 600, height: height))
            tracker.scheduleCatchUpIfNeeded { scrolls += 1 }
            drainFollowActions()
            XCTAssertEqual(scrolls, index + 1)
            tracker.geometryChanged(geometry(height - 400, height: height))
        }
    }

    func testReadingRangeHandlesAShortInitialDocumentAndPreservesAnExternalInsetWrite() {
        final class FlippedDocument: NSView { override var isFlipped: Bool { true } }
        let scroll = NSScrollView(frame: NSRect(x: 0, y: 0, width: 200, height: 100))
        scroll.documentView = FlippedDocument(frame: NSRect(x: 0, y: 0, width: 200, height: 60))
        let range = CoordinatorChatReadingRange()
        range.attach(scroll)
        range.ensureReachable(40)
        XCTAssertEqual(scroll.contentInsets.bottom, 80, accuracy: 0.5)
        scroll.contentView.scroll(to: NSPoint(x: 0, y: 40))
        XCTAssertEqual(scroll.contentView.bounds.minY, 40, accuracy: 0.5)
        var insets = scroll.contentInsets
        insets.bottom = 12
        scroll.contentInsets = insets
        range.clear()
        XCTAssertEqual(scroll.contentInsets.bottom, 12, accuracy: 0.5, "Clearing restoration must preserve another inset writer's value")
    }

    func testReadingPointStaysReachableWhileReflowTemporarilyShortensDocument() {
        final class FlippedDocument: NSView { override var isFlipped: Bool { true } }
        let follow = CoordinatorChatFollowState()
        follow.pauseFollowing()
        let scroll = NSScrollView(frame: NSRect(x: 0, y: 0, width: 200, height: 100))
        var insets = scroll.contentInsets
        insets.bottom = 8
        scroll.contentInsets = insets
        let document = FlippedDocument(frame: NSRect(x: 0, y: 0, width: 200, height: 1000))
        scroll.documentView = document
        scroll.contentView.scroll(to: NSPoint(x: 0, y: 700))
        follow.noteRowFrame("reader", frame: CGRect(x: 0, y: 700, width: 200, height: 100))
        let observer = CoordinatorChatScrollLayoutCapture.Coordinator(follow: follow)
        observer.attach(scroll)
        drainFollowActions()
        document.setFrameSize(NSSize(width: 300, height: 650))
        follow.noteRowFrame("reader", frame: CGRect(x: 0, y: 600, width: 300, height: 40))
        drainFollowActions()
        XCTAssertEqual(scroll.contentView.bounds.minY, 600, accuracy: 0.5)
        XCTAssertEqual(scroll.contentInsets.bottom, 50, accuracy: 0.5)
        document.setFrameSize(NSSize(width: 300, height: 900))
        drainFollowActions()
        XCTAssertEqual(scroll.contentView.bounds.minY, 600, accuracy: 0.5)
        XCTAssertEqual(scroll.contentInsets.bottom, 8, accuracy: 0.5, "Measured content must release only the additional inset")
        observer.attach(nil)
        XCTAssertEqual(scroll.contentInsets.bottom, 8, accuracy: 0.5)
    }

    func testDiscreteWheelAfterWidthReflowBecomesNewReadingAnchorBeforeStreaming() throws {
        final class FlippedDocument: NSView { override var isFlipped: Bool { true } }
        let follow = CoordinatorChatFollowState()
        follow.pauseFollowing()
        let scroll = NSScrollView(frame: NSRect(x: 0, y: 0, width: 200, height: 100))
        let document = FlippedDocument(frame: NSRect(x: 0, y: 0, width: 200, height: 1000))
        scroll.documentView = document
        scroll.contentView.scroll(to: NSPoint(x: 0, y: 400))
        follow.noteRowFrame("reader", frame: CGRect(x: 0, y: 380, width: 200, height: 100))
        let observer = CoordinatorChatScrollLayoutCapture.Coordinator(follow: follow)
        observer.attach(scroll)
        drainFollowActions()
        document.setFrameSize(NSSize(width: 300, height: 900))
        follow.noteRowFrame("reader", frame: CGRect(x: 0, y: 280, width: 300, height: 100))
        drainFollowActions()
        XCTAssertEqual(try XCTUnwrap(follow.savedReadingAnchor).docWidthAtCapture, 300)

        // A legacy wheel has no willStart/didEndLiveScroll bracket.
        scroll.contentView.scroll(to: NSPoint(x: 0, y: 325))
        let wheelY = scroll.contentView.bounds.minY
        document.setFrameSize(NSSize(width: 300, height: 1100))
        follow.noteRowFrame("below-reader", frame: CGRect(x: 0, y: 900, width: 300, height: 150))
        drainFollowActions()
        XCTAssertEqual(scroll.contentView.bounds.minY, wheelY, accuracy: 0.5)
        observer.attach(nil)
    }

    func testRemountWaitsUntilTheSavedPointIsReachableInsideTheAnchorRow() {
        final class FlippedDocument: NSView { override var isFlipped: Bool { true } }
        let follow = CoordinatorChatFollowState()
        follow.pauseFollowing()
        follow.savedDetachedOffsetY = 600
        follow.savedReadingAnchor = CoordinatorChatReadingAnchor(
            rowID: "reader", offsetFromRowTop: 200, rowMinYAtCapture: 400,
            rowHeightAtCapture: 500, docWidthAtCapture: 200, enclosingSegmentID: nil,
            offsetFromSegmentTop: nil, segmentMinYAtCapture: nil, segmentHeightAtCapture: nil
        )
        let observer = CoordinatorChatScrollLayoutCapture.Coordinator(follow: follow)
        follow.positionReadingAnchorRow = { _, _, _ in }
        var releases = 0
        follow.releaseRealizedAnchorRow = { releases += 1 }
        let scroll = NSScrollView(frame: NSRect(x: 0, y: 0, width: 200, height: 100))
        scroll.documentView = FlippedDocument(frame: NSRect(x: 0, y: 0, width: 200, height: 1400))
        observer.attach(scroll)
        follow.noteRowFrame("reader", frame: CGRect(x: 0, y: 400, width: 200, height: 20))
        drainFollowActions()
        XCTAssertEqual(releases, 0, "A header-only measurement cannot finish restoring a point inside the message body")
        follow.noteRowFrame("reader", frame: CGRect(x: 0, y: 400, width: 200, height: 500))
        XCTAssertEqual(releases, 1, "The full row's layout event must finish restoration")
        XCTAssertEqual(scroll.contentView.bounds.minY, 600, accuracy: 0.5)
        observer.attach(nil)
    }

    func testRemountUsesSavedPointWhenAnchorRowEqualsViewportHeight() {
        final class FlippedDocument: NSView { override var isFlipped: Bool { true } }
        let follow = CoordinatorChatFollowState()
        follow.pauseFollowing()
        follow.savedDetachedOffsetY = 400
        follow.savedReadingAnchor = CoordinatorChatReadingAnchor(
            rowID: "reader", offsetFromRowTop: 20, rowMinYAtCapture: 380,
            rowHeightAtCapture: 100, docWidthAtCapture: 200, enclosingSegmentID: nil,
            offsetFromSegmentTop: nil, segmentMinYAtCapture: nil, segmentHeightAtCapture: nil
        )
        let observer = CoordinatorChatScrollLayoutCapture.Coordinator(follow: follow)
        var requestedPoint: CGFloat?
        follow.positionReadingAnchorRow = { id, anchor, offset in
            XCTAssertEqual(id, "reader")
            XCTAssertNil(anchor, "Equal-height rows must not be aligned to their top")
            requestedPoint = offset
        }
        let scroll = NSScrollView(frame: NSRect(x: 0, y: 0, width: 200, height: 100))
        scroll.documentView = FlippedDocument(frame: NSRect(x: 0, y: 0, width: 200, height: 1000))
        observer.attach(scroll)
        drainFollowActions()
        XCTAssertEqual(requestedPoint, 400)
        follow.noteRowFrame("reader", frame: CGRect(x: 0, y: 380, width: 200, height: 100))
        XCTAssertEqual(scroll.contentView.bounds.minY, 400, accuracy: 0.5)
        observer.attach(nil)
    }

    func testRemountRecognizesAnchorRowReportedBeforeScrollViewAttachment() {
        final class FlippedDocument: NSView { override var isFlipped: Bool { true } }
        let follow = CoordinatorChatFollowState()
        follow.pauseFollowing()
        follow.savedDetachedOffsetY = 400
        follow.savedReadingAnchor = CoordinatorChatReadingAnchor(
            rowID: "reader", offsetFromRowTop: 20, rowMinYAtCapture: 380,
            rowHeightAtCapture: 100, docWidthAtCapture: 200, enclosingSegmentID: nil,
            offsetFromSegmentTop: nil, segmentMinYAtCapture: nil, segmentHeightAtCapture: nil
        )
        let observer = CoordinatorChatScrollLayoutCapture.Coordinator(follow: follow)
        follow.noteRowFrame("reader", frame: CGRect(x: 0, y: 380, width: 200, height: 100))
        var realizationRequests = 0
        follow.positionReadingAnchorRow = { _, _, _ in realizationRequests += 1 }
        let scroll = NSScrollView(frame: NSRect(x: 0, y: 0, width: 200, height: 100))
        let document = FlippedDocument(frame: NSRect(x: 0, y: 0, width: 200, height: 1000))
        scroll.documentView = document
        observer.attach(scroll)
        drainFollowActions()
        XCTAssertEqual(scroll.contentView.bounds.minY, 400, accuracy: 0.5)
        XCTAssertEqual(realizationRequests, 0, "A reported, reachable row must finish restoration without another realization request")
        observer.attach(nil)
    }

    func testDiscreteWheelCancelsRemountBeforeAnchorRowIsReported() {
        final class FlippedDocument: NSView { override var isFlipped: Bool { true } }
        let follow = CoordinatorChatFollowState()
        follow.pauseFollowing()
        follow.savedDetachedOffsetY = 400
        follow.savedReadingAnchor = CoordinatorChatReadingAnchor(
            rowID: "reader", offsetFromRowTop: 20, rowMinYAtCapture: 380,
            rowHeightAtCapture: 100, docWidthAtCapture: 200, enclosingSegmentID: nil,
            offsetFromSegmentTop: nil, segmentMinYAtCapture: nil, segmentHeightAtCapture: nil
        )
        let scroll = NSScrollView(frame: NSRect(x: 0, y: 0, width: 200, height: 100))
        let document = FlippedDocument(frame: NSRect(x: 0, y: 0, width: 200, height: 1000))
        scroll.documentView = document
        let observer = CoordinatorChatScrollLayoutCapture.Coordinator(follow: follow)
        observer.attach(scroll)
        XCTAssertEqual(scroll.contentView.bounds.minY, 400, accuracy: 0.5)
        follow.noteRowFrame("new-reader", frame: CGRect(x: 0, y: 300, width: 200, height: 120))
        scroll.contentView.scroll(to: NSPoint(x: 0, y: 340))
        follow.noteRowFrame("reader", frame: CGRect(x: 0, y: 380, width: 200, height: 100))
        document.setFrameSize(NSSize(width: 200, height: 1200))
        drainFollowActions()
        XCTAssertEqual(scroll.contentView.bounds.minY, 340, accuracy: 0.5)
        observer.attach(nil)
    }

    func testEndingSwiftUIUserScrollRecapturesReadingAnchor() throws {
        final class FlippedDocument: NSView { override var isFlipped: Bool { true } }
        let follow = CoordinatorChatFollowState()
        follow.pauseFollowing()
        let scroll = NSScrollView(frame: NSRect(x: 0, y: 0, width: 200, height: 100))
        let document = FlippedDocument(frame: NSRect(x: 0, y: 0, width: 200, height: 1000))
        scroll.documentView = document
        follow.noteRowFrame("reader", frame: CGRect(x: 0, y: 300, width: 200, height: 200))
        let observer = CoordinatorChatScrollLayoutCapture.Coordinator(follow: follow)
        observer.attach(scroll)
        follow.phaseChanged(.interacting, geometry: geometry(0, viewport: 100))
        scroll.contentView.scroll(to: NSPoint(x: 0, y: 350))
        follow.phaseChanged(.idle, geometry: geometry(350, viewport: 100))
        XCTAssertEqual(try XCTUnwrap(follow.savedReadingAnchor).offsetFromRowTop, 50)
        observer.attach(nil)
    }

    func testClosingMessageOpenedWhilePinnedWaitsForLayoutThenResumesFollowing() {
        final class FlippedDocument: NSView { override var isFlipped: Bool { true } }
        let follow = CoordinatorChatFollowState()
        let scroll = NSScrollView(frame: NSRect(x: 0, y: 0, width: 200, height: 100))
        let document = FlippedDocument(frame: NSRect(x: 0, y: 0, width: 200, height: 1000))
        scroll.documentView = document
        let observer = CoordinatorChatScrollLayoutCapture.Coordinator(follow: follow)
        observer.attach(scroll)
        follow.noteRowFrame("message", frame: CGRect(x: 0, y: 900, width: 200, height: 40))
        XCTAssertTrue(follow.isFollowing)
        follow.willExpandMessage("message")
        document.setFrameSize(NSSize(width: 200, height: 2000))
        follow.noteRowFrame("message", frame: CGRect(x: 0, y: 900, width: 200, height: 1040))
        follow.willCollapseMessage("message")
        drainFollowActions()
        XCTAssertFalse(follow.isFollowing, "Closing must wait for the collapsed layout")
        document.setFrameSize(NSSize(width: 200, height: 1000))
        follow.noteRowFrame("message", frame: CGRect(x: 0, y: 900, width: 200, height: 40))
        drainFollowActions()
        XCTAssertTrue(follow.isFollowing)
        XCTAssertEqual(scroll.contentView.bounds.minY, 900, accuracy: 0.5)
        observer.attach(nil)
    }

    func testNativeLayoutObserverIgnoresOffsetsAndDetaches() {
        let follow = CoordinatorChatFollowState()
        var changes = 0
        follow.layoutChanged = { changes += 1 }
        let observer = CoordinatorChatScrollLayoutCapture.Coordinator(follow: follow)
        let scroll = NSScrollView(frame: NSRect(x: 0, y: 0, width: 200, height: 100))
        let document = NSView(frame: NSRect(x: 0, y: 0, width: 200, height: 300))
        scroll.documentView = document
        observer.attach(scroll)
        XCTAssertEqual(changes, 0)
        drainFollowActions()
        XCTAssertEqual(changes, 1)

        scroll.contentView.scroll(to: NSPoint(x: 0, y: 30))
        observer.attach(scroll)
        drainFollowActions()
        XCTAssertEqual(changes, 1, "Scrolling and unchanged layout must not request another scroll")

        document.setFrameSize(NSSize(width: 200, height: 320))
        document.setFrameSize(NSSize(width: 200, height: 340))
        XCTAssertEqual(changes, 1)
        drainFollowActions()
        XCTAssertEqual(changes, 2, "One layout pass must publish only its final size")

        observer.attach(nil)
        document.setFrameSize(NSSize(width: 200, height: 400))
        drainFollowActions()
        XCTAssertEqual(changes, 2, "Detached views must not request follow corrections")
    }

    func testPendingWheelStepEndsPinnedPrependCompensationBeforePhaseArrives() {
        final class FlippedDocumentView: NSView {
            override var isFlipped: Bool { true }
        }
        let follow = CoordinatorChatFollowState()
        let observer = CoordinatorChatScrollLayoutCapture.Coordinator(follow: follow)
        let scroll = NSScrollView(frame: NSRect(x: 0, y: 0, width: 200, height: 100))
        let document = FlippedDocumentView(frame: NSRect(x: 0, y: 0, width: 200, height: 1000))
        scroll.documentView = document
        scroll.contentView.scroll(to: NSPoint(x: 0, y: 900))
        observer.attach(scroll)
        drainFollowActions()
        observer.noteHistoryPrependVersion(1)
        document.setFrameSize(NSSize(width: 200, height: 1100))
        XCTAssertEqual(scroll.contentView.bounds.minY, 1000, accuracy: 0.5)

        // A discrete wheel tick posts bounds before SwiftUI's interacting phase.
        scroll.contentView.scroll(to: NSPoint(x: 0, y: 985))
        XCTAssertTrue(follow.hasPendingPrePhaseScroll)
        document.setFrameSize(NSSize(width: 200, height: 1110))
        XCTAssertEqual(scroll.contentView.bounds.minY, 985, accuracy: 0.5)
        XCTAssertTrue(follow.hasPendingPrePhaseScroll, "Layout must preserve the pending wheel sample")
        follow.phaseChanged(.interacting, geometry: CoordinatorChatScrollGeometry(
            offsetY: 985, contentSize: document.frame.size,
            containerSize: scroll.contentView.bounds.size, bottomInset: 0
        ))
        XCTAssertFalse(follow.isFollowing, "The delayed phase must still unpin the reader")
        document.setFrameSize(NSSize(width: 200, height: 1120))
        XCTAssertEqual(scroll.contentView.bounds.minY, 985, accuracy: 0.5)
        observer.attach(nil)
    }

    func testLiveScrollIgnoresLayoutBoundsClampWithoutDidLiveScroll() {
        final class FlippedDocumentView: NSView {
            override var isFlipped: Bool { true }
        }
        let follow = CoordinatorChatFollowState()
        let probe = CoordinatorChatRenderProbe()
        follow.renderProbe = probe
        let observer = CoordinatorChatScrollLayoutCapture.Coordinator(follow: follow)
        let scroll = NSScrollView(frame: NSRect(x: 0, y: 0, width: 200, height: 100))
        let document = FlippedDocumentView(frame: NSRect(x: 0, y: 0, width: 200, height: 1000))
        scroll.documentView = document
        scroll.contentView.scroll(to: NSPoint(x: 0, y: 900))
        observer.attach(scroll)
        drainFollowActions()
        XCTAssertTrue(follow.isFollowing)

        NotificationCenter.default.post(name: NSScrollView.willStartLiveScrollNotification, object: scroll)
        scroll.contentView.scroll(to: NSPoint(x: 0, y: 500))
        NotificationCenter.default.post(name: NSScrollView.didLiveScrollNotification, object: scroll)
        XCTAssertFalse(follow.isFollowing)

        let updatesAfterUnpin = probe.followStateUpdates
        // A lazy-layout pass can transiently clamp clip bounds to the bottom
        // during a live scroll without posting didLiveScrollNotification.
        scroll.contentView.scroll(to: NSPoint(x: 0, y: 900))
        scroll.contentView.scroll(to: NSPoint(x: 0, y: 500))
        NotificationCenter.default.post(name: NSScrollView.didEndLiveScrollNotification, object: scroll)

        XCTAssertFalse(follow.isFollowing)
        XCTAssertEqual(probe.followStateUpdates, updatesAfterUnpin)
        observer.attach(nil)
    }

    func testPrependImmediatelyAfterGestureEndAnchorsToTargetDistance() {
        final class FlippedDocumentView: NSView {
            override var isFlipped: Bool { true }
        }
        let follow = CoordinatorChatFollowState()
        let observer = CoordinatorChatScrollLayoutCapture.Coordinator(follow: follow)
        let scroll = NSScrollView(frame: NSRect(x: 0, y: 0, width: 420, height: 100))
        let document = FlippedDocumentView(frame: NSRect(x: 0, y: 0, width: 420, height: 1000))
        scroll.documentView = document
        scroll.contentView.scroll(to: NSPoint(x: 0, y: 900))
        observer.attach(scroll)
        drainFollowActions()
        XCTAssertTrue(follow.isFollowing)

        // End an upward user gesture at offset 100 (targetDistance = 900).
        follow.phaseChanged(.interacting, geometry: geometry(100, height: 1000, viewport: 100))
        follow.phaseChanged(.idle, geometry: geometry(100, height: 1000, viewport: 100))
        XCTAssertFalse(follow.isFollowing)
        XCTAssertFalse(follow.isUserScrollInProgress)
        scroll.contentView.scroll(to: NSPoint(x: 0, y: 100))

        // Immediately prepend history (well inside the old 1s grace window)
        // with a spurious clip shift before the document frame grows.
        observer.noteHistoryPrependVersion(1)
        scroll.contentView.scroll(to: NSPoint(x: 0, y: 140))
        document.setFrameSize(NSSize(width: 420, height: 1500))
        XCTAssertEqual(scroll.contentView.bounds.minY, 600, accuracy: 0.5)

        // A second growth after another spurious shift keeps the original
        // anchor distance (900) instead of overwriting it from the shift.
        scroll.contentView.scroll(to: NSPoint(x: 0, y: 630))
        document.setFrameSize(NSSize(width: 420, height: 1700))
        XCTAssertEqual(scroll.contentView.bounds.minY, 800, accuracy: 0.5)
        observer.attach(nil)
    }

    func testNativeAndSwiftUIGeometryAtSameOffsetDoNotDoubleCountUnpin() {
        let follow = CoordinatorChatFollowState()
        let probe = CoordinatorChatRenderProbe()
        follow.renderProbe = probe
        follow.geometryChanged(geometry(600))
        follow.phaseChanged(.interacting, geometry: geometry(600))
        probe.followStateUpdates = 0

        follow.nativeLiveScrolled(geometry(500))
        follow.geometryChanged(geometry(500))

        XCTAssertFalse(follow.isFollowing)
        XCTAssertEqual(probe.followStateUpdates, 1)
    }

    private func drainFollowActions() {
        let drained = expectation(description: "Queued follow actions completed")
        DispatchQueue.main.async { drained.fulfill() }
        wait(for: [drained], timeout: 1)
    }

    func testHostedPanelStaysUnpinnedWhenUserScrollsUpDuringReply() throws {
        try checkHostedPanel(scrollUp: true)
    }

    func testReturningToBottomKeepsFollowingComposerResize() throws {
        let fixture = CoordinatorChatFollowFixture()
        let probe = CoordinatorChatRenderProbe()
        let host = NSHostingView(rootView: CoordinatorChatPanel(model: fixture.model)
            .environment(\.coordinatorChatRenderProbe, probe))
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 420, height: 620),
                              styleMask: [.titled], backing: .buffered, defer: false)
        window.contentView = host
        defer { window.contentView = nil }
        settle(host)
        let scroll = try XCTUnwrap(CoordinatorChatFollowFixture.findScroll(in: host))
        // Let the initial queued follow finish before driving the history gesture.
        assertAtBottom(scroll)
        for delta: Int32 in [100_000, -100_000] {
            let phases = probe.nonIdleScrollPhases
            try CoordinatorChatPerformanceFixture.scroll(scroll, delta: delta)
            if delta > 0 {
                // A single oversized wheel event can be clamped before the
                // clip view reaches the top; keep scrolling until it does.
                let topDeadline = Date().addingTimeInterval(2)
                while scroll.documentVisibleRect.minY >= 20, Date() < topDeadline {
                    try CoordinatorChatPerformanceFixture.scroll(scroll, delta: 2_000)
                    host.layoutSubtreeIfNeeded()
                    RunLoop.current.run(until: Date().addingTimeInterval(0.02))
                }
            }
            let deadline = Date().addingTimeInterval(2)
            repeat { settle(host) }
            while (probe.nonIdleScrollPhases == phases || probe.scrollPhase != .idle) && Date() < deadline
            XCTAssertGreaterThan(probe.nonIdleScrollPhases, phases)
            XCTAssertEqual(probe.scrollPhase, .idle)
            // Complete the deferred target update and lazy row measurement.
            for _ in 0..<3 { settle(host) }
            if delta > 0 { assertAtTop(scroll) }
        }
        assertAtBottom(scroll)
        let offsetBeforeComposer = scroll.documentVisibleRect.minY
        let commandsBeforeComposer = probe.scrollCommands
        fixture.model.draft = String(repeating: "A longer draft grows the composer.\n", count: 12)
        settle(host)
        XCTAssertEqual(probe.scrollCommands, commandsBeforeComposer,
                       "Growing the composer must not issue a scroll command")
        XCTAssertEqual(scroll.documentVisibleRect.minY, offsetBeforeComposer, accuracy: 1,
                       "Growing the composer must not move the scroll position")
        XCTAssertEqual(probe.isFollowing?(), true,
                       "Growing the composer must preserve tail-follow intent")
        fixture.stream()
        settle(host)
        assertAtBottom(scroll)
    }

    func testLargeScrollAcrossOversizedHandoffStaysAtTopAndRepinsAtTail() throws {
        let model = CoordinatorChatPerformanceFixture.model()
        let probe = CoordinatorChatRenderProbe()
        let host = NSHostingView(rootView: CoordinatorChatPanel(model: model)
            .environment(\.coordinatorChatRenderProbe, probe)
            .frame(width: 480, height: 720))
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 480, height: 720),
                              styleMask: [.titled], backing: .buffered, defer: false)
        window.contentView = host
        defer { window.contentView = nil }
        settle(host)
        let scroll = try XCTUnwrap(CoordinatorChatFollowFixture.findScroll(in: host))
        assertAtBottom(scroll)

        probe.scrollCommands = 0
        let phasesBeforeTop = probe.nonIdleScrollPhases
        try CoordinatorChatPerformanceFixture.scroll(scroll, delta: 100_000)
        // A single oversized wheel event can be clamped before the
        // clip view reaches the top; keep scrolling until it does.
        let reachTopDeadline = Date().addingTimeInterval(2)
        while scroll.documentVisibleRect.minY >= 20, Date() < reachTopDeadline {
            try CoordinatorChatPerformanceFixture.scroll(scroll, delta: 2_000)
            host.layoutSubtreeIfNeeded()
            RunLoop.current.run(until: Date().addingTimeInterval(0.02))
        }
        let idleDeadline = Date().addingTimeInterval(2)
        repeat { settle(host) }
        while (probe.nonIdleScrollPhases == phasesBeforeTop || probe.scrollPhase != .idle)
            && Date() < idleDeadline
        // Count only catch-up issued after the gesture has settled at the
        // top. A clamped first wheel can schedule one follow command while
        // still pinned; the invariant is that lazy measurement of the
        // oversized handoff must not re-pin afterward.
        probe.scrollCommands = 0
        for _ in 0..<3 { settle(host) }
        XCTAssertEqual(probe.scrollPhase, .idle)
        XCTAssertEqual(probe.isFollowing?(), false)
        XCTAssertEqual(probe.scrollCommands, 0)
        assertAtTop(scroll)

        let phasesBeforeTail = probe.nonIdleScrollPhases
        try CoordinatorChatPerformanceFixture.scroll(scroll, delta: -100_000)
        let tailDeadline = Date().addingTimeInterval(2)
        repeat { settle(host) }
        while (probe.nonIdleScrollPhases == phasesBeforeTail || probe.scrollPhase != .idle)
            && Date() < tailDeadline
        for _ in 0..<3 { settle(host) }
        XCTAssertEqual(probe.scrollPhase, .idle)
        XCTAssertEqual(probe.isFollowing?(), true)
        assertAtBottom(scroll)
    }

    func testLongTableFollowsViewportResizeAndSettles() throws {
        try checkLongTable(selectBeforeStreaming: true)
    }

    func testLongTableCanBeSelectedAfterStreamingWithoutPriorSelection() throws {
        try checkLongTable(selectBeforeStreaming: false)
    }

    private func checkLongTable(selectBeforeStreaming: Bool) throws {
        let model = CoordinatorChatModel(publishInterval: .zero)
        model.appSessionRegistered()
        model.loadFixture(items: (1...12).map { index in CoordinatorChatItem(
            id: "table-\(index)", seq: UInt64(index), updatedSeq: UInt64(index), tsMs: 0,
            kind: .message(CoordinatorChatMessageItem(
                role: .coordinator, text: BossMarkdownLayoutCapture.markdown + String(repeating: "\n\nEarlier context.", count: index),
                clientMessageId: nil, messageId: nil, sender: nil
            ))
        ) })
        let host = NSHostingView(rootView: CoordinatorChatPanel(model: model))
        // Match HostedCoordinatorChatPanel: the parent supplies the size.
        // Intrinsic/min/max probes otherwise remeasure every mounted table
        // during streaming and resize, delaying queued layout/follow updates.
        host.sizingOptions = []
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 520, height: 700),
                              styleMask: [.titled, .resizable], backing: .buffered, defer: false)
        window.contentView = host
        defer { window.contentView = nil }
        settleRenderedTranscript(host)
        let scroll = try XCTUnwrap(CoordinatorChatFollowFixture.findScroll(in: host))
        for width: CGFloat in [560, 420, 640, 520] {
            window.setContentSize(NSSize(width: width, height: 700))
            settleRenderedTranscript(host)
            XCTAssertEqual(host.frame.size, NSSize(width: width, height: 700))
            assertAtBottom(scroll)
            if selectBeforeStreaming {
                XCTAssertNoThrow(try BossMarkdownLayoutCapture.selectText(in: window), "Visible table at width \(width)")
            }
        }
        var reply = BossMarkdownLayoutCapture.markdown
        for index in 0..<12 {
            let delta = index == 0 ? reply : "\n\nA new streamed paragraph \(index).\n"
            model.draft += "Typing while a long table is visible. "
            model.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1", update: .delta(
                CoordinatorChatMessageDelta(itemId: "streamed-table", seq: UInt64(index + 100),
                                            offset: index == 0 ? 0 : reply.utf8.count, text: delta)
            )))
            if index > 0 { reply += delta }
            window.setContentSize(NSSize(width: index.isMultiple(of: 2) ? 560 : 520, height: 700))
            settleRenderedTranscript(host)
        }
        model.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1", update: .item(
            CoordinatorChatItem(id: "streamed-table", seq: 112, updatedSeq: 112, tsMs: 0,
                kind: .message(CoordinatorChatMessageItem(
                    role: .coordinator, text: reply, clientMessageId: nil, messageId: nil, sender: nil
                )))
        )))
        settleRenderedTranscript(host)
        assertAtBottom(scroll)
        XCTAssertNoThrow(try BossMarkdownLayoutCapture.selectText(in: window), "Visible table after streaming")
        let settledOffset = scroll.documentVisibleRect.origin
        let settledSize = scroll.documentView?.frame.size
        for _ in 0..<3 {
            settleRenderedTranscript(host)
            XCTAssertEqual(scroll.documentVisibleRect.origin, settledOffset)
            XCTAssertEqual(scroll.documentView?.frame.size, settledSize)
        }
    }

    private func settleRenderedTranscript(_ host: NSView, file: StaticString = #filePath, line: UInt = #line) {
        // Resizing a long lazy transcript takes several layout and queued
        // follow passes. Wait for stable geometry before checking the edge.
        let started = Date()
        var previous: NSRect?
        var stableTurns = 0
        var samples: [String] = []
        settle(host, legacyScrollers: true)
        // The first render took 5.57s in CI before even producing a sample.
        // Give convergence its own window after mounting/measuring the tables;
        // the Bazel test timeout still bounds the complete rendering workload.
        let initialLayoutDuration = Date().timeIntervalSince(started)
        let deadline = Date().addingTimeInterval(5)
        repeat {
            settle(host, legacyScrollers: true, delay: 0.02)
            host.layoutSubtreeIfNeeded()
            let scroll = CoordinatorChatFollowFixture.findScroll(in: host)
            let geometry = NSRect(origin: scroll?.documentVisibleRect.origin ?? .zero,
                                  size: scroll?.documentView?.frame.size ?? .zero)
            stableTurns = geometry == previous ? stableTurns + 1 : 0
            previous = geometry
            samples.append("\(Date().timeIntervalSince(started))s: \(geometry), host=\(host.frame), stable=\(stableTurns)")
        } while stableTurns < 3 && Date() < deadline
        print("TABLE_LAYOUT initial=\(initialLayoutDuration)s total=\(Date().timeIntervalSince(started))s samples=\(samples.count) stable=\(stableTurns)")
        XCTAssertEqual(stableTurns, 3,
                       "Rendered transcript layout did not settle. Samples: \(samples.joined(separator: "; "))",
                       file: file, line: line)
    }

    private func checkHostedPanel(scrollUp: Bool) throws {
        let fixture = CoordinatorChatFollowFixture()
        let probe = CoordinatorChatRenderProbe()
        let host = NSHostingView(rootView: CoordinatorChatPanel(model: fixture.model)
            .environment(\.coordinatorChatRenderProbe, probe)
            .frame(width: 420, height: 620))
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 420, height: 620),
                              styleMask: [.titled], backing: .buffered, defer: false)
        window.contentView = host
        defer { window.contentView = nil }
        settle(host)
        let scroll = try XCTUnwrap(CoordinatorChatFollowFixture.findScroll(in: host))
        assertAtBottom(scroll)
        fixture.send()
        XCTAssertTrue(fixture.model.draft.isEmpty)
        XCTAssertEqual(fixture.model.sendScrollVersion, 1)
        settle(host)
        assertAtBottom(scroll)
        for _ in 0..<4 {
            fixture.stream()
            settle(host)
            assertAtBottom(scroll)
        }
        if scrollUp {
            try CoordinatorChatFollowFixture.scrollUp(in: host)
            settle(host)
            XCTAssertLessThan(scroll.documentVisibleRect.maxY, (scroll.documentView?.frame.height ?? 0) - 100)
        }
        let offset = scroll.documentVisibleRect.minY
        let commandsBeforeReply = probe.scrollCommands
        fixture.stream()
        fixture.finish()
        settle(host)
        if scrollUp {
            XCTAssertEqual(probe.scrollCommands, commandsBeforeReply)
            XCTAssertEqual(scroll.documentVisibleRect.minY, offset, accuracy: 1)
            fixture.model.draft = "Send while continuing to read history"
            XCTAssertTrue(fixture.model.submitDraft())
            settle(host)
            XCTAssertEqual(scroll.documentVisibleRect.minY, offset, accuracy: 1)
            try AccessibilityTestHelpers.withAccessibilityTree {
                let jump = try XCTUnwrap(AccessibilityTestHelpers.findIdentifier("coordinator-chat-jump-to-latest", in: host))
                XCTAssertTrue(AccessibilityTestHelpers.performPress(jump))
            }
            settle(host)
            assertAtBottom(scroll)
            fixture.model.apply(CoordinatorChatTopicEvent(generation: "fixture-gen-1", update: .delta(
                CoordinatorChatMessageDelta(itemId: "second-reply", seq: 200, offset: 0,
                                            text: String(repeating: "The next reply keeps following.\n\n", count: 8))
            )))
            settle(host)
        }
        assertAtBottom(scroll)
    }

    func testLongStaticTranscriptScrollWorkIsBounded() throws {
        try checkStaticScroll(trackpad: false)
    }

    func testLongStaticTranscriptTrackpadMomentumWorkIsBounded() throws {
        try checkStaticScroll(trackpad: true)
    }

    private func checkStaticScroll(trackpad: Bool) throws {
        let fixture = CoordinatorChatFollowFixture(historyCount: 300)
        let probe = CoordinatorChatRenderProbe()
        let host = NSHostingView(rootView: CoordinatorChatPanel(model: fixture.model)
            .environment(\.coordinatorChatRenderProbe, probe)
            .frame(width: 420, height: 620))
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 420, height: 620),
                              styleMask: [.titled], backing: .buffered, defer: false)
        window.contentView = host
        defer { window.contentView = nil }
        for _ in 0..<2 { settle(host) }
        let scroll = try XCTUnwrap(CoordinatorChatFollowFixture.findScroll(in: host))
        assertAtBottom(scroll)
        probe.panelEvaluations = 0
        probe.followStateUpdates = 0
        probe.scrollCommands = 0
        probe.nonIdleScrollPhases = 0
        let initialOffset = scroll.documentVisibleRect.minY
        for index in 0..<60 {
            if trackpad {
                // Quartz phase values: began, changed, ended; then momentum
                // begin, continue, end. Deliver directly to the isolated view.
                let phase: Int64 = index == 0 ? 1 : (index < 30 ? 2 : (index == 30 ? 4 : 0))
                let momentum: Int64 = index == 31 ? 1 : (index > 31 ? (index == 59 ? 3 : 2) : 0)
                try CoordinatorChatFollowFixture.scroll(in: host, pixels: 100, phase: phase, momentum: momentum)
            } else {
                try CoordinatorChatFollowFixture.scrollUp(in: host)
            }
            host.layoutSubtreeIfNeeded()
            RunLoop.current.run(until: Date().addingTimeInterval(0.02))
        }
        let deadline = Date().addingTimeInterval(2)
        while probe.scrollPhase != .idle, Date() < deadline {
            host.layoutSubtreeIfNeeded()
            RunLoop.current.run(until: Date().addingTimeInterval(0.02))
        }
        settle(host)
        XCTAssertEqual(probe.scrollPhase, .idle)
        XCTAssertLessThan(scroll.documentVisibleRect.minY, initialOffset - 1000)
        XCTAssertGreaterThan(probe.nonIdleScrollPhases, 0)
        XCTAssertEqual(probe.scrollCommands, 0)
        XCTAssertLessThanOrEqual(probe.followStateUpdates, trackpad ? 6 : 4)
        XCTAssertLessThanOrEqual(probe.panelEvaluations, 4)
    }

    private func settle(_ host: NSView, legacyScrollers: Bool = false, delay: TimeInterval = 0.15) {
        host.layoutSubtreeIfNeeded()
        if legacyScrollers { setLegacyScrollers(in: host) }
        RunLoop.current.run(until: Date().addingTimeInterval(delay))
        host.layoutSubtreeIfNeeded()
    }

    private func setLegacyScrollers(in view: NSView) {
        if let scroll = view as? NSScrollView, scroll.scrollerStyle != .legacy {
            scroll.scrollerStyle = .legacy
        }
        for child in view.subviews { setLegacyScrollers(in: child) }
    }

    private func assertAtTop(_ scroll: NSScrollView, file: StaticString = #filePath, line: UInt = #line) {
        // A large wheel event can still be settling when the phase reports idle.
        // Wait for a stable top offset instead of sampling one layout pass.
        let deadline = Date().addingTimeInterval(2)
        var stableTurns = 0
        var previousMinY: CGFloat?
        while stableTurns < 3, Date() < deadline {
            scroll.window?.contentView?.layoutSubtreeIfNeeded()
            RunLoop.current.run(until: Date().addingTimeInterval(0.02))
            let minY = scroll.documentVisibleRect.minY
            if minY < 20, previousMinY == minY {
                stableTurns += 1
            } else {
                stableTurns = 0
            }
            previousMinY = minY
        }
        XCTAssertLessThan(scroll.documentVisibleRect.minY, 20, file: file, line: line)
    }

    private func assertAtBottom(_ scroll: NSScrollView, file: StaticString = #filePath, line: UInt = #line) {
        // Following is queued outside the SwiftUI update. Lazy measurement and
        // composer resizing can schedule another catch-up after the first turn.
        // Observe the destination rather than assuming one fixed delay is enough.
        let deadline = Date().addingTimeInterval(2)
        var stableTurns = 0
        var previousHeight: CGFloat?
        while stableTurns < 3, Date() < deadline {
            scroll.window?.contentView?.layoutSubtreeIfNeeded()
            RunLoop.current.run(until: Date().addingTimeInterval(0.02))
            let height = scroll.documentView?.frame.height ?? 0
            let bottom = scroll.documentVisibleRect.maxY
            if bottom >= height - 20, bottom <= height + 1, previousHeight == height {
                stableTurns += 1
            } else {
                stableTurns = 0
            }
            previousHeight = height
        }
        let height = scroll.documentView?.frame.height ?? 0
        XCTAssertGreaterThan(height, scroll.contentSize.height, file: file, line: line)
        XCTAssertGreaterThanOrEqual(scroll.documentVisibleRect.maxY, height - 20, file: file, line: line)
        XCTAssertLessThanOrEqual(scroll.documentVisibleRect.maxY, height + 1, file: file, line: line)
    }
}
