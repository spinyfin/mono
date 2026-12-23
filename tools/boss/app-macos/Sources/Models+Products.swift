import Foundation

// ===========================================================================
// Product, project, and external-tracker models. Swift mirrors of
// `boss_protocol::Product` and `boss_protocol::Project`, the
// `WorkItemExternalRef` upstream pointer, and the project design-doc resolution
// types. Split out of Models.swift to keep that file under the repo's
// file-size check.
// ===========================================================================

struct WorkProduct: Identifiable, Hashable {
    let id: String
    var name: String
    var slug: String
    var description: String
    var repoRemoteURL: String?
    var status: String
    var createdAt: String
    var updatedAt: String
    /// Discriminator for the bound external tracker (`"github"`, etc.).
    /// `nil` when no tracker is bound. Mirrors `Product.external_tracker_kind`.
    var externalTrackerKind: String? = nil
    /// Kind-specific tracker config as raw JSON string. `nil` when no
    /// tracker is bound. Mirrors `Product.external_tracker_config`.
    var externalTrackerConfig: String? = nil
    /// Optional leading prefix for worker branch names. `nil` → engine
    /// default `"boss/"`. Mirrors `Product.worker_branch_prefix`.
    var workerBranchPrefix: String? = nil
    /// Per-product editorial rules. `nil` when no rules are configured.
    /// Mirrors `Product.editorial_rules`.
    var editorialRules: EditorialRules? = nil
    /// Preferred repo for investigation/design doc PRs. `nil` → fall through
    /// to the user-level `BOSS_USER_DOCS_REPO` default.
    /// Mirrors `Product.docs_repo`.
    var docsRepo: String? = nil
    /// How an approved merge on this product's PRs is executed: `"direct"`
    /// (`gh pr merge --auto --squash`) or `"trunk_queue"` (submit to
    /// Trunk's merge queue). `nil` → `"direct"`. Mirrors
    /// `Product.merge_mechanism`.
    var mergeMechanism: String? = nil
}

/// Swift mirror of `boss_protocol::WorkItemExternalRef`. Stable upstream
/// pointer stored on a work item that is linked to an external tracker issue.
struct WorkItemExternalRef: Codable, Hashable {
    /// Tracker discriminator (`"github"`, etc.).
    var kind: String
    /// Stable opaque lookup key (`"spinyfin/mono#560"` for GitHub).
    var canonicalID: String
    /// Tracker-specific extras as a raw JSON string (engine-opaque).
    var raw: String
    /// Canonical browser URL for the upstream issue.
    var webURL: String
    /// Unix-seconds string of the last successful upstream→Boss reconcile.
    var syncedAt: String?
    /// Unix-seconds string when the binding was cleared. `nil` while active.
    var unboundAt: String?

    enum CodingKeys: String, CodingKey {
        case kind
        case canonicalID = "canonical_id"
        case raw
        case webURL = "web_url"
        case syncedAt = "synced_at"
        case unboundAt = "unbound_at"
    }

    init(kind: String, canonicalID: String, raw: String, webURL: String,
         syncedAt: String? = nil, unboundAt: String? = nil) {
        self.kind = kind
        self.canonicalID = canonicalID
        self.raw = raw
        self.webURL = webURL
        self.syncedAt = syncedAt
        self.unboundAt = unboundAt
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        kind = try container.decode(String.self, forKey: .kind)
        canonicalID = try container.decode(String.self, forKey: .canonicalID)
        webURL = try container.decode(String.self, forKey: .webURL)
        syncedAt = try container.decodeIfPresent(String.self, forKey: .syncedAt)
        unboundAt = try container.decodeIfPresent(String.self, forKey: .unboundAt)
        // `raw` is an arbitrary JSON value; decode into Data then re-encode
        // as a string so callers get a stable type without depending on
        // AnyCodable or similar.
        if let rawValue = try? container.decode(AnyDecodable.self, forKey: .raw) {
            let data = try JSONSerialization.data(withJSONObject: rawValue.value)
            raw = String(data: data, encoding: .utf8) ?? "{}"
        } else {
            raw = "{}"
        }
    }

    func encode(to encoder: Encoder) throws {
        var container = encoder.container(keyedBy: CodingKeys.self)
        try container.encode(kind, forKey: .kind)
        try container.encode(canonicalID, forKey: .canonicalID)
        try container.encode(webURL, forKey: .webURL)
        try container.encodeIfPresent(syncedAt, forKey: .syncedAt)
        try container.encodeIfPresent(unboundAt, forKey: .unboundAt)
        if let data = raw.data(using: .utf8),
           let obj = try? JSONSerialization.jsonObject(with: data) {
            let wrapped = AnyEncodable(obj)
            try container.encode(wrapped, forKey: .raw)
        } else {
            try container.encode([String: String](), forKey: .raw)
        }
    }
}

