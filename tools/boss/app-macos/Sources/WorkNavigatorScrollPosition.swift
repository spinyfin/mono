import SwiftUI

/// Trailing wait before writing the navigator scroll anchor into published
/// model state. The app uses the continuous clock; tests replace `sleep` so
/// persist cannot fire just because laying out one scroll step took longer
/// than this delay.
struct NavigatorScrollSettler: Sendable {
    static let settleDelay: Duration = .milliseconds(300)
    var delay: Duration
    var sleep: @MainActor @Sendable (Duration) async throws -> Void

    static let automatic = NavigatorScrollSettler(
        delay: settleDelay,
        sleep: { try await Task.sleep(for: $0) }
    )
}

/// Row crossings invalidate only the scroll view. Persist the trailing anchor
/// after scrolling settles, or synchronously before this scope leaves the view.
struct WorkNavigatorScrollPosition: ViewModifier {
    let model: ChatViewModel
    let scope: String
    @State private var anchor: String?
    @Environment(\.navigatorScrollProbe) private var probe
    @Environment(\.navigatorScrollSettler) private var settler

    init(model: ChatViewModel, scope: String) {
        self.model = model
        self.scope = scope
        _anchor = State(initialValue: model.navigator.scrollByScope[scope])
    }

    func body(content: Content) -> some View {
        content
            .scrollPosition(id: $anchor, anchor: .top)
            .task(id: anchor) {
                do { try await settler.sleep(settler.delay) } catch { return }
                persist()
            }
            .onAppear { probe?.anchors[scope] = $anchor }
            .onDisappear {
                persist()
                probe?.anchors[scope] = nil
            }
    }

    private func persist() {
        guard model.navigator.scrollByScope[scope] != anchor else { return }
        model.navigator.scrollByScope[scope] = anchor
    }
}

/// Hosted tests drive the same binding SwiftUI writes on each row crossing.
@MainActor
final class NavigatorScrollProbe {
    var anchors: [String: Binding<String?>] = [:]
}

private struct NavigatorScrollProbeKey: EnvironmentKey {
    static var defaultValue: NavigatorScrollProbe? { nil }
}

private struct NavigatorScrollSettlerKey: EnvironmentKey {
    static let defaultValue = NavigatorScrollSettler.automatic
}

extension EnvironmentValues {
    var navigatorScrollProbe: NavigatorScrollProbe? {
        get { self[NavigatorScrollProbeKey.self] }
        set { self[NavigatorScrollProbeKey.self] = newValue }
    }

    var navigatorScrollSettler: NavigatorScrollSettler {
        get { self[NavigatorScrollSettlerKey.self] }
        set { self[NavigatorScrollSettlerKey.self] = newValue }
    }
}
