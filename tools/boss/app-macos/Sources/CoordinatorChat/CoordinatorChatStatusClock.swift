import Combine
import SwiftUI

@MainActor
enum CoordinatorChatClockPolicy {
    static let featureFlag = "coordinator_chat_agent_status_clock"
    // One connection for every mounted status, so their updates share a
    // run-loop turn. Autoconnect disconnects when the last subscriber leaves.
    static let ticks = Timer.publish(every: 1, on: .main, in: .common).autoconnect().share()
}

private struct CoordinatorChatAgentStatusClockKey: EnvironmentKey {
    static let defaultValue = true
}

extension EnvironmentValues {
    var coordinatorChatAgentStatusClock: Bool {
        get { self[CoordinatorChatAgentStatusClockKey.self] }
        set { self[CoordinatorChatAgentStatusClockKey.self] = newValue }
    }
}

/// Update elapsed-time text at one-second deadlines without registering a
/// TimelineView animation deadline on the transcript's hosting graph.
/// SwiftUI cancels the subscription when the status leaves the view hierarchy.
struct CoordinatorChatStatusClock<Content: View>: View {
    @State private var date = Date()
    let content: (Date) -> Content

    var body: some View {
        content(date)
            .task {
                date = .now
                // Deliver synchronously so every label changes in one run-loop
                // turn. An async iterator per row can split the layout updates.
                let subscription = CoordinatorChatClockPolicy.ticks.sink { next in
                    date = next
                    AppIdleMeasurement.active?.work["chat_agent_clock_tick", default: 0] += 1
                }
                // Keep the subscription scoped to this SwiftUI task. Cancelling
                // an AsyncStream iterator ends it even without an emitted value.
                let (lifetime, continuation) = AsyncStream<Void>.makeStream()
                defer {
                    subscription.cancel()
                    continuation.finish()
                }
                for await _ in lifetime {}
            }
    }
}
