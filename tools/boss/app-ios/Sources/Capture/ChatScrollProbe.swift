#if targetEnvironment(simulator)
import BossClientProtocol
import Foundation
import UIKit

/// Opt-in, network-free Simulator exercise of the real chat scroll view.
/// Run with --capture-scene chat-scroll-stress --capture-scroll-probe.
@MainActor
enum ChatScrollProbe {
    static var deliver: (@MainActor () async -> Bool)?

    static func run() async {
        try? await Task.sleep(for: .seconds(3))
        let windows = UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }.flatMap(\.windows)
        guard let scroll = windows.flatMap({ descendants($0) }).compactMap({ $0 as? UIScrollView })
            .max(by: { $0.contentSize.height < $1.contentSize.height }) else { return }
        var selectionLength = 0
        var sourceLength = 0
        if let textView = scroll as? UITextView {
            sourceLength = textView.text.utf16.count
            textView.selectedRange = NSRange(location: 0, length: sourceLength)
            selectionLength = textView.selectedRange.length
            textView.selectedRange = NSRange(location: 0, length: 0)
        }
        var samples: [[String: Double]] = []
        for destination in [CGFloat.zero, max(0, scroll.contentSize.height - scroll.bounds.height)] {
            let direction: CGFloat = destination < scroll.contentOffset.y ? -1 : 1
            var steps = 0
            while abs(scroll.contentOffset.y - destination) > 1, steps < 4000 {
                let requested = direction < 0
                    ? max(destination, scroll.contentOffset.y - 400)
                    : min(destination, scroll.contentOffset.y + 400)
                let start = ContinuousClock.now
                scroll.setContentOffset(CGPoint(x: 0, y: requested), animated: false)
                try? await Task.sleep(for: .milliseconds(16))
                let elapsed = start.duration(to: .now).components
                samples.append([
                    "requested": requested, "actual": scroll.contentOffset.y,
                    "height": scroll.contentSize.height,
                    "milliseconds": Double(elapsed.seconds) * 1000 + Double(elapsed.attoseconds) / 1e15,
                ])
                steps += 1
            }
        }
        // Read in the middle, then deliver a real stream frame at the tail.
        scroll.setContentOffset(CGPoint(x: 0, y: scroll.contentSize.height / 2), animated: false)
        try? await Task.sleep(for: .milliseconds(300))
        let before = scroll.contentOffset.y
        let beforeHeight = scroll.contentSize.height
        var accepted = false
        if let deliver { accepted = await deliver() }
        try? await Task.sleep(for: .seconds(1))
        let report: [String: Any] = [
            "samples": samples, "arrivalBefore": before, "arrivalAfter": scroll.contentOffset.y,
            "sourceLength": sourceLength, "selectionLength": selectionLength,
            "arrivalHeightBefore": beforeHeight, "arrivalHeightAfter": scroll.contentSize.height,
            "appendAccepted": accepted,
        ]
        if let data = try? JSONSerialization.data(withJSONObject: report, options: [.prettyPrinted, .sortedKeys]) {
            try? data.write(to: URL.documentsDirectory.appending(path: "chat-scroll-probe.json"))
        }
        if let textView = scroll as? UITextView, sourceLength > 0 {
            textView.scrollRangeToVisible(NSRange(location: sourceLength - 1, length: 1))
        }
    }

    private static func descendants(_ view: UIView) -> [UIView] {
        [view] + view.subviews.flatMap(descendants)
    }
}
#endif