/// Type-erased helper for decoding arbitrary JSON values in `WorkItemExternalRef.raw`.
private struct AnyDecodable: Decodable {
    let value: Any
    init(from decoder: Decoder) throws {
        if let container = try? decoder.singleValueContainer() {
            if let v = try? container.decode(Bool.self) { value = v; return }
            if let v = try? container.decode(Int.self) { value = v; return }
            if let v = try? container.decode(Double.self) { value = v; return }
            if let v = try? container.decode(String.self) { value = v; return }
            if let v = try? container.decode([String: AnyDecodable].self) {
                value = v.mapValues { $0.value }; return
            }
            if let v = try? container.decode([AnyDecodable].self) {
                value = v.map { $0.value }; return
            }
        }
        value = NSNull()
    }
}

private struct AnyEncodable: Encodable {
    let value: Any
    init(_ value: Any) { self.value = value }
    func encode(to encoder: Encoder) throws {
        var container = encoder.singleValueContainer()
        switch value {
        case let v as Bool: try container.encode(v)
        case let v as Int: try container.encode(v)
        case let v as Double: try container.encode(v)
        case let v as String: try container.encode(v)
        case let v as [String: Any]:
            let mapped = v.mapValues { AnyEncodable($0) }
            try container.encode(mapped)
        case let v as [Any]:
            try container.encode(v.map { AnyEncodable($0) })
        default:
            try container.encodeNil()
        }
    }
}

/// Swift mirror of `boss_protocol::SetProductExternalTrackerInput`.
struct SetProductExternalTrackerInput: Codable, Hashable {
    var productID: String
    var kind: String?
    var config: String?
    var unset: Bool = false

    enum CodingKeys: String, CodingKey {
        case productID = "product_id"
        case kind
        case config
        case unset
    }

    func encode(to encoder: Encoder) throws {
        var container = encoder.container(keyedBy: CodingKeys.self)
        try container.encode(productID, forKey: .productID)
        try container.encodeIfPresent(kind, forKey: .kind)
        if let config, let data = config.data(using: .utf8),
           let obj = try? JSONSerialization.jsonObject(with: data) {
            try container.encode(AnyEncodable(obj), forKey: .config)
        }
        try container.encode(unset, forKey: .unset)
    }

    init(productID: String, kind: String? = nil, config: String? = nil, unset: Bool = false) {
        self.productID = productID
        self.kind = kind
        self.config = config
        self.unset = unset
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        productID = try container.decode(String.self, forKey: .productID)
        kind = try container.decodeIfPresent(String.self, forKey: .kind)
        unset = (try? container.decodeIfPresent(Bool.self, forKey: .unset)) ?? false
        if let rawValue = try? container.decodeIfPresent(AnyDecodable.self, forKey: .config) {
            let data = try JSONSerialization.data(withJSONObject: rawValue.value)
            config = String(data: data, encoding: .utf8)
        } else {
            config = nil
        }
    }
}

/// Swift mirror of `boss_protocol::LinkExternalRefInput`.
struct LinkExternalRefInput: Codable, Hashable, Equatable {
    var workItemID: String
    var kind: String
    var canonicalID: String

    init(workItemID: String, kind: String, canonicalID: String) {
        self.workItemID = workItemID
        self.kind = kind
        self.canonicalID = canonicalID
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        workItemID = try c.decode(String.self, forKey: .workItemID)
        kind = try c.decode(String.self, forKey: .kind)
        canonicalID = try c.decode(String.self, forKey: .canonicalID)
    }

    func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(workItemID, forKey: .workItemID)
        try c.encode(kind, forKey: .kind)
        try c.encode(canonicalID, forKey: .canonicalID)
    }

    private enum CodingKeys: String, CodingKey {
        case workItemID = "work_item_id"
        case kind
        case canonicalID = "canonical_id"
    }
}

