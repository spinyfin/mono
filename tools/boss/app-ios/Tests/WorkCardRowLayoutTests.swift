#if os(macOS)
import AppKit
import BossClientProtocol
import SwiftUI
import XCTest

@testable import BossIOS

@MainActor
final class WorkCardRowLayoutTests: XCTestCase {
    func testCrowdedDetailsWrapAtOrdinaryAndAccessibilitySizes() {
        var card = shortCard
        var activity = Boss_Client_V1_NavigatorActivity()
        activity.label = "Resolving conflicts"
        card.activities = [activity]
        card.ciStatus = "failing"
        card.mergeReadiness = "Merge: conflicts"
        card.mergeReadinessTone = "attention"
        for size in [DynamicTypeSize.large, .accessibility3] {
            XCTAssertGreaterThan(
                height(card, width: 311, size: size),
                height(card, width: 1400, size: size) + 10,
                "Crowded details should move whole chips to another line")
        }
    }

    func testShortDetailsStayOnOneLine() {
        XCTAssertEqual(
            height(shortCard, width: 311), height(shortCard, width: 1400), accuracy: 1)
    }

    func testOversizedChipWrapsWithinTheRow() {
        var card = shortCard
        var activity = Boss_Client_V1_NavigatorActivity()
        activity.label = String(repeating: "Resolving conflicts ", count: 8)
        card.activities = [activity]
        XCTAssertGreaterThan(height(card, width: 311), height(card, width: 1400) + 20)
    }

    func testTimerDigitsDoNotChangeWrapping() {
        var narrowDigits = shortCard
        var activity = Boss_Client_V1_NavigatorActivity()
        activity.label = "Revising · 11:11"
        narrowDigits.activities = [activity]
        var wideDigits = narrowDigits
        wideDigits.activities[0].label = "Revising · 58:58"
        for width in stride(from: CGFloat(180), through: 400, by: 5) {
            XCTAssertEqual(height(narrowDigits, width: width), height(wideDigits, width: width), accuracy: 0.1)
        }
    }

    private var shortCard: Boss_Client_V1_NavigatorCard {
        var card = Boss_Client_V1_NavigatorCard()
        card.title = "Task"
        card.shortID = 42
        card.prURL = "https://github.com/spinyfin/mono/pull/1234"
        card.ciStatus = "passing"
        return card
    }

    private func height(
        _ card: Boss_Client_V1_NavigatorCard, width: CGFloat, size: DynamicTypeSize = .large
    ) -> CGFloat {
        let host = NSHostingController(rootView: WorkCardRowView(card: card).dynamicTypeSize(size))
        return host.sizeThatFits(in: CGSize(width: width, height: 10000)).height
    }
}
#endif
