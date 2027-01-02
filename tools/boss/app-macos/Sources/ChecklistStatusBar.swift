import SwiftUI

/// Above a task's description: how far a person is through its checklist, the
/// offer to finish the task once every box is ticked, and why the last tick was
/// refused. Draws nothing when there is none of that to say.
struct ChecklistStatusBar: View {
    let task: WorkTask
    /// The description on screen.
    let source: String
    @ObservedObject var model: ChatViewModel
    /// Space around the rows, applied only when there is a row to show.
    var insets = EdgeInsets()
    /// When true, Mark Done stays disabled alongside read-only boxes.
    var isReadOnly = false

    var body: some View {
        let progress = task.humanDriven ? MarkdownTaskItems.progress(of: source) : nil
        let notice = model.checklistNoticeByTaskID[task.id]
        if progress != nil || notice != nil {
            VStack(alignment: .leading, spacing: 6) {
                if let progress {
                    progressRow(progress)
                }
                if let notice {
                    noticeRow(notice)
                }
            }
            .padding(insets)
        }
    }

    private func progressRow(_ progress: MarkdownTaskProgress) -> some View {
        HStack(spacing: 8) {
            Label(progress.summary, systemImage: "checklist")
                .font(.callout.weight(.medium))
                .accessibilityIdentifier("checklist-progress")
            Spacer(minLength: 8)
            // An offer, never automatic: the person says when the task is done.
            if progress.isComplete && isOpen {
                Text("Every box is ticked.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                Button("Mark Done") { model.moveTask(task.id, to: .done) }
                    .controlSize(.small)
                    .disabled(isReadOnly)
                    .accessibilityIdentifier("checklist-mark-done")
            }
        }
    }

    private func noticeRow(_ notice: String) -> some View {
        HStack(alignment: .firstTextBaseline, spacing: 8) {
            Label(notice, systemImage: "exclamationmark.triangle")
                .font(.caption)
                .foregroundStyle(.orange)
                .fixedSize(horizontal: false, vertical: true)
            Spacer(minLength: 8)
            Button("Dismiss") { model.checklistNoticeByTaskID.removeValue(forKey: task.id) }
                .controlSize(.small)
        }
        .accessibilityIdentifier("checklist-notice")
    }

    private var isOpen: Bool {
        task.deletedAt == nil && !["done", "landed", "archived"].contains(task.status)
    }
}

/// How far a person is through a task's checklist, on its card.
struct ChecklistProgressBadge: View {
    let progress: MarkdownTaskProgress

    var body: some View {
        HStack(spacing: 3) {
            Image(systemName: "checklist")
                .font(.caption2)
            Text(progress.summary)
                .font(.caption.weight(.semibold))
                .lineLimit(1)
        }
        .foregroundStyle(Color.secondary)
        .padding(.horizontal, 6)
        .padding(.vertical, 3)
        .background(Color.secondary.opacity(0.12))
        .clipShape(Capsule())
        .accessibilityElement(children: .ignore)
        .accessibilityLabel("Checklist: \(progress.summary)")
    }
}