struct WorkProject: Identifiable, Hashable {
    let id: String
    let productID: String
    var name: String
    var slug: String
    var description: String
    var goal: String
    var status: String
    var priority: String
    var createdAt: String
    var updatedAt: String
    /// `'human'` (default) when the most recent status change came
    /// from a CLI / app caller; `'engine'` when the engine flipped
    /// the status itself (e.g. dependency auto-block / unblock). The
    /// kanban uses this to distinguish auto-blocks (chain badge,
    /// drag refusal) from user-chosen blocks.
    var lastStatusActor: String = "human"
    /// Engine-recorded explanation for the current project status. `nil`
    /// means the transition predates status provenance capture.
    var statusBasis: String? = nil
    /// Repo URL the project's design doc lives in. `nil` → inherit
    /// from the project's product. Mirrors
    /// `Project.design_doc_repo_remote_url`.
    var designDocRepoRemoteURL: String? = nil
    /// Branch the design doc lives on. `nil` → inherit from the
    /// product's docs branch (or `"main"`). Mirrors
    /// `Project.design_doc_branch`.
    var designDocBranch: String? = nil
    /// Repo-relative path to the design doc. `nil` → no pointer set,
    /// UI affordance hidden. Mirrors `Project.design_doc_path`.
    var designDocPath: String? = nil
    /// Per-product short id. `nil` only on rows predating the migration
    /// (the engine backfills these at startup, so `nil` is transient).
    /// Mirrors `Project.short_id` on the wire.
    var shortID: Int? = nil
    /// Parking provenance, mirroring `Project.parked_*` on the wire.
    /// `parkedAt` non-`nil` means the owner parked the project (and the
    /// engine stamped its open children); see `isParked`.
    var parkedAt: String? = nil
    var parkedBy: String? = nil
    var parkedReason: String? = nil
    var parkedVia: String? = nil
}

extension WorkProject {
    /// Mirrors `Project::is_parked`: stamped and still open. A done or
    /// archived project keeps its stamp as history but is not parked.
    var isParked: Bool {
        parkedAt != nil && status != "done" && status != "archived"
    }

    /// Sidebar copy derived from the authoritative stored project status.
    /// `done` is intentionally visible rather than inferred from child rows.
    /// `parkedItemCount` is the number of parked open tasks in the project;
    /// a parked project always says so, an un-parked one only when some of
    /// its tasks are individually parked.
    func sidebarSubtitle(parkedItemCount: Int = 0) -> String? {
        let parts = [
            shortID.map { "P" + String($0) },
            status == "done" ? "Done" : nil,
            isParked ? "Parked" : nil,
            parkedItemCount > 0 ? "\(parkedItemCount) parked" : nil,
        ].compactMap { $0 }
        return parts.isEmpty ? nil : parts.joined(separator: " · ")
    }

    var sidebarSubtitle: String? { sidebarSubtitle() }

    var sidebarSystemImage: String {
        switch status {
        case "archived": "archivebox"
        case "done": "checkmark.circle"
        default: isParked ? "pause.circle" : "folder"
        }
    }
}

/// Swift mirror of `boss_protocol::SetProjectDesignDocInput`.
/// Three optional override fields plus an `unset` switch the engine
/// uses to clear the pointer. `nil` paths are skipped on encode so
/// the wire form matches serde's `skip_serializing_if`.
struct SetProjectDesignDocInput: Codable, Hashable {
    var projectID: String
    var designDocRepoRemoteURL: String?
    var designDocBranch: String?
    var designDocPath: String?
    var unset: Bool = false

    enum CodingKeys: String, CodingKey {
        case projectID = "project_id"
        case designDocRepoRemoteURL = "design_doc_repo_remote_url"
        case designDocBranch = "design_doc_branch"
        case designDocPath = "design_doc_path"
        case unset
    }
}

/// Resolution kind for a project's design-doc pointer. Discriminator
/// drives the open affordance: same/other product can fast-path into
/// a leased workspace; `.external` always opens the GitHub web URL.
enum ResolvedDesignDocKind: Hashable {
    case sameProduct(productID: String)
    case otherProduct(productID: String)
    case external
}

extension ResolvedDesignDocKind: Codable {
    enum CodingKeys: String, CodingKey {
        case type
        case productID = "product_id"
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        let type = try container.decode(String.self, forKey: .type)
        switch type {
        case "same_product":
            self = .sameProduct(productID: try container.decode(String.self, forKey: .productID))
        case "other_product":
            self = .otherProduct(productID: try container.decode(String.self, forKey: .productID))
        case "external":
            self = .external
        default:
            throw DecodingError.dataCorruptedError(
                forKey: .type,
                in: container,
                debugDescription: "Unknown ResolvedDesignDocKind type: \(type)"
            )
        }
    }

    func encode(to encoder: Encoder) throws {
        var container = encoder.container(keyedBy: CodingKeys.self)
        switch self {
        case .sameProduct(let productID):
            try container.encode("same_product", forKey: .type)
            try container.encode(productID, forKey: .productID)
        case .otherProduct(let productID):
            try container.encode("other_product", forKey: .type)
            try container.encode(productID, forKey: .productID)
        case .external:
            try container.encode("external", forKey: .type)
        }
    }
}

