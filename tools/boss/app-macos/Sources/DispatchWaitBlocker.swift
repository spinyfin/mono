import Foundation

struct DispatchWaitBlocker: Hashable {
    let workItemID: String
    let productID: String
    let shortID: Int?
    /// "task" or "project"; selects the `T<n>` / `P<n>` short-id prefix.
    let kind: String
    let title: String?
    let prURL: String?
    let prLabel: String?
    let stateLabel: String?
    /// Who acts next on this blocker: `"boss"`, `"human"`, or `"external"`.
    let nextActor: String?

    init(
        workItemID: String,
        productID: String,
        shortID: Int?,
        kind: String = "task",
        title: String? = nil,
        prURL: String? = nil,
        prLabel: String? = nil,
        stateLabel: String? = nil,
        nextActor: String? = nil
    ) {
        self.workItemID = workItemID
        self.productID = productID
        self.shortID = shortID
        self.kind = kind
        self.title = title
        self.prURL = prURL
        self.prLabel = prLabel
        self.stateLabel = stateLabel
        self.nextActor = nextActor
    }

    init?(payload: [String: Any]) {
        guard let id = payload["work_item_id"] as? String,
              let product = payload["product_id"] as? String else { return nil }
        self.init(
            workItemID: id,
            productID: product,
            shortID: (payload["short_id"] as? NSNumber)?.intValue,
            kind: payload["kind"] as? String ?? "task",
            title: payload["title"] as? String,
            prURL: payload["pr_url"] as? String,
            prLabel: payload["pr_label"] as? String,
            stateLabel: payload["state_label"] as? String,
            nextActor: payload["next_actor"] as? String
        )
    }

    var label: String { shortID.map { "\(kind == "project" ? "P" : "T")\($0)" } ?? "a dependency" }
}

/// A concrete work item or pull request being waited on by a blocked or waiting
/// item. Mirrors `boss_protocol::WaitBlockerRef`.
struct WaitBlockerRef: Hashable {
    let workItemID: String
    let productID: String
    let shortID: Int?
    let kind: String
    let title: String
    let status: String
    let prURL: String?
    let prLabel: String?
    let stateLabel: String?
    /// Who acts next on this hop: `"boss"`, `"human"`, or `"external"`.
    let nextActor: String?

    init(
        workItemID: String,
        productID: String,
        shortID: Int? = nil,
        kind: String = "task",
        title: String,
        status: String,
        prURL: String? = nil,
        prLabel: String? = nil,
        stateLabel: String? = nil,
        nextActor: String? = nil
    ) {
        self.workItemID = workItemID
        self.productID = productID
        self.shortID = shortID
        self.kind = kind
        self.title = title
        self.status = status
        self.prURL = prURL
        self.prLabel = prLabel
        self.stateLabel = stateLabel
        self.nextActor = nextActor
    }

    init?(payload: [String: Any]) {
        guard let workItemID = payload["work_item_id"] as? String,
              let productID = payload["product_id"] as? String,
              let title = payload["title"] as? String,
              let status = payload["status"] as? String
        else { return nil }
        self.init(
            workItemID: workItemID,
            productID: productID,
            shortID: (payload["short_id"] as? NSNumber)?.intValue,
            kind: payload["kind"] as? String ?? "task",
            title: title,
            status: status,
            prURL: payload["pr_url"] as? String,
            prLabel: payload["pr_label"] as? String,
            stateLabel: payload["state_label"] as? String,
            nextActor: payload["next_actor"] as? String
        )
    }

    var titleWithState: String {
        var line = title
        if let prLabel, !prLabel.isEmpty { line = "\(prLabel) \(title)" }
        guard let stateLabel, !stateLabel.isEmpty else { return line }
        return "\(line) — \(stateLabel)"
    }

    var shortTarget: String {
        if let pr = prLabel?.trimmingCharacters(in: .whitespacesAndNewlines), !pr.isEmpty {
            return pr
        }
        if let shortID { return "\(kind == "project" ? "P" : "T")\(shortID)" }
        return "that card"
    }
}

/// Engine-owned structured reason summary for a blocked or waiting card or
/// revision surface. Mirrors `boss_protocol::StatusReasonSummary`.
struct StatusReasonSummary: Hashable {
    let tone: String
    let summary: String
    let nextStep: String?
    let detail: String?
    let blockers: [WaitBlockerRef]
    let waitChain: [WaitBlockerRef]
    let nextActor: String?
    let reasonUnknown: Bool
    let linkURL: String?
    let linkLabel: String?

    init(
        tone: String,
        summary: String,
        nextStep: String? = nil,
        detail: String? = nil,
        blockers: [WaitBlockerRef] = [],
        waitChain: [WaitBlockerRef] = [],
        nextActor: String? = nil,
        reasonUnknown: Bool = false,
        linkURL: String? = nil,
        linkLabel: String? = nil
    ) {
        self.tone = tone
        self.summary = summary
        self.nextStep = nextStep
        self.detail = detail
        self.blockers = blockers
        self.waitChain = waitChain
        self.nextActor = nextActor
        self.reasonUnknown = reasonUnknown
        self.linkURL = linkURL
        self.linkLabel = linkLabel
    }

    var parsedLinkURL: URL? {
        guard let raw = linkURL?.trimmingCharacters(in: .whitespacesAndNewlines),
              !raw.isEmpty,
              let url = URL(string: raw),
              ["https", "http"].contains(url.scheme?.lowercased() ?? "")
        else { return nil }
        return url
    }

    static func parse(_ raw: Any?) -> Self? {
        guard let payload = raw as? [String: Any],
              let tone = payload["tone"] as? String,
              let summary = payload["summary"] as? String
        else { return nil }
        let blockers = (payload["blockers"] as? [[String: Any]] ?? [])
            .compactMap(WaitBlockerRef.init(payload:))
        let waitChain = (payload["wait_chain"] as? [[String: Any]] ?? [])
            .compactMap(WaitBlockerRef.init(payload:))
        return Self(
            tone: tone,
            summary: summary,
            nextStep: payload["next_step"] as? String,
            detail: payload["detail"] as? String,
            blockers: blockers,
            waitChain: waitChain,
            nextActor: payload["next_actor"] as? String,
            reasonUnknown: (payload["reason_unknown"] as? Bool) ?? false,
            linkURL: payload["link_url"] as? String,
            linkLabel: payload["link_label"] as? String
        )
    }
}

/// One recorded failure that fed a `failure_backoff` wait.
/// Mirrors `boss_protocol::DispatchFailureAttempt`.
struct DispatchFailureAttempt: Hashable {
    let errorText: String
    let happenedAt: String

    init(errorText: String, happenedAt: String) {
        self.errorText = errorText
        self.happenedAt = happenedAt
    }

    init?(payload: [String: Any]) {
        guard let raw = payload["error_text"] as? String else { return nil }
        let errorText = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !errorText.isEmpty else { return nil }
        self.init(errorText: errorText, happenedAt: payload["happened_at"] as? String ?? "")
    }
}
