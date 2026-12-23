import SwiftUI

/// Deferred candidates have no acceptance surface yet. Keep their origin
/// notices visible in both task detail presentations without implying a task exists.
struct DeferredCandidateNotices: View {
    @ObservedObject var model: ChatViewModel
    let workItemIDs: [String]

    private var notices: [WorkAttentionItem] {
        let ids = Set(workItemIDs)
        return model.selectedProductOpenAttentionItems.filter { item in
            guard let origin = item.workItemID else { return false }
            return item.kind == "deferred_scope_candidate_notice" && item.status == "open" && ids.contains(origin)
        }.sorted { $0.id < $1.id }
    }

    var body: some View {
        ForEach(notices) { notice in
            DeferredCandidateNoticeBody(notice: notice)
        }
    }
}

struct DeferredCandidateNoticeBody: View {
    let notice: WorkAttentionItem
    @State private var expanded = true

    var body: some View {
        DisclosureGroup(isExpanded: $expanded) {
            Text(notice.bodyMarkdown)
                .font(.callout)
                .textSelection(.enabled)
                .fixedSize(horizontal: false, vertical: true)
        } label: {
            Label(notice.title, systemImage: "clock")
                .font(.callout.weight(.semibold))
        }
        .padding(10)
        .background(Color.orange.opacity(0.08), in: RoundedRectangle(cornerRadius: 8))
    }
}