/// Swift mirror of `boss_protocol::ResolvedDesignDoc` — the
/// concrete `(repo, branch, path)` triple plus the kind discriminator
/// that decides which open path the affordance should take.
struct ResolvedDesignDoc: Codable, Hashable {
    var repoRemoteURL: String
    var branch: String
    var fetchRef: String? = nil
    var path: String
    var kind: ResolvedDesignDocKind

    enum CodingKeys: String, CodingKey {
        case repoRemoteURL = "repo_remote_url"
        case branch
        case fetchRef = "fetch_ref"
        case path
        case kind
    }

    /// Git ref used to fetch content. Falls back to the logical `branch`
    /// when the engine did not pin a review revision or merge `HEAD`.
    var contentRef: String {
        if let fetchRef, !fetchRef.isEmpty { return fetchRef }
        return branch
    }

    /// The engine-keyed comment artifact (`pr_doc:<repo_remote_url>:<branch>:<path>`)
    /// this resolved doc corresponds to. Uses the stored logical `branch`, never
    /// `fetchRef`, so a later pointer change opens a different artifact.
    /// `nil` when any component is empty (defensive; the engine should never
    /// send empty values in practice).
    var commentArtifact: CommentArtifactRef? {
        guard !repoRemoteURL.isEmpty, !branch.isEmpty, !path.isEmpty else { return nil }
        return .prDoc(repoRemoteURL: repoRemoteURL, branch: branch, path: path)
    }
}

/// Swift mirror of `boss_protocol::ProjectDesignDocState`. Drives
/// the UI affordance: `.notSet` hides the icon, `.resolved` shows a
/// clickable doc icon (with a tooltip rendered from `webURL`), and
/// `.broken` shows a warning glyph that opens the re-point form.
///
/// On `.resolved`, `workspacePath` is the absolute path of a cube
/// workspace currently leased for the resolved repo (or `nil` when
/// none is leased). The open dispatcher uses it to fast-path
/// `$EDITOR` / the in-app renderer onto the workspace file system
/// when the kind is same- or other-product; absence falls back to
/// the `rawContentURL` (GitHub raw-content fetch for in-app rendering)
/// and then the GitHub web URL.
enum ProjectDesignDocState: Hashable {
    case notSet
    case resolved(resolved: ResolvedDesignDoc, workspacePath: String?, webURL: String, rawContentURL: String?)
    case broken(reason: String)
}

extension ProjectDesignDocState: Codable {
    enum CodingKeys: String, CodingKey {
        case type
        case resolved
        case workspacePath = "workspace_path"
        case webURL = "web_url"
        case rawContentURL = "raw_content_url"
        case reason
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        let type = try container.decode(String.self, forKey: .type)
        switch type {
        case "not_set":
            self = .notSet
        case "resolved":
            self = .resolved(
                resolved: try container.decode(ResolvedDesignDoc.self, forKey: .resolved),
                workspacePath: try container.decodeIfPresent(String.self, forKey: .workspacePath),
                webURL: try container.decode(String.self, forKey: .webURL),
                rawContentURL: try container.decodeIfPresent(String.self, forKey: .rawContentURL)
            )
        case "broken":
            self = .broken(reason: try container.decode(String.self, forKey: .reason))
        default:
            throw DecodingError.dataCorruptedError(
                forKey: .type,
                in: container,
                debugDescription: "Unknown ProjectDesignDocState type: \(type)"
            )
        }
    }

    func encode(to encoder: Encoder) throws {
        var container = encoder.container(keyedBy: CodingKeys.self)
        switch self {
        case .notSet:
            try container.encode("not_set", forKey: .type)
        case .resolved(let resolved, let workspacePath, let webURL, let rawContentURL):
            try container.encode("resolved", forKey: .type)
            try container.encode(resolved, forKey: .resolved)
            try container.encodeIfPresent(workspacePath, forKey: .workspacePath)
            try container.encode(webURL, forKey: .webURL)
            try container.encodeIfPresent(rawContentURL, forKey: .rawContentURL)
        case .broken(let reason):
            try container.encode("broken", forKey: .type)
            try container.encode(reason, forKey: .reason)
        }
    }
}

/// Swift mirror of `boss_protocol::ResolveProjectDesignDocOutput` —
/// the wire envelope returned by the `ResolveProjectDesignDoc` RPC.
struct ResolveProjectDesignDocOutput: Codable, Hashable {
    var projectID: String
    var state: ProjectDesignDocState

    enum CodingKeys: String, CodingKey {
        case projectID = "project_id"
        case state
    }
}
