import AppKit
import SwiftUI
import XCTest
@testable import Boss

/// Continuous scroll-position regression tests for coordinator chat transcripts
/// containing 4 KB, 16 KB, and 64 KB automatic messages alongside long
/// coordinator replies that remain expanded in full.
///
/// Unlike end-of-phase snapshot checks, `TranscriptPositionRecorder` hooks
/// `NSView.boundsDidChangeNotification` and `NSView.frameDidChangeNotification`
/// directly on the transcript `NSScrollView` so even a single transient frame
/// that flashes to `minY = 0` or lands inside an earlier massive message fails.
@MainActor
final class CoordinatorChatFlashbackRegressionTests: XCTestCase {
    func testPinnedBottomNeverFlashesEarlierLargeMessagesAcrossEventsResizeAndPanelRemount() throws {
        let fixture = Self.makeRichTranscriptModel()
        let panelHost = CollapsiblePanelHostState()
        let probe = CoordinatorChatRenderProbe()
        let host = NSHostingView(
            rootView: CollapsiblePanelHost(model: fixture.model, state: panelHost, probe: probe)
        )
        host.sizingOptions = []
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 380, height: 620),
            styleMask: [.titled, .resizable],
            backing: .buffered,
            defer: false
        )
        window.contentView = host
        window.appearance = NSAppearance(named: .aqua)
        defer {
            window.contentView = nil
            window.orderOut(nil)
        }

        let recorder = TranscriptPositionRecorder(host: host, probe: probe)
        defer { recorder.detach() }

        recorder.beginPhase("initial-mount")
        Self.pumpAndMonitor(host: host, recorder: recorder, turns: 16)

        let initialScroll = try XCTUnwrap(recorder.currentScroll)
        let initialDoc = try XCTUnwrap(initialScroll.documentView)
        XCTAssertTrue(fixture.model.followState.isFollowing)
        XCTAssertGreaterThan(initialDoc.frame.height, 8_000, "Expanded long coordinator replies must make transcript multi-screen")

        // Confirm the earlier 64 KB brief, 4 KB handoff, 16 KB handoff, and expanded 15 KB
        // coordinator reply sit thousands of points above the pinned viewport.
        let earlierLargeReplyFrame = try XCTUnwrap(
            probe.rowFrames["gen:gen-live:live-coord-15k"] ?? probe.rowFrames["gen-live:live-coord-15k"]
        )
        let forbiddenFlashCeilingY = earlierLargeReplyFrame.maxY - 120
        XCTAssertLessThan(
            forbiddenFlashCeilingY,
            initialScroll.documentVisibleRect.minY - 1_500,
            "Long expanded coordinator reply must sit well above the bottom viewport"
        )

        // 1. Streaming multi-paragraph coordinator reply + commit.
        recorder.beginPhase("streaming-reply")
        var seq = fixture.nextSeq
        var accumulated = ""
        for chunk in 1...10 {
            let deltaText = "### Live analysis block \(chunk)\n\n"
                + "- Checked scroll geometry invariance across streamed paragraphs and settled markdown blocks.\n"
                + "- Verified viewport remains pinned to the live tail without intermediate jumps.\n\n"
            let offset = accumulated.utf8.count
            accumulated += deltaText
            seq += 1
            fixture.model.apply(CoordinatorChatTopicEvent(
                generation: "gen-live",
                update: .delta(CoordinatorChatMessageDelta(
                    itemId: "stream-reply-1",
                    seq: seq,
                    offset: offset,
                    text: deltaText
                ))
            ))
            Self.pumpAndMonitor(host: host, recorder: recorder, turns: 3)
        }
        seq += 1
        let committedStreamItem = Self.makeMessage(
            id: "stream-reply-1",
            seq: seq,
            role: .coordinator,
            text: accumulated
        )
        fixture.liveItems.append(committedStreamItem)
        fixture.model.apply(CoordinatorChatTopicEvent(
            generation: "gen-live",
            update: .item(committedStreamItem)
        ))
        Self.pumpAndMonitor(host: host, recorder: recorder, turns: 10)
        recorder.assertPinnedThroughout(phase: "streaming-reply", forbiddenCeilingY: forbiddenFlashCeilingY)

        // 2. Arriving 16 KB automatic handoff update + arriving ~14 KB expanded coordinator reply.
        recorder.beginPhase("large-message-arrival")
        seq += 1
        let arrivingHandoff = Self.makeMessage(
            id: "arriving-handoff-16k",
            seq: seq,
            role: .engine,
            text: Self.makeHandoffText(targetBytes: 16 * 1024, tag: "arriving-16k")
        )
        fixture.liveItems.append(arrivingHandoff)
        fixture.model.apply(CoordinatorChatTopicEvent(generation: "gen-live", update: .item(arrivingHandoff)))
        Self.pumpAndMonitor(host: host, recorder: recorder, turns: 8)

        seq += 1
        let arrivingLongReply = Self.makeMessage(
            id: "arriving-coord-14k",
            seq: seq,
            role: .coordinator,
            text: Self.makeExpandedCoordinatorReply(targetBytes: 14 * 1024, tag: "arriving-coord")
        )
        fixture.liveItems.append(arrivingLongReply)
        fixture.model.apply(CoordinatorChatTopicEvent(generation: "gen-live", update: .item(arrivingLongReply)))
        Self.pumpAndMonitor(host: host, recorder: recorder, turns: 12)
        recorder.assertPinnedThroughout(
            phase: "large-message-arrival",
            forbiddenCeilingY: forbiddenFlashCeilingY,
            maxTransientGap: 300
        )

        // 3. Full item-list refresh (.fetch snapshot reload).
        recorder.beginPhase("item-list-refresh")
        seq += 1
        let refreshedItems = fixture.liveItems.map { item in
            CoordinatorChatItem(
                id: item.id,
                seq: item.seq,
                updatedSeq: item.updatedSeq + 50,
                tsMs: item.tsMs,
                kind: item.kind
            )
        }
        fixture.liveItems = refreshedItems
        fixture.model.apply(
            .fetch(CoordinatorChatFetchOutcome(
                generation: "gen-live",
                items: refreshedItems,
                lastSeq: seq,
                state: Self.makeBackendState(generation: "gen-live", lastSeq: seq),
                inProgress: nil
            )),
            requestId: nil
        )
        Self.pumpAndMonitor(host: host, recorder: recorder, turns: 10)
        recorder.assertPinnedThroughout(phase: "item-list-refresh", forbiddenCeilingY: forbiddenFlashCeilingY)

        // 4. Thread badges appearing and changing on both earlier and visible rows.
        recorder.beginPhase("thread-badges")
        fixture.model.apply(CoordinatorChatTopicEvent(
            generation: "gen-live",
            update: .threads(
                upserted: [
                    CoordinatorThreadSummary(
                        id: "th-scroll",
                        primaryProductId: "prod-1",
                        title: "Coordinator chat scroll stability",
                        statusLine: "Investigating chat scroll jumps",
                        status: .active
                    ),
                    CoordinatorThreadSummary(
                        id: "th-collapse",
                        primaryProductId: "prod-1",
                        title: "Automatic message collapse",
                        statusLine: "Collapsing engine briefs and handoffs",
                        status: .reported
                    ),
                ],
                removedIds: [],
                itemThreads: [
                    CoordinatorChatItemThreadTags(itemUid: "gen:gen-live:live-coord-15k", threadIds: ["th-scroll"]),
                    CoordinatorChatItemThreadTags(itemUid: "gen:gen-live:live-handoff-16k", threadIds: ["th-collapse"]),
                    CoordinatorChatItemThreadTags(itemUid: "gen:gen-live:stream-reply-1", threadIds: ["th-scroll", "th-collapse"]),
                    CoordinatorChatItemThreadTags(itemUid: "gen:gen-live:arriving-coord-14k", threadIds: ["th-scroll"]),
                ],
                threadsEnabled: true
            )
        ))
        Self.pumpAndMonitor(host: host, recorder: recorder, turns: 10)
        recorder.assertPinnedThroughout(phase: "thread-badges", forbiddenCeilingY: forbiddenFlashCeilingY)

        // 5. Window width & height resizes (reflowing the expanded 15 KB + 14 KB coordinator replies).
        recorder.beginPhase("window-resize")
        for size in [
            NSSize(width: 480, height: 620),
            NSSize(width: 310, height: 620),
            NSSize(width: 380, height: 500),
            NSSize(width: 380, height: 620),
        ] {
            window.setContentSize(size)
            Self.pumpAndMonitor(host: host, recorder: recorder, turns: 10)
        }
        recorder.assertPinnedThroughout(
            phase: "window-resize",
            forbiddenCeilingY: forbiddenFlashCeilingY,
            maxTransientGap: 200
        )

        // 6. Switching away from the panel and back (surface visibility behind Agents + collapse/expand remount).
        recorder.beginPhase("panel-switch-and-remount")
        panelHost.isVisible = false
        fixture.model.notePanelSurfaceVisible(false)
        Self.pumpAndMonitor(host: host, recorder: recorder, turns: 5)
        panelHost.isVisible = true
        fixture.model.notePanelSurfaceVisible(true)
        Self.pumpAndMonitor(host: host, recorder: recorder, turns: 8)

        panelHost.isCollapsed = true
        Self.pumpAndMonitor(host: host, recorder: recorder, turns: 5)
        panelHost.isCollapsed = false
        Self.pumpAndMonitor(host: host, recorder: recorder, turns: 14)
        recorder.assertPinnedThroughout(
            phase: "panel-switch-and-remount",
            forbiddenCeilingY: forbiddenFlashCeilingY,
            maxTransientGap: 120
        )
    }

    func testScrolledUpReaderPositionDoesNotMoveOrFlashAcrossEventsResizeRemountAndLazyWalk() throws {
        let fixture = Self.makeRichTranscriptModel()
        let panelHost = CollapsiblePanelHostState()
        let probe = CoordinatorChatRenderProbe()
        let host = NSHostingView(
            rootView: CollapsiblePanelHost(model: fixture.model, state: panelHost, probe: probe)
        )
        host.sizingOptions = []
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 380, height: 620),
            styleMask: [.titled, .resizable],
            backing: .buffered,
            defer: false
        )
        window.contentView = host
        window.appearance = NSAppearance(named: .aqua)
        defer {
            window.contentView = nil
            window.orderOut(nil)
        }

        let recorder = TranscriptPositionRecorder(host: host, probe: probe)
        defer { recorder.detach() }

        recorder.beginPhase("mount")
        Self.pumpAndMonitor(host: host, recorder: recorder, turns: 16)

        let scroll = try XCTUnwrap(recorder.currentScroll)
        let earlierLargeReplyFrame = try XCTUnwrap(
            probe.rowFrames["gen:gen-live:live-coord-15k"] ?? probe.rowFrames["gen-live:live-coord-15k"]
        )
        let forbiddenFlashCeilingY = earlierLargeReplyFrame.maxY - 120

        // Perform a very small upward scroll from the bottom (28 pt total across two gesture steps),
        // matching the smallest upward scroll gesture that unpins the reader near the bottom.
        let smallScrollStartY = scroll.documentVisibleRect.minY
        recorder.beginPhase("small-upward-scroll")
        NotificationCenter.default.post(name: NSScrollView.willStartLiveScrollNotification, object: scroll)
        for delta in [CGFloat(10), CGFloat(18)] {
            let nextY = max(0, scroll.contentView.bounds.origin.y - delta)
            scroll.contentView.scroll(to: NSPoint(x: 0, y: nextY))
            scroll.reflectScrolledClipView(scroll.contentView)
            NotificationCenter.default.post(name: NSScrollView.didLiveScrollNotification, object: scroll)
            Self.pumpAndMonitor(host: host, recorder: recorder, turns: 2)
        }
        NotificationCenter.default.post(name: NSScrollView.didEndLiveScrollNotification, object: scroll)
        Self.pumpAndMonitor(host: host, recorder: recorder, turns: 8)

        for sample in recorder.samples(for: "small-upward-scroll") {
            XCTAssertGreaterThanOrEqual(sample.minY, smallScrollStartY - 29, "Small upward scroll jumped: \(sample)")
            XCTAssertLessThanOrEqual(sample.minY, smallScrollStartY + 1, "Small upward scroll reversed: \(sample)")
        }
        XCTAssertFalse(fixture.model.followState.isFollowing, "Small upward scroll must unpin tail-follow")
        let anchorMinY = scroll.documentVisibleRect.minY
        XCTAssertGreaterThan(anchorMinY, forbiddenFlashCeilingY + 1_500)

        // Identify the topmost visible leaf transcript row and its offset inside the viewport.
        let viewportHeight = scroll.contentView.bounds.height
        let anchoredRow = try XCTUnwrap(
            probe.nativeRows.frames(in: try XCTUnwrap(scroll.documentView))
                .filter { key, frame in
                    key != "coordinator-chat-bottom"
                        && !key.hasPrefix("lazy-")
                        && frame.height > 0
                        && frame.maxY > anchorMinY + 2
                        && frame.minY < anchorMinY + viewportHeight - 1
                }
                .min { $0.value.minY < $1.value.minY },
            "Expected a visible leaf anchor row after small upward scroll"
        )
        let anchoredRowViewportY = anchoredRow.value.minY - anchorMinY

        // Streaming reply, arriving 16 KB message, .fetch refresh, and thread badge updates below the viewport
        // must not move the reader's place at all.
        recorder.beginPhase("unpinned-live-events")
        var seq = fixture.nextSeq
        for chunk in 1...6 {
            seq += 1
            let chunkText = "Streamed line \(chunk) arriving below the unpinned reader.\n\n"
            fixture.model.apply(CoordinatorChatTopicEvent(
                generation: "gen-live",
                update: .delta(CoordinatorChatMessageDelta(
                    itemId: "unpinned-stream",
                    seq: seq,
                    offset: (chunk - 1) * chunkText.utf8.count,
                    text: chunkText
                ))
            ))
            Self.pumpAndMonitor(host: host, recorder: recorder, turns: 3)
        }
        seq += 1
        let finishedStream = Self.makeMessage(
            id: "unpinned-stream",
            seq: seq,
            role: .coordinator,
            text: String(repeating: "Streamed line arriving below the unpinned reader.\n\n", count: 6)
        )
        fixture.liveItems.append(finishedStream)
        fixture.model.apply(CoordinatorChatTopicEvent(generation: "gen-live", update: .item(finishedStream)))

        seq += 1
        let belowHandoff = Self.makeMessage(
            id: "unpinned-handoff-16k",
            seq: seq,
            role: .engine,
            text: Self.makeHandoffText(targetBytes: 16 * 1024, tag: "below-reader")
        )
        fixture.liveItems.append(belowHandoff)
        fixture.model.apply(CoordinatorChatTopicEvent(generation: "gen-live", update: .item(belowHandoff)))
        Self.pumpAndMonitor(host: host, recorder: recorder, turns: 8)

        fixture.model.apply(
            .fetch(CoordinatorChatFetchOutcome(
                generation: "gen-live",
                items: fixture.liveItems,
                lastSeq: seq,
                state: Self.makeBackendState(generation: "gen-live", lastSeq: seq),
                inProgress: nil
            )),
            requestId: nil
        )
        fixture.model.apply(CoordinatorChatTopicEvent(
            generation: "gen-live",
            update: .threads(
                upserted: [
                    CoordinatorThreadSummary(
                        id: "th-1",
                        primaryProductId: "prod-1",
                        title: "Active thread",
                        statusLine: "Summary",
                        status: .active
                    )
                ],
                removedIds: [],
                itemThreads: [
                    CoordinatorChatItemThreadTags(itemUid: "gen:gen-live:unpinned-stream", threadIds: ["th-1"])
                ],
                threadsEnabled: true
            )
        ))
        Self.pumpAndMonitor(host: host, recorder: recorder, turns: 10)

        let samplesDuringLiveEvents = recorder.samples(for: "unpinned-live-events")
        XCTAssertFalse(samplesDuringLiveEvents.isEmpty)
        for sample in samplesDuringLiveEvents {
            XCTAssertEqual(
                sample.minY,
                anchorMinY,
                accuracy: 2.0,
                "Unpinned reader position moved during below-viewport live events: sample=\(sample)"
            )
        }

        // Width resizes (380 -> 480 -> 310 -> 380) reflow the expanded 15 KB coordinator reply above;
        // the reader's anchored row must stay in view rather than stranding thousands of points higher inside the giant reply.
        recorder.anchorFrame = { probe.nativeRowFrame(anchoredRow.key, in: $0) }
        recorder.beginPhase("unpinned-width-resize")
        for width in [CGFloat(480), 310, 380] {
            window.setContentSize(NSSize(width: width, height: 620))
            Self.pumpAndMonitor(host: host, recorder: recorder, turns: 12)
            let currentScroll = try XCTUnwrap(recorder.currentScroll)
            let currentDocument = try XCTUnwrap(currentScroll.documentView)
            let currentRowFrame = try XCTUnwrap(
                probe.nativeRowFrame(anchoredRow.key, in: currentDocument),
                "Anchor must remain realized at width \(width)"
            )
            XCTAssertEqual(
                currentRowFrame.minY - currentScroll.documentVisibleRect.minY,
                anchoredRowViewportY, accuracy: 48,
                "Anchored row drifted out of place at width \(width)"
            )
        }
        let restoredAnchoredFrame = try XCTUnwrap(
            probe.nativeRowFrame(anchoredRow.key, in: try XCTUnwrap(scroll.documentView)),
            "Anchored row \(anchoredRow.key) must remain realized in view after returning to original width"
        )
        XCTAssertEqual(
            restoredAnchoredFrame.minY - scroll.documentVisibleRect.minY,
            anchoredRowViewportY,
            accuracy: 16
        )
        for sample in recorder.samples(for: "unpinned-width-resize") where sample.docHeight > 1_000 {
            XCTAssertGreaterThan(sample.minY, forbiddenFlashCeilingY, "Raw viewport flashed into an earlier message: \(sample)")
        }
        recorder.assertAnchorThroughout(phase: "unpinned-width-resize", expected: anchoredRowViewportY)

        // Panel collapse/expand remount while unpinned must preserve both unpinned state and reading position,
        // without flashing minY = 0 or re-pinning to the bottom.
        recorder.beginPhase("unpinned-panel-remount")
        panelHost.isCollapsed = true
        Self.pumpAndMonitor(host: host, recorder: recorder, turns: 5)
        panelHost.isCollapsed = false
        Self.pumpAndMonitor(host: host, recorder: recorder, turns: 16)

        XCTAssertFalse(fixture.model.followState.isFollowing, "Panel remount must preserve unpinned reading state")
        let remountedScroll = try XCTUnwrap(recorder.currentScroll)
        let remountedAnchoredFrame = try XCTUnwrap(
            probe.nativeRowFrame(anchoredRow.key, in: try XCTUnwrap(remountedScroll.documentView)),
            "Panel remount must re-realize the reader's anchored row \(anchoredRow.key)"
        )
        XCTAssertEqual(
            remountedAnchoredFrame.minY - remountedScroll.documentVisibleRect.minY,
            anchoredRowViewportY,
            accuracy: 24,
            "Panel remount must restore the unpinned reader's anchored row position"
        )
        for sample in recorder.samples(for: "unpinned-panel-remount") where sample.docHeight > 1_000 {
            XCTAssertGreaterThan(sample.minY, forbiddenFlashCeilingY, "Raw viewport flashed into an earlier message: \(sample)")
        }
        recorder.assertAnchorThroughout(phase: "unpinned-panel-remount", expected: anchoredRowViewportY)

        // Scroll 840 pt up into mid-transcript (well clear of tail maxOffset clamping) and verify
        // panel collapse/expand remount restores the exact anchored row viewport offset without flashing.
        NotificationCenter.default.post(name: NSScrollView.willStartLiveScrollNotification, object: remountedScroll)
        for _ in 0..<6 {
            let nextY = max(0, remountedScroll.contentView.bounds.origin.y - 140)
            remountedScroll.contentView.scroll(to: NSPoint(x: 0, y: nextY))
            remountedScroll.reflectScrolledClipView(remountedScroll.contentView)
            NotificationCenter.default.post(name: NSScrollView.didLiveScrollNotification, object: remountedScroll)
            Self.pumpAndMonitor(host: host, recorder: recorder, turns: 2)
        }
        NotificationCenter.default.post(name: NSScrollView.didEndLiveScrollNotification, object: remountedScroll)
        Self.pumpAndMonitor(host: host, recorder: recorder, turns: 6)

        let midMinY = remountedScroll.documentVisibleRect.minY
        let midViewportH = remountedScroll.contentView.bounds.height
        let midAnchoredRow = try XCTUnwrap(
            probe.nativeRows.frames(in: try XCTUnwrap(remountedScroll.documentView))
                .filter { key, frame in
                    key != "coordinator-chat-bottom"
                        && !key.hasPrefix("lazy-")
                        && frame.height > 0
                        && frame.maxY > midMinY + 2
                        && frame.minY < midMinY + midViewportH - 1
                }
                .min { $0.value.minY < $1.value.minY },
            "Expected a visible mid-transcript leaf anchor row"
        )
        let midAnchoredViewportY = midAnchoredRow.value.minY - midMinY

        recorder.anchorFrame = { probe.nativeRowFrame(midAnchoredRow.key, in: $0) }
        recorder.beginPhase("unpinned-mid-transcript-remount")
        panelHost.isCollapsed = true
        Self.pumpAndMonitor(host: host, recorder: recorder, turns: 5)
        panelHost.isCollapsed = false
        Self.pumpAndMonitor(host: host, recorder: recorder, turns: 16)

        XCTAssertFalse(fixture.model.followState.isFollowing, "Mid-transcript panel remount must preserve unpinned state")
        let midRemountedScroll = try XCTUnwrap(recorder.currentScroll)
        let midRemountedFrame = try XCTUnwrap(
            probe.nativeRowFrame(midAnchoredRow.key, in: try XCTUnwrap(midRemountedScroll.documentView)),
            "Mid-transcript panel remount must re-realize anchored row \(midAnchoredRow.key)"
        )
        XCTAssertEqual(
            midRemountedFrame.minY - midRemountedScroll.documentVisibleRect.minY,
            midAnchoredViewportY,
            accuracy: 24,
            "Mid-transcript panel remount must restore the anchored row's viewport offset"
        )
        for sample in recorder.samples(for: "unpinned-mid-transcript-remount") where sample.docHeight > 1_000 {
            XCTAssertGreaterThan(sample.minY, forbiddenFlashCeilingY, "Raw viewport flashed into an earlier message: \(sample)")
        }
        recorder.assertAnchorThroughout(phase: "unpinned-mid-transcript-remount", expected: midAnchoredViewportY)

        // Continue walking upward across the ~3.9 KB wrapped-prose coordinator reply and lazy rows:
        // no single scroll step may suffer a multi-screen LazyVStack height jump (was 1,999 pt before fix).
        recorder.beginPhase("upward-walk-across-wrapped-reply")
        var previousStepHeight = midRemountedScroll.documentView?.frame.height
        var maxSingleStepHeightDelta: CGFloat = 0
        NotificationCenter.default.post(name: NSScrollView.willStartLiveScrollNotification, object: midRemountedScroll)
        for _ in 0..<20 {
            let nextY = max(0, midRemountedScroll.contentView.bounds.origin.y - 140)
            midRemountedScroll.contentView.scroll(to: NSPoint(x: 0, y: nextY))
            midRemountedScroll.reflectScrolledClipView(midRemountedScroll.contentView)
            NotificationCenter.default.post(name: NSScrollView.didLiveScrollNotification, object: midRemountedScroll)
            Self.pumpAndMonitor(host: host, recorder: recorder, turns: 2)
            if let docH = midRemountedScroll.documentView?.frame.height {
                if let prev = previousStepHeight {
                    maxSingleStepHeightDelta = max(maxSingleStepHeightDelta, abs(docH - prev))
                }
                previousStepHeight = docH
            }
        }
        NotificationCenter.default.post(name: NSScrollView.didEndLiveScrollNotification, object: midRemountedScroll)
        Self.pumpAndMonitor(host: host, recorder: recorder, turns: 6)

        XCTAssertLessThan(
            maxSingleStepHeightDelta,
            500,
            "Single scroll step jumped document height by \(maxSingleStepHeightDelta) pt while crossing wrapped 3.9 KB reply"
        )
    }

    func testDiscreteWheelAfterResizeIsNotRevertedByStreamedReply() throws {
        let fixture = Self.makeRichTranscriptModel()
        let probe = CoordinatorChatRenderProbe()
        let host = NSHostingView(rootView: HostedCoordinatorChatPanel(model: fixture.model)
            .environment(\.coordinatorChatRenderProbe, probe))
        host.sizingOptions = []
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 380, height: 620),
            styleMask: [.titled, .resizable], backing: .buffered, defer: false)
        window.contentView = host
        defer { window.contentView = nil; window.orderOut(nil) }
        let recorder = TranscriptPositionRecorder(host: host, probe: probe)
        defer { recorder.detach() }
        Self.pumpAndMonitor(host: host, recorder: recorder, turns: 16)
        let scroll = try XCTUnwrap(recorder.currentScroll)
        fixture.model.followState.pauseFollowing()
        scroll.contentView.scroll(to: NSPoint(x: 0, y: scroll.documentVisibleRect.minY - 840))
        scroll.reflectScrolledClipView(scroll.contentView)
        Self.pumpAndMonitor(host: host, recorder: recorder, turns: 6)
        window.setContentSize(NSSize(width: 480, height: 620))
        Self.pumpAndMonitor(host: host, recorder: recorder, turns: 12)

        // Deliberately omit the AppKit live-scroll bracket and SwiftUI phase changes.
        scroll.contentView.scroll(to: NSPoint(x: 0, y: scroll.documentVisibleRect.minY - 65))
        scroll.reflectScrolledClipView(scroll.contentView)
        let wheelY = scroll.documentVisibleRect.minY
        let document = try XCTUnwrap(scroll.documentView)
        let wheelAnchor = try XCTUnwrap(probe.nativeRows.frames(in: document)
            .filter { $0.value.maxY > wheelY + 2 && $0.value.minY < wheelY + scroll.contentView.bounds.height - 1 }
            .min { $0.value.minY < $1.value.minY })
        let wheelViewportOffset = wheelAnchor.value.minY - wheelY
        recorder.anchorFrame = { probe.nativeRowFrame(wheelAnchor.key, in: $0) }
        recorder.beginPhase("discrete-wheel-then-stream")
        var offset = 0
        for chunk in 1...6 {
            let text = "Reply paragraph \(chunk) below the reader.\n\n"
            fixture.model.apply(CoordinatorChatTopicEvent(generation: "gen-live",
                update: .delta(CoordinatorChatMessageDelta(itemId: "wheel-stream",
                    seq: fixture.nextSeq + UInt64(chunk), offset: offset, text: text))))
            offset += text.utf8.count
            Self.pumpAndMonitor(host: host, recorder: recorder, turns: 3)
        }
        let samples = recorder.samples(for: "discrete-wheel-then-stream")
        XCTAssertFalse(samples.isEmpty)
        for sample in samples {
            let viewportOffset = try XCTUnwrap(sample.anchorViewportY, "The reader's row must remain realized")
            // Lazy estimates may translate document coordinates; the visible
            // reading point must stay fixed even when that requires compensation.
            XCTAssertEqual(viewportOffset, wheelViewportOffset, accuracy: 2, "Stream reverted a discrete wheel step: \(sample)")
            if abs(viewportOffset + sample.minY - wheelAnchor.value.minY) < 0.5 {
                XCTAssertEqual(sample.minY, wheelY, accuracy: 2)
            }
        }
    }

    // MARK: - Fixture & Continuous Recorder

    private final class RichTranscriptFixture {
        let model: CoordinatorChatModel
        var liveItems: [CoordinatorChatItem]
        var nextSeq: UInt64

        init(model: CoordinatorChatModel, liveItems: [CoordinatorChatItem], nextSeq: UInt64) {
            self.model = model
            self.liveItems = liveItems
            self.nextSeq = nextSeq
        }
    }

    private final class CollapsiblePanelHostState: ObservableObject {
        @Published var isCollapsed = false
        @Published var isVisible = true
    }

    private struct CollapsiblePanelHost: View {
        let model: CoordinatorChatModel
        @ObservedObject var state: CollapsiblePanelHostState
        let probe: CoordinatorChatRenderProbe

        var body: some View {
            if !state.isCollapsed {
                HostedCoordinatorChatPanel(model: model)
                    .environment(\.coordinatorChatRenderProbe, probe)
                    .opacity(state.isVisible ? 1 : 0)
            } else {
                Color.clear
            }
        }
    }

    struct ScrollSample: CustomStringConvertible {
        let phase: String
        let source: String
        let minY: CGFloat
        let maxY: CGFloat
        let docHeight: CGFloat
        let maxOffset: CGFloat
        let anchorViewportY: CGFloat?
        var bottomGap: CGFloat { maxOffset - minY }

        var description: String {
            "[\(phase):\(source) minY=\(Int(minY)) docH=\(Int(docHeight)) maxOff=\(Int(maxOffset)) gap=\(Int(bottomGap))]"
        }
    }

    @MainActor
    private final class TranscriptPositionRecorder {
        private weak var host: NSView?
        private(set) weak var currentScroll: NSScrollView?
        private weak var currentDocument: NSView?
        private var observers: [NSObjectProtocol] = []
        var anchorFrame: ((NSView) -> CGRect?)?
        private var activePhase = "init"
        private(set) var allSamples: [ScrollSample] = []

        init(host: NSView, probe: CoordinatorChatRenderProbe) {
            self.host = host
            probe.willDraw = { [weak self] in
                self?.rebindIfNeeded()
                self?.record(source: "will-draw")
            }
            rebindIfNeeded()
        }

        func beginPhase(_ phase: String) {
            activePhase = phase
            rebindIfNeeded()
            record(source: "phase-start")
        }

        func samples(for phase: String) -> [ScrollSample] {
            allSamples.filter { $0.phase == phase }
        }

        func rebindIfNeeded() {
            guard let host else { return }
            let resolved = Self.findTranscriptScroll(in: host)
            guard resolved !== currentScroll || resolved?.documentView !== currentDocument else { return }
            detach()
            currentScroll = resolved
            currentDocument = resolved?.documentView
            guard let scroll = resolved, let document = resolved?.documentView else { return }

            scroll.contentView.postsBoundsChangedNotifications = true
            document.postsFrameChangedNotifications = true

            observers.append(NotificationCenter.default.addObserver(
                forName: NSView.boundsDidChangeNotification,
                object: scroll.contentView,
                queue: .main
            ) { [weak self] _ in
                MainActor.assumeIsolated {
                    self?.record(source: "clip-bounds")
                }
            })
            observers.append(NotificationCenter.default.addObserver(
                forName: NSView.frameDidChangeNotification,
                object: document,
                queue: .main
            ) { [weak self] _ in
                MainActor.assumeIsolated {
                    self?.record(source: "doc-frame")
                }
            })
            record(source: "attach")
        }

        func record(source: String) {
            guard let scroll = currentScroll, scroll.window != nil, let document = currentDocument else { return }
            let viewportH = scroll.contentView.bounds.height
            let docH = document.frame.height
            guard viewportH > 0, docH > 0 else { return }
            let minY = scroll.contentView.bounds.origin.y
            let maxOff = max(0, docH + scroll.contentInsets.bottom - viewportH)
            allSamples.append(ScrollSample(
                phase: activePhase,
                source: source,
                minY: minY,
                maxY: minY + viewportH,
                docHeight: docH,
                maxOffset: maxOff,
                anchorViewportY: anchorFrame?(document).map { $0.minY - minY }
            ))
        }

        func assertAnchorThroughout(phase: String, expected: CGFloat, file: StaticString = #filePath, line: UInt = #line) {
            // Clip/document notifications can precede SwiftUI's row measurements
            // within one synchronous layout pass. Check every frame about to be
            // drawn, rather than pairing new bounds with an old row rectangle.
            let phaseSamples = samples(for: phase).filter {
                ($0.source == "will-draw" || $0.source == "did-draw") && $0.docHeight > 1_000
            }
            XCTAssertFalse(phaseSamples.isEmpty, "Expected presentation samples during \(phase)", file: file, line: line)
            for sample in phaseSamples {
                guard let offset = sample.anchorViewportY else {
                    XCTFail("Anchor row missing during \(phase): \(sample)", file: file, line: line)
                    continue
                }
                XCTAssertEqual(offset, expected, accuracy: 48,
                    "Visible anchor moved during \(phase): \(sample)", file: file, line: line)
            }
        }

        func assertPinnedThroughout(
            phase: String,
            forbiddenCeilingY: CGFloat,
            maxTransientGap: CGFloat = 260,
            file: StaticString = #filePath,
            line: UInt = #line
        ) {
            let phaseSamples = samples(for: phase).filter { $0.docHeight > 1_000 }
            XCTAssertFalse(phaseSamples.isEmpty, "Expected recorded scroll samples in phase \(phase)", file: file, line: line)
            for sample in phaseSamples {
                XCTAssertGreaterThan(
                    sample.minY,
                    forbiddenCeilingY,
                    "Viewport flashed back to earlier massive message during \(phase): \(sample)",
                    file: file,
                    line: line
                )
                XCTAssertLessThanOrEqual(
                    sample.bottomGap,
                    maxTransientGap,
                    "Pinned viewport lagged behind bottom during \(phase): \(sample)",
                    file: file,
                    line: line
                )
            }
            if let final = phaseSamples.last {
                XCTAssertLessThanOrEqual(
                    abs(final.bottomGap),
                    4.0,
                    "Pinned viewport did not rest at bottom at end of \(phase): \(final)",
                    file: file,
                    line: line
                )
            }
        }

        func detach() {
            observers.forEach(NotificationCenter.default.removeObserver)
            observers.removeAll()
            currentScroll = nil
            currentDocument = nil
        }

        private static func findTranscriptScroll(in root: NSView) -> NSScrollView? {
            func hasTranscriptMarker(_ view: NSView) -> Bool {
                if view is CoordinatorChatScrollLayoutCapture.Marker { return true }
                for child in view.subviews where hasTranscriptMarker(child) {
                    return true
                }
                return false
            }
            func collect(_ view: NSView) -> [NSScrollView] {
                var out: [NSScrollView] = []
                if let sv = view as? NSScrollView { out.append(sv) }
                for child in view.subviews { out += collect(child) }
                return out
            }
            let candidates = collect(root)
            if let marked = candidates.first(where: { sv in
                guard let doc = sv.documentView else { return false }
                return hasTranscriptMarker(doc)
            }) {
                return marked
            }
            return candidates.max {
                ($0.documentView?.frame.height ?? 0) < ($1.documentView?.frame.height ?? 0)
            }
        }
    }

    private static func markNeedsDisplay(_ view: NSView) {
        view.needsDisplay = true
        view.subviews.forEach(markNeedsDisplay)
    }

    private static func pumpAndMonitor(
        host: NSView,
        recorder: TranscriptPositionRecorder,
        turns: Int
    ) {
        for _ in 0..<turns {
            host.layoutSubtreeIfNeeded()
            recorder.rebindIfNeeded()
            recorder.record(source: "tick")
            markNeedsDisplay(host)
            host.displayIfNeeded()
            recorder.record(source: "did-draw")
            RunLoop.current.run(until: Date().addingTimeInterval(0.015))
            recorder.rebindIfNeeded()
            recorder.record(source: "post-runloop")
            markNeedsDisplay(host)
            host.displayIfNeeded()
            recorder.record(source: "did-draw")
        }
    }

    private static func makeRichTranscriptModel() -> RichTranscriptFixture {
        // Earlier archived session with 64 KB brief, 4 KB handoff update, and an expanded 12 KB reply.
        let historyItems: [CoordinatorChatHistoricalItem] = [
            CoordinatorChatHistoricalItem(
                itemUid: "sess-prev:hist-brief-64k",
                sessionId: "sess-prev",
                turnUid: "sess-prev:t1",
                compactionBefore: false,
                createdAtMs: 1_000,
                item: makeMessage(
                    id: "hist-brief-64k",
                    seq: 1,
                    role: .engine,
                    text: makeBriefText(targetBytes: 64 * 1024, tag: "hist-64k")
                ),
                itemSeq: 1
            ),
            CoordinatorChatHistoricalItem(
                itemUid: "sess-prev:hist-handoff-4k",
                sessionId: "sess-prev",
                turnUid: "sess-prev:t2",
                compactionBefore: false,
                createdAtMs: 2_000,
                item: makeMessage(
                    id: "hist-handoff-4k",
                    seq: 2,
                    role: .engine,
                    text: makeHandoffText(targetBytes: 4 * 1024, tag: "hist-4k")
                ),
                itemSeq: 2
            ),
            CoordinatorChatHistoricalItem(
                itemUid: "sess-prev:hist-coord-12k",
                sessionId: "sess-prev",
                turnUid: "sess-prev:t3",
                compactionBefore: false,
                createdAtMs: 3_000,
                item: makeMessage(
                    id: "hist-coord-12k",
                    seq: 3,
                    role: .coordinator,
                    text: makeExpandedCoordinatorReply(targetBytes: 12 * 1024, tag: "hist-coord")
                ),
                itemSeq: 3
            ),
        ]
        let divider = CoordinatorChatSessionDivider(
            sessionId: "sess-prev",
            driver: "claude",
            sourceKind: "interactive",
            startedAtMs: 1_000,
            endedAtMs: 4_000,
            generationId: "gen-prev",
            startReason: "context_rotation"
        )

        var seq: UInt64 = 0
        func nextSeq() -> UInt64 {
            seq += 1
            return seq
        }

        var liveItems: [CoordinatorChatItem] = [
            makeMessage(
                id: "live-brief-16k",
                seq: nextSeq(),
                role: .engine,
                text: makeBriefText(targetBytes: 16 * 1024, tag: "live-brief-16k")
            ),
            makeMessage(
                id: "live-coord-15k",
                seq: nextSeq(),
                role: .coordinator,
                text: makeExpandedCoordinatorReply(targetBytes: 15_200, tag: "live-coord-15k")
            ),
            makeMessage(
                id: "live-handoff-16k",
                seq: nextSeq(),
                role: .engine,
                text: makeHandoffText(targetBytes: 16 * 1024, tag: "live-handoff-16k")
            ),
            makeMessage(
                id: "live-handoff-4k",
                seq: nextSeq(),
                role: .engine,
                text: makeHandoffText(targetBytes: 4 * 1024, tag: "live-handoff-4k")
            ),
            makeMessage(
                id: "live-coord-wrapped-3k9",
                seq: nextSeq(),
                role: .coordinator,
                text: makeWrappedProseReply(paragraphs: 8)
            ),
        ]

        for turn in 1...22 {
            liveItems.append(makeMessage(
                id: "live-op-\(turn)",
                seq: nextSeq(),
                role: .operator,
                text: "Operator turn \(turn): confirm the current build and review queue status."
            ))
            liveItems.append(makeMessage(
                id: "live-reply-\(turn)",
                seq: nextSeq(),
                role: .coordinator,
                text: "Coordinator turn \(turn): verified remote cache health and active pull requests.\n\n- Queue status nominal.\n- No action required."
            ))
        }

        let model = CoordinatorChatModel(publishInterval: .zero)
        model.appSessionRegistered()
        model.loadCrossSessionFixture(
            historyItems: historyItems,
            sessionDividers: [divider],
            nextCursor: nil,
            liveGeneration: "gen-live",
            liveItems: liveItems
        )
        return RichTranscriptFixture(model: model, liveItems: liveItems, nextSeq: seq)
    }

    private static func makeBriefText(targetBytes: Int, tag: String) -> String {
        var text = "[Boss coordinator session start: automatic handoff brief from the engine]\n\n"
            + "HANDOFF PRESENT (\(tag))\n--- handoff begins ---\n## World state\n"
        var index = 1
        while text.utf8.count < targetBytes {
            text += "- Guidance entry \(index) (\(tag)): preserve deterministic test verification and clear project-level evidence.\n"
            index += 1
        }
        text += "--- handoff ends ---\n"
        return text
    }

    private static func makeHandoffText(targetBytes: Int, tag: String) -> String {
        var text = "[Boss handoff update write_id=hw_\(tag) from=main]\n"
            + "Another coordinator instance updated `coordinator.handoff`:\n--- handoff begins ---\n## Active handoff (\(tag))\n"
        var index = 1
        while text.utf8.count < targetBytes {
            text += "- Handoff item \(index) (\(tag)): maintain scroll stability and compact automatic message rows.\n"
            index += 1
        }
        text += "--- handoff ends ---\n"
        return text
    }

    /// Stays strictly below the 16 KB / 300-line coordinator collapse threshold
    /// so it renders expanded in full above the visible rows.
    private static func makeExpandedCoordinatorReply(targetBytes: Int, tag: String) -> String {
        var blocks: [String] = []
        var totalBytes = 0
        var index = 1
        while totalBytes < targetBytes && blocks.count * 4 < 260 {
            let block = "### Coordinator findings \(index) (\(tag))\n\n"
                + "Verified the scroll layout geometry, clip-view bounds synchronization, and reading anchor preservation across width reflows and panel remounts so long expanded replies never pull the viewport backward.\n\n"
            if totalBytes + block.utf8.count > CoordinatorChatLargeMessagePresentation.byteThreshold - 256 {
                break
            }
            blocks.append(block)
            totalBytes += block.utf8.count
            index += 1
        }
        let reply = blocks.joined()
        XCTAssertFalse(
            CoordinatorChatLargeMessagePresentation(text: reply, role: .coordinator).isCollapsible,
            "Long coordinator reply fixture must remain below the 16 KB / 300-line threshold so it stays expanded"
        )
        return reply
    }

    /// ~3.9 KB reply with only 16 raw newlines whose long prose paragraphs wrap
    /// across dozens of visual lines in a narrow coordinator chat column.
    private static func makeWrappedProseReply(paragraphs: Int) -> String {
        (1...paragraphs).map { idx in
            "Paragraph \(idx): When prose paragraphs contain several long sentences without hard line breaks, narrow chat widths wrap each paragraph across ten or more visual lines even though the raw newline count remains well below forty lines and total UTF-8 size stays just under four kilobytes, which previously allowed lazy estimation swings when scrolling upward."
        }.joined(separator: "\n\n")
    }

    private static func makeMessage(
        id: String,
        seq: UInt64,
        role: CoordinatorChatMessageRole,
        text: String
    ) -> CoordinatorChatItem {
        CoordinatorChatItem(
            id: id,
            seq: seq,
            updatedSeq: seq,
            tsMs: 1_700_000_000_000 + seq * 1_000,
            kind: .message(CoordinatorChatMessageItem(
                role: role,
                text: text,
                clientMessageId: nil,
                messageId: nil,
                sender: nil
            ))
        )
    }

    private static func makeBackendState(generation: String, lastSeq: UInt64) -> CoordinatorChatConnectionState {
        CoordinatorChatConnectionState(
            authState: .authenticated,
            cancelRequested: false,
            lastSeq: lastSeq,
            phase: .idle,
            supportsAsyncTasks: true,
            supportsBackgroundSubagents: true,
            agentName: "Claude",
            agentVersion: nil,
            mode: nil,
            model: nil,
            sessionId: "gen:\(generation)",
            usage: nil
        )
    }
}
