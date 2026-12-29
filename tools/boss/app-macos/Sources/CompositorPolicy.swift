import SwiftUI

/// Independent, live engine switches. Value semantics keep unrelated model
/// updates out of the hosted pane graphs.
struct CompositorPolicy: Equatable {
    var explicitShadowPaths = true
    var staticProgress = true
    var suspendHiddenAnimations = true

    init() {}

    init(flags: [FeatureFlag]) {
        explicitShadowPaths = flags.first { $0.name == "macos_explicit_shadow_paths" }?.enabled ?? true
        staticProgress = flags.first { $0.name == "macos_static_progress" }?.enabled ?? true
        suspendHiddenAnimations = flags.first { $0.name == "macos_suspend_hidden_animations" }?.enabled ?? true
    }

    func animates(visible: Bool, reduceMotion: Bool) -> Bool {
        !staticProgress && !reduceMotion && (visible || !suspendHiddenAnimations)
    }
}

private struct CompositorPolicyKey: EnvironmentKey {
    static let defaultValue = CompositorPolicy()
}

private struct CompositorSurfaceVisibleKey: EnvironmentKey {
    static let defaultValue = true
}

extension EnvironmentValues {
    var compositorPolicy: CompositorPolicy {
        get { self[CompositorPolicyKey.self] }
        set { self[CompositorPolicyKey.self] = newValue }
    }

    var compositorSurfaceVisible: Bool {
        get { self[CompositorSurfaceVisibleKey.self] }
        set { self[CompositorSurfaceVisibleKey.self] = newValue }
    }
}

/// Document windows do not share the main window body, so they need their
/// own observer of live engine flags.
struct LiveCompositorPolicy<Content: View>: View {
    @ObservedObject var model: ChatViewModel
    var content: Content

    var body: some View {
        content.compositorPolicy(CompositorPolicy(flags: model.featureFlags))
    }
}

extension View {
    func compositorPolicy(_ policy: CompositorPolicy) -> some View {
        progressViewStyle(CompositorProgressStyle())
            .environment(\.compositorPolicy, policy)
    }

    func liveCompositorPolicy(_ model: ChatViewModel) -> some View {
        LiveCompositorPolicy(model: model, content: self)
    }

    /// A selected child must never reactivate animations in a hidden parent.
    func compositorSurface(visible: Bool) -> some View {
        modifier(CompositorSurfaceModifier(visible: visible))
    }
}

private struct CompositorSurfaceModifier: ViewModifier {
    let visible: Bool
    @Environment(\.compositorSurfaceVisible) private var parentVisible

    func body(content: Content) -> some View {
        content.progressViewStyle(CompositorProgressStyle())
            .environment(\.compositorSurfaceVisible, parentVisible && visible)
    }
}

/// Covers indeterminate progress throughout a subtree, including retained tool
/// rows and loading/error/retry panes. Determinate progress keeps its native UI.
/// No timer, display link, or SwiftUI repeating animation replaces the spinner.
struct CompositorProgressStyle: ProgressViewStyle {
    @Environment(\.compositorPolicy) private var policy
    @Environment(\.compositorSurfaceVisible) private var visible
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.compositorReduceMotion) private var inheritedReduceMotion
    @Environment(\.controlSize) private var controlSize

    @ViewBuilder
    func makeBody(configuration: Configuration) -> some View {
        if configuration.fractionCompleted != nil
            || policy.animates(visible: visible, reduceMotion: reduceMotion || inheritedReduceMotion) {
            DefaultProgressViewStyle().makeBody(configuration: configuration)
        } else {
            HStack(spacing: 6) {
                Image(systemName: "hourglass")
                    .font(.system(size: controlSize == .mini ? 10 : 12, weight: .medium))
                    .accessibilityLabel("In progress")
                configuration.label
                configuration.currentValueLabel
            }
        }
    }
}
