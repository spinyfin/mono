import SwiftUI

/// Row crossings invalidate only the scroll view. Persist the trailing anchor
/// after scrolling settles, or synchronously before this scope leaves the view.
struct WorkNavigatorScrollPosition: ViewModifier {
    let model: ChatViewModel
    let scope: String
    @State private var anchor: String?
    @Environment(\.navigatorScrollProbe) private var probe

    init(model: ChatViewModel, scope: String) {
        self.model = model
        self.scope = scope
        _anchor = State(initialValue: model.navigator.scrollByScope[scope])
    }

    func body(content: Content) -> some View {
        content
            .scrollPosition(id: $anchor, anchor: .top)
            .task(id: anchor) {
                do { try await Task.sleep(for: .milliseconds(300)) } catch { return }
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

extension EnvironmentValues {
    var navigatorScrollProbe: NavigatorScrollProbe? {
        get { self[NavigatorScrollProbeKey.self] }
        set { self[NavigatorScrollProbeKey.self] = newValue }
    }
}
