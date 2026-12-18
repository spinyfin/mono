import SwiftUI

/// The real Token Usage window over rows replies read from a fixture file,
/// answered the way an engine would answer them: the window sends its own
/// requests, and each one gets the matching reply.
///
/// The fixture (`fixture` in a plan, `--fixture` otherwise) is JSON:
/// `{"report": <rows reply>, "pages": [<rows reply with "page" set>, …]}`,
/// both in the engine's wire shape. `report` answers the overview request and
/// may be a full or a paged reply; `pages` answer the reads of rows that the
/// window makes as they come on screen.
@MainActor
enum TokenUsageComponentScene {
    static let defaultSize = CGSize(width: 1500, height: 760)

    static let scene = ComponentCaptureScene(
        name: "token-usage",
        summary: "Token Usage window over rows replies from a fixture file",
        defaultSize: defaultSize,
        states: ["collapsed", "expanded"],
        makeView: { context in
            let fixture = try Fixture.load(path: context.fixtureFile)
            return AnyView(makeView(fixture: fixture, expanded: context.state == "expanded"))
        }
    )

    struct Fixture {
        var report: TokenUsageRowsReport
        var pages: [TokenUsageRowsReport]

        static func load(path: String?) throws -> Fixture {
            guard let path else { throw FixtureError.missing }
            let data = try Data(contentsOf: URL(fileURLWithPath: path))
            guard let object = try JSONSerialization.jsonObject(with: data) as? [String: Any],
                  let report = object["report"].flatMap(TokenUsageRowsReport.parse)
            else { throw FixtureError.unreadable(path) }
            let pages = (object["pages"] as? [Any] ?? []).compactMap(TokenUsageRowsReport.parse)
            return Fixture(report: report, pages: pages)
        }

        /// The reply to one rows request as sent on the wire.
        func reply(to payload: [String: Any]) -> TokenUsageRowsReport? {
            let page = payload["page"] as? [String: Any]
            guard let node = page?["node"] as? [String: Any] else { return report }
            return pages.first { reply in
                reply.page.map { NSDictionary(dictionary: $0.node.wireValue).isEqual(to: node) } ?? false
            }
        }
    }

    enum FixtureError: Error, CustomStringConvertible {
        case missing
        case unreadable(String)

        var description: String {
            switch self {
            case .missing: return "the token-usage scene needs a fixture file"
            case .unreadable(let path): return "\(path) holds no readable rows reply"
            }
        }
    }

    private static func makeView(fixture: Fixture, expanded: Bool) -> some View {
        let model = ComponentCaptureContext.makeDisconnectedModel()
        model.isConnected = true
        model.engine.simulateConnectedForTesting = true
        model.engine.outboundRecorder = { [weak model] payload in
            guard payload["type"] as? String == "get_token_usage_rows",
                  let reply = fixture.reply(to: payload)
            else { return }
            let isPage = reply.page != nil
            DispatchQueue.main.async {
                guard let model else { return }
                // The id is recorded only once the send has returned.
                let requestId = isPage
                    ? model.tokenUsage.paging.pendingRequestId(for: reply.page?.node)
                    : model.tokenUsage.pendingRequestId
                model.receiveTokenUsageRows(reply, requestId: requestId)
                guard expanded, isPage else { return }
                // Fetched rows arrive collapsed; open them once laid out.
                DispatchQueue.main.asyncAfter(deadline: .now() + 0.5) {
                    for window in NSApp.windows {
                        TokenUsageCapture.expandOutlines(in: window.contentView)
                    }
                }
            }
        }
        return TokenUsageWindow(chatModel: model, captureScene: expanded ? .tree : nil)
    }
}
