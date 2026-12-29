import Foundation
import os

// ===========================================================================
// Work board and item-creation UI state. Column/grouping vocabulary, the
// create/edit request payloads and their repo form state, the board's section
// model, and the pure-data presentation models the kanban derives from a
// `WorkTask` (repo chips, repo overrides, upstream links) together with the
// repo/PR URL helpers those presentations are built on. Split out of
// Models.swift to keep that file under the repo's file-size check.
// ===========================================================================

enum WorkBoardColumnKey: String, CaseIterable, Identifiable {
    case backlog
    case doing
    case review
    case done

    var id: String { rawValue }

    var title: String {
        switch self {
        case .backlog:
            return "Backlog"
        case .doing:
            return "Doing"
        case .review:
            return "Review"
        case .done:
            return "Done"
        }
    }

    /// The status this column asserts for a card moved into it by an
    /// **explicit** affordance — the work-card popover's "Move" buttons,
    /// where "put this row in that status" is exactly what the click
    /// meant.
    ///
    /// Deliberately NOT used by the drag path: a column does not determine
    /// its rows' statuses, so this mapping is only sound where the status
    /// was named directly. A drag reports its drop target to the
    /// engine (`sendMoveWorkItemOnBoard`) and the engine resolves what it
    /// meant against the row's own board position — see the
    /// `boss-engine-board-gesture` crate docs for why that is the only place
    /// the question can be answered.
    var targetStatus: String {
        switch self {
        case .backlog:
            return "todo"
        case .doing:
            return "active"
        case .review:
            return "in_review"
        case .done:
            return "done"
        }
    }
}

/// A named group *inside* a column, as a drop target. Only the Done column
/// has groups; see `WorkBoardSection.groupKey` for which sections carry one.
///
/// Mirrors `boss_protocol::BoardGroup` — the raw values go on the wire.
enum WorkBoardGroupKey: String {
    /// Done ▸ "Merging": `in_review` rows whose PR is in a merge queue or has
    /// Merge When Ready armed. In flight, **not** complete.
    case merging
    /// Any of Done's completion-recency groups ("Today", "Yesterday", weekday
    /// names, "Last Week", "Earlier"). All `done`. They collapse into one
    /// wire value because a drop cannot choose which bucket a card lands in —
    /// that is derived from `completed_at`.
    case completed
}

/// The labelled sections the Review column is grouped into, in display order
/// (`allCases` order is the order the sections render in).
///
/// Mirrors `boss_protocol::ReviewSection` — the raw values come off the wire
/// as `Task.review_section`. The engine owns the classification (see
/// `classify_review_section`); this type only names the sections and their
/// headers.
enum ReviewSection: String, CaseIterable {
    /// An open owner question with answer options.
    case needsAttention = "needs_attention"
    /// Nothing left for an agent to do; only review / merge remains.
    /// Includes merge-intent "Review before merging" cards.
    case ready
    /// A revision is running or queued on the PR.
    case inRevision = "in_revision"
    /// An AI review is queued or running, or reported findings no revision
    /// has started on yet.
    case aiReview = "ai_review"
    /// Open PR that is not ready yet and has nothing wrong: required CI is
    /// still running or unpolled, or mergeability is unknown.
    case pending
    /// A named obstacle other than owner review; the engine supplies its remedy.
    case blocked

    var title: String {
        switch self {
        case .needsAttention: return "Needs Attention"
        case .ready: return "Ready"
        case .inRevision: return "In Revision"
        case .aiReview: return "AI Review"
        case .pending: return "Pending"
        case .blocked: return "Blocked"
        }
    }
}

enum WorkBoardGrouping: String, CaseIterable, Identifiable {
    case none
    case project

    var id: String { rawValue }

    var title: String {
        switch self {
        case .none:
            return "Ungrouped"
        case .project:
            return "Project"
        }
    }
}

enum WorkItemPayload {
    case product(WorkProduct)
    case project(WorkProject)
    case task(WorkTask)
    case chore(WorkTask)

    var id: String {
        switch self {
        case .product(let product):
            return product.id
        case .project(let project):
            return project.id
        case .task(let task), .chore(let task):
            return task.id
        }
    }
}

struct WorkSidebarRow: Identifiable {
    let id: WorkNodeID
    let title: String
    let subtitle: String?
    let statusBadge: String?
    let systemImage: String
    let depth: Int
}

enum WorkCreateKind {
    case product
    case project(productID: String)
    case task(productID: String, projectID: String)
    case chore(productID: String)
}

struct WorkCreateRequest: Identifiable {
    let id = UUID()
    let kind: WorkCreateKind
}

/// Static copy for the Product create form's repo-URL field. Extracted
/// so the wording can be asserted in a unit test without driving the
/// SwiftUI view itself — per design Q10, the form must surface the
/// field as optional and explain that products spanning multiple repos
/// rely on per-work-item overrides.
enum ProductRepoFieldCopy {
    static let placeholder = "Remote URL (optional)"
    static let helperText =
        "Optional. Leave blank if this product spans multiple repos; per-work-item repo overrides will be required."
}

/// Pure-data form state for the chore/task create form's repo field,
/// per design Q10 / follow-up chore #10 of
/// `multi-repo-work-modeling.md`. Lives outside the SwiftUI view so
/// the two render modes ("product has default" vs "product has no
/// default") and the submission shape can be pinned by XCTest without
/// spinning up a host. The view is a thin reflection of this state.
struct WorkCreateRepoFormState: Equatable {
    enum Mode: Equatable {
        /// Parent product has a `repo_remote_url`. The field is hidden
        /// by default, with an "Override repo…" disclosure that
        /// expands the picker. Inheriting the default is the
        /// no-action path.
        case productHasDefault(defaultURL: String)
        /// Parent product has no default. The field is shown and
        /// required. A "Set as product default" affordance becomes
        /// available for fresh URLs (URLs not already in the
        /// product's empirical known-repo set).
        case productHasNoDefault
    }

    var mode: Mode
    /// Distinct URL set across the product's existing tasks / chores
    /// plus the product default — mirrors the CLI's
    /// `known_repos_for_product` (multi-repo design Q4). Drives the
    /// "Recent repos" picker.
    var knownRepos: [String]
    /// In `.productHasDefault`, whether the user expanded the
    /// "Override repo…" disclosure. Ignored in
    /// `.productHasNoDefault` (the field is always visible there).
    var overrideEnabled: Bool
    /// Text in the URL field. Empty when the disclosure is closed in
    /// `.productHasDefault`; user-supplied otherwise.
    var enteredURL: String
    /// State of the "Set as product default" checkbox. Only
    /// meaningful when `showSetAsProductDefaultCheckbox` is `true` —
    /// the view hides the affordance otherwise.
    var setAsProductDefault: Bool

    /// Initial state for a fresh sheet. Picks the mode from the
    /// parent product's repo URL: empty / whitespace → no default.
    init(productRepoURL: String?, knownRepos: [String]) {
        let normalized = productRepoURL?
            .trimmingCharacters(in: .whitespacesAndNewlines)
        if let normalized, !normalized.isEmpty {
            mode = .productHasDefault(defaultURL: normalized)
        } else {
            mode = .productHasNoDefault
        }
        self.knownRepos = knownRepos
        overrideEnabled = false
        enteredURL = ""
        setAsProductDefault = false
    }

    /// URL the submission should write to `tasks.repo_remote_url`.
    /// `nil` means "inherit the product default" — the engine treats
    /// an absent field exactly that way.
    var submittedURL: String? {
        let trimmed = enteredURL.trimmingCharacters(in: .whitespacesAndNewlines)
        switch mode {
        case .productHasDefault:
            return (overrideEnabled && !trimmed.isEmpty) ? trimmed : nil
        case .productHasNoDefault:
            return trimmed.isEmpty ? nil : trimmed
        }
    }

    /// True when the create button should be disabled because the
    /// repo field is required and unfilled. The product-has-default
    /// mode never blocks submission on the repo field (inheriting is
    /// always valid); the no-default mode requires a URL.
    var isSubmissionBlocked: Bool {
        switch mode {
        case .productHasDefault:
            return false
        case .productHasNoDefault:
            return enteredURL.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        }
    }

    /// Whether the "Set as product default" checkbox should be
    /// rendered. Only meaningful in `.productHasNoDefault` mode, and
    /// only when the user has typed a *fresh* URL — one not already
    /// in the empirical known-repo set. The design's intent is that
    /// the affordance promotes a brand-new repo URL into the product
    /// default; offering it on a URL the product has already seen
    /// would be redundant.
    var showSetAsProductDefaultCheckbox: Bool {
        guard case .productHasNoDefault = mode else { return false }
        let trimmed = enteredURL.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return false }
        return !knownRepos.contains(trimmed)
    }

    /// Whether the form should send an `update_work_item` patch on
    /// the parent product to set `repo_remote_url` as a side-effect
    /// of work-item creation. Encodes the "Set as product default"
    /// rule end-to-end: the checkbox must be both visible and ticked.
    var shouldSetAsProductDefault: Bool {
        showSetAsProductDefaultCheckbox && setAsProductDefault
    }
}

/// Static copy for the work-item (chore + task) create form's repo
/// field. Extracted from the SwiftUI view for the same reason as
/// `ProductRepoFieldCopy`: the wording is part of the contract with
/// the user (design Q10 calls it out explicitly) and a UI tweak that
/// drops the "required" cue or the override disclosure label should
/// trip a failing test.
enum WorkItemRepoFieldCopy {
    /// Field placeholder when the repo input is required (product has
    /// no default).
    static let requiredPlaceholder = "Repo remote URL (required)"
    /// Field placeholder when the repo input is an optional override
    /// (product has a default and the disclosure is expanded).
    static let overridePlaceholder = "Repo remote URL"
    /// Disclosure title in product-has-default mode.
    static let overrideDisclosureLabel = "Override repo…"
    /// Helper text under the field in product-has-no-default mode.
    static let requiredHelperText =
        "Required. This product has no default repo, so each work item must specify its own."
    /// Helper text under the field in product-has-default mode when
    /// the override disclosure is expanded.
    static let overrideHelperText =
        "Leave blank to inherit the product's default repo."
    /// "Set as product default" checkbox label. Visible only when the
    /// product has no default and the user has entered a fresh URL.
    static let setAsProductDefaultLabel = "Set as product default"
    /// "Recent repos" picker label.
    static let recentReposLabel = "Recent repos"
}

struct WorkEditRequest: Identifiable {
    let id = UUID()
    let item: WorkItemPayload
}

struct WorkBoardSection: Identifiable {
    let id: String
    let title: String
    let items: [WorkTask]
    var isCollapsible: Bool = false
    var defaultExpanded: Bool = true
    /// Project id this section represents when the board is grouped
    /// by project. `nil` for chores / un-projected sections / column
    /// groupings. The kanban project-card affordance (design-doc
    /// icon) reads this to look up the resolved
    /// `ProjectDesignDocState` for the section's header row.
    var projectID: String? = nil
    /// Which of its column's named groups this section is, when the section
    /// is a real group rather than a whole-column or project rollup. `nil`
    /// for the flat single-section columns and for project groupings — those
    /// carry no status meaning, so a drop on them names only the column.
    ///
    /// Read by the kanban's per-section drop target: it is what lets the
    /// engine tell a reorder inside Done ▸ Merging from a genuine
    /// Merging → completed transition.
    var groupKey: WorkBoardGroupKey? = nil
    /// "Trunk queue paused/draining" banner shown in the section header
    /// (`ChatViewModel.mergingSection`'s `MergeQueueDetail.queueStateBanner`
    /// rollup). `nil` for every section except "Merging" while a tracked
    /// Trunk queue is non-`running`.
    var queueBannerText: String? = nil
    var countLabel: String? = nil
    var expandedOverride: Bool? = nil
    var totalCount: Int? = nil
    var count: Int { totalCount ?? items.count }

    /// The group a drop landing on this section should report to the engine:
    /// [`groupKey`], except that a **collapsed** section reports `nil`.
    ///
    /// A collapsed section is a header row and nothing else — a thin strip
    /// stacked directly beneath the section above it, whose cards are not on
    /// screen. A drop there cannot mean "put this card among those": the user
    /// cannot see what "those" are, and the strip is a few points tall
    /// immediately below a full-height expanded section. Naming only the
    /// column downgrades it to the same unqualified drop as a landing on the
    /// column's padding, which the engine never reads as a transition for a
    /// card already in that column.
    ///
    /// This narrows one specific accident — reordering inside Done ▸ Merging
    /// while a collapsed completion group sits underneath it — without
    /// disabling anything: an expanded completion group still carries its
    /// key, so the deliberate Merging → completed drop still completes the
    /// row. Non-collapsible sections are always visible and unaffected.
    var dropGroupKey: WorkBoardGroupKey? {
        guard isCollapsible else { return groupKey }
        let expanded = WorkBoardSectionCollapse.isExpanded(
            sectionID: id,
            defaultExpanded: defaultExpanded
        )
        return expanded ? groupKey : nil
    }
}

/// Swift mirror of `boss_protocol::short_name_for(url)` from the
/// multi-repo work modeling design (Q3). The canonical short name is
/// the URL's path basename minus a trailing `.git`. Handles both
/// `https://github.com/foo/bar.git` and SCP-style
/// `git@github.com:foo/bar.git`. Falls back to the trimmed input when
/// neither shape is recognisable so the chip never renders empty.
func shortRepoName(for repoURL: String) -> String {
    let trimmed = repoURL.trimmingCharacters(in: .whitespacesAndNewlines)
    guard !trimmed.isEmpty else { return repoURL }
    let lastSlash = trimmed.split(separator: "/", omittingEmptySubsequences: true).last
        .map(String.init) ?? trimmed
    let lastSegment = lastSlash.split(separator: ":", omittingEmptySubsequences: true).last
        .map(String.init) ?? lastSlash
    if lastSegment.hasSuffix(".git") {
        return String(lastSegment.dropLast(4))
    }
    return lastSegment
}

/// Parsed `(org, repo, number)` triple for a GitHub PR URL like
/// `https://github.com/<org>/<repo>/pull/<n>`. Returns `nil` for any
/// other host or shape — the caller falls back to the raw URL string.
/// Used both by the kanban PR-link label renderer and by the
/// board-local ambiguity detector that decides whether to expand
/// `repo#n` back to `org/repo#n`.
func parseGitHubPRURL(_ urlString: String) -> (org: String, repo: String, number: String)? {
    guard let url = URL(string: urlString),
          let host = url.host?.lowercased(),
          host == "github.com" || host == "www.github.com"
    else {
        return nil
    }
    let parts = url.path.split(separator: "/", omittingEmptySubsequences: true).map(String.init)
    guard parts.count == 4,
          parts[2] == "pull",
          !parts[0].isEmpty,
          !parts[1].isEmpty,
          !parts[3].isEmpty,
          parts[3].allSatisfy(\.isNumber)
    else {
        return nil
    }
    return (org: parts[0], repo: parts[1], number: parts[3])
}

/// Parse `owner/repo` from a github.com remote (HTTPS or SSH), matching
/// `git_utils::repo_slug::parse_github_owner_repo`. Used to build an origin
/// PR URL from `origin_pr_number` plus the product or task remote.
func parseGitHubOwnerRepo(_ remoteURL: String) -> (org: String, repo: String)? {
    var trimmed = remoteURL.trimmingCharacters(in: .whitespacesAndNewlines)
    while trimmed.hasSuffix("/") {
        trimmed.removeLast()
    }
    if trimmed.hasSuffix(".git") {
        trimmed = String(trimmed.dropLast(4))
    }
    guard let hostRange = trimmed.range(of: "github.com") else { return nil }
    let afterHost = trimmed[hostRange.upperBound...]
        .trimmingCharacters(in: CharacterSet(charactersIn: ":/"))
    let parts = afterHost.split(separator: "/", omittingEmptySubsequences: true).prefix(2)
    guard parts.count == 2, !parts[0].isEmpty, !parts[1].isEmpty else { return nil }
    return (org: String(parts[0]), repo: String(parts[1]))
}

/// Canonical GitHub PR URL for `number` on `repoRemoteURL`. When the remote
/// is missing or not github.com, falls back to the owner/repo of an already
/// parseable PR URL on the same item (the item's own PR, never the title).
func githubPullRequestURL(
    number: Int?,
    repoRemoteURL: String?,
    fallbackPRURL: String? = nil
) -> String? {
    guard let number, number > 0 else { return nil }
    if let remote = repoRemoteURL, let parsed = parseGitHubOwnerRepo(remote) {
        return "https://github.com/\(parsed.org)/\(parsed.repo)/pull/\(number)"
    }
    if let fallback = fallbackPRURL, let parsed = parseGitHubPRURL(fallback) {
        return "https://github.com/\(parsed.org)/\(parsed.repo)/pull/\(number)"
    }
    return nil
}

/// Resolves the origin PR URL for `task`, returning `nil` when there is no
/// origin PR number, when the origin repo cannot be determined safely, or
/// when the resolved URL points to the same PR as `task.prURL`.
///
/// When `task.originTaskShortId` is `nil` (for example a follow-up routed
/// across products, where the engine drops `origin_task_short_id` but keeps
/// `origin_pr_number`), we do not guess the repository from this item's own
/// product remote or repo override.
func resolveOriginPRURL(
    for task: WorkTask,
    originRepoRemoteURL: String? = nil,
    originPRURL: String? = nil,
    productRepoURL: String? = nil
) -> String? {
    guard let number = task.originPrNumber, number > 0 else { return nil }
    guard task.originTaskShortId != nil else { return nil }

    func nonEmptyTrimmed(_ value: String?) -> String? {
        guard let trimmed = value?.trimmingCharacters(in: .whitespacesAndNewlines),
              !trimmed.isEmpty else { return nil }
        return trimmed
    }

    let url: String?
    if let originPRURL, let parsed = parseGitHubPRURL(originPRURL) {
        url = "https://github.com/\(parsed.org)/\(parsed.repo)/pull/\(number)"
    } else if let originRepoRemoteURL = nonEmptyTrimmed(originRepoRemoteURL) {
        url = githubPullRequestURL(
            number: number,
            repoRemoteURL: originRepoRemoteURL,
            fallbackPRURL: nil
        )
    } else {
        let remote = nonEmptyTrimmed(task.repoRemoteURL) ?? nonEmptyTrimmed(productRepoURL)
        url = githubPullRequestURL(
            number: number,
            repoRemoteURL: remote,
            fallbackPRURL: task.prURL ?? task.revisionParentPrUrl
        )
    }

    guard let url, !url.isEmpty else { return nil }
    if let own = task.prURL, !own.isEmpty, sameGitHubPR(own, url) {
        return nil
    }
    return url
}

/// Footer label for an origin PR: `from repo#n` (or `from org/repo#n` when
/// the repo name is ambiguous on the board). Distinct from the item's own PR.
func originPullRequestLinkTitle(url: String, ambiguousRepoNames: Set<String>?) -> String {
    let label = pullRequestLinkLabel(for: url, ambiguousRepoNames: ambiguousRepoNames) ?? url
    return "from \(label)"
}

/// Normalized identity shared by review lookups and PR link deduplication.
enum ReviewPRIdentity: Hashable {
    case github(org: String, repo: String, number: String)
    case other(String)

    init(_ url: String) {
        if let pr = parseGitHubPRURL(url) {
            self = .github(org: pr.org.lowercased(), repo: pr.repo.lowercased(), number: pr.number)
        } else {
            self = .other(url)
        }
    }
}

/// Whether two PR URL strings identify the same GitHub pull request.
/// Compares the parsed `(org, repo, number)` triple case-insensitively
/// on org/repo so incidental formatting differences don't defeat the
/// match; falls back to exact string equality when either URL isn't a
/// parseable GitHub PR URL. Used to dedup a card's PR-link rows when
/// two different task fields (e.g. a revision's own `prURL` and its
/// `revisionParentPrUrl`) happen to resolve to the same PR.
func sameGitHubPR(_ a: String, _ b: String) -> Bool {
    ReviewPRIdentity(a) == ReviewPRIdentity(b)
}

/// Repo names (lowercased) that appear with two or more distinct orgs
/// across the supplied card set's PR URLs (including resolved origin PR
/// URLs). A name in this set means `repo#n` alone is ambiguous on the
/// current board, so the kanban must fall back to the full `org/repo#n`
/// label for that PR.
///
/// Non-GitHub PR URLs and cards without a PR URL are ignored — they
/// can never collide on a repo-name basis.
func ambiguousPRRepoNames(
    in cards: [WorkTask],
    productRepoURL: (WorkTask) -> String? = { _ in nil },
    originTask: (WorkTask) -> WorkTask? = { _ in nil }
) -> Set<String> {
    var orgsByRepo: [String: Set<String>] = [:]
    func record(_ urlString: String?) {
        guard let urlString, let parsed = parseGitHubPRURL(urlString) else { return }
        orgsByRepo[parsed.repo.lowercased(), default: []].insert(parsed.org.lowercased())
    }
    for task in cards {
        record(task.prURL)
        let origin = originTask(task)
        record(resolveOriginPRURL(
            for: task,
            originRepoRemoteURL: origin?.repoRemoteURL,
            originPRURL: origin?.prURL,
            productRepoURL: productRepoURL(task)
        ))
    }
    return Set(orgsByRepo.compactMap { $0.value.count > 1 ? $0.key : nil })
}

/// Label to display for a PR URL on a kanban card.
///
/// - Returns `nil` when `urlString` isn't a parseable GitHub PR URL —
///   the caller should fall back to the raw URL string.
/// - Returns `repo#n` when the repo name is unambiguous across the
///   supplied `ambiguousRepoNames` set (the board-local disambiguation
///   key from [[ambiguousPRRepoNames(in:)]]).
/// - Returns `org/repo#n` when the repo name *is* in that set, or when
///   the set is `nil` (caller wants the always-full form, e.g. for the
///   detail popover and the hover tooltip).
func pullRequestLinkLabel(
    for urlString: String,
    ambiguousRepoNames: Set<String>?
) -> String? {
    guard let parsed = parseGitHubPRURL(urlString) else { return nil }
    if let ambiguous = ambiguousRepoNames,
       !ambiguous.contains(parsed.repo.lowercased()) {
        return "\(parsed.repo)#\(parsed.number)"
    }
    return "\(parsed.org)/\(parsed.repo)#\(parsed.number)"
}

/// How the kanban should surface the repo for a product, derived from
/// the work item description for "macOS: kanban card repo chip" and
/// design Q7. Single-repo mode lifts one chip to the product header;
/// multi-repo mode prints a chip on every card. `none` collapses the
/// affordance — the product has no default and no card overrides, so
/// there is nothing repo-shaped to surface.
enum WorkBoardRepoMode: Equatable {
    case singleRepo(url: String)
    case multiRepo
    case none

    /// Compute the mode from the product default and the visible card
    /// set. The rule per the work item description:
    /// - Multi-repo as soon as any card carries a per-task override OR
    ///   resolved URLs differ across cards.
    /// - Single-repo when no overrides exist and a product default is
    ///   set; every card inherits the same URL.
    /// - None when neither product nor any card carries a URL.
    static func compute(
        productRepoURL: String?,
        cards: [WorkTask]
    ) -> WorkBoardRepoMode {
        let productURL = nonEmpty(productRepoURL)
        let overrides = cards.compactMap { nonEmpty($0.repoRemoteURL) }
        if overrides.isEmpty {
            if let productURL { return .singleRepo(url: productURL) }
            return .none
        }
        // Any override → multi-repo, even when overrides happen to all
        // match the product default. A user who set an explicit
        // override on a card has stated *I want this row's repo to be
        // visible*; suppressing the chip would erase that signal.
        return .multiRepo
    }

    private static func nonEmpty(_ value: String?) -> String? {
        guard let value, !value.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            return nil
        }
        return value
    }
}

/// Pure-data presentation for the kanban repo chip — short name for
/// the rendered text, full URL for the hover tooltip, and a
/// provenance string that tells the reader where the URL came from.
/// Lives outside the SwiftUI view so tests can pin chip text + tooltip
/// without spinning up a host (mirrors
/// `ProjectDesignDocAffordancePresentation`).
///
/// Per-card chips only render when the card carries information the
/// product header can't: either an explicit override of the product
/// default, or the card's own URL on a product with no default. A
/// card that simply inherits the product default never gets a chip —
/// the chip would be redundant with the header.
struct RepoChipPresentation: Equatable {
    let shortName: String
    let fullURL: String
    let provenance: Provenance

    enum Provenance: Equatable {
        /// Chip lives on the product header, identifying the product's
        /// default repo. Not used for per-card chips.
        case productDefault
        /// Card has its own `repoRemoteURL`. On a product with a
        /// default this is a true override; on a no-default product
        /// the card's URL is just the card's repo. Either way the
        /// chip is informative.
        case taskOverride
    }

    var tooltip: String {
        switch provenance {
        case .productDefault:
            return "\(fullURL)\nInherited from product"
        case .taskOverride:
            return "\(fullURL)\nRepo set on this card"
        }
    }

    var accessibilityLabel: String {
        switch provenance {
        case .productDefault:
            return "Repo \(shortName), inherited from product"
        case .taskOverride:
            return "Repo \(shortName), set on this card"
        }
    }

    /// Build a chip for one card given the parent product's default.
    /// Returns `nil` when the card has no per-row `repoRemoteURL` or when
    /// the task's repo matches the product default (case-insensitive,
    /// trimming `.git` suffix). Returns non-nil only when the task has an
    /// explicit repo that differs from the product default, or when the
    /// product has no default but the task does.
    static func forCard(
        task: WorkTask,
        productRepoURL: String?
    ) -> RepoChipPresentation? {
        guard let override = nonEmpty(task.repoRemoteURL) else {
            return nil
        }
        if let productDefault = nonEmpty(productRepoURL),
           reposEqual(override, productDefault) {
            return nil
        }
        return RepoChipPresentation(
            shortName: shortRepoName(for: override),
            fullURL: override,
            provenance: .taskOverride
        )
    }

    /// Build the chip carried on the product header in single-repo
    /// mode. Always provenance `.productDefault` — single-repo mode
    /// requires zero overrides by construction.
    static func forProductHeader(productRepoURL: String) -> RepoChipPresentation {
        RepoChipPresentation(
            shortName: shortRepoName(for: productRepoURL),
            fullURL: productRepoURL,
            provenance: .productDefault
        )
    }

    private static func nonEmpty(_ value: String?) -> String? {
        guard let value, !value.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            return nil
        }
        return value
    }

    private static func reposEqual(_ url1: String, _ url2: String) -> Bool {
        let normalize = { (url: String) in
            var normalized = url.lowercased()
            if normalized.hasSuffix(".git") {
                normalized.removeLast(4)
            }
            return normalized
        }
        return normalize(url1) == normalize(url2)
    }
}

/// Pure-data presentation for the work-item detail "Repo:" row.
/// Mirrors the CLI `boss <kind> show` Repo line so the macOS detail
/// popover and the terminal output stay in lockstep on the
/// provenance vocabulary (per Follow-up chore #12 of
/// `multi-repo-work-modeling.md`). Three states correspond to the
/// three branches of the engine's `resolve_repo_for_work_item`:
/// override on the work item, inherited from the parent product, or
/// no resolution at all (the work item cannot dispatch).
///
/// `provenanceLabel` is the parenthetical that follows the URL on
/// the CLI; the `.none` case has no URL and the label is the entire
/// line. The Swift view renders the label as a secondary-style
/// caption beneath the URL.
struct RepoOverridePresentation: Equatable {
    let resolvedURL: String?
    let provenanceLabel: String
    let provenance: Provenance

    enum Provenance: Equatable {
        case taskOverride
        case productDefault(productSlug: String)
        case none
    }

    /// Full single-line form, matching the CLI `Repo: <url>
    /// (<provenance>)` shape. Used by tests to pin the wire-shape
    /// agreement between CLI and macOS UI; the view itself renders
    /// the URL and label as separate text rows so each can carry its
    /// own style.
    var cliLine: String {
        switch provenance {
        case .taskOverride, .productDefault:
            if let url = resolvedURL { return "\(url) (\(provenanceLabel))" }
            return provenanceLabel
        case .none:
            return provenanceLabel
        }
    }

    /// Build the presentation for one work item given its parent
    /// product (or `nil` when the product can't be resolved — e.g. a
    /// snapshot in flight). When the product is unavailable, we can
    /// only honour the override; an empty override collapses to the
    /// "cannot dispatch" state so the row never silently looks
    /// inherited from a product that isn't there.
    static func resolve(
        task: WorkTask,
        product: WorkProduct?
    ) -> RepoOverridePresentation {
        if let override = nonEmpty(task.repoRemoteURL) {
            return RepoOverridePresentation(
                resolvedURL: override,
                provenanceLabel: "override on this work item",
                provenance: .taskOverride
            )
        }
        if let product, let inherited = nonEmpty(product.repoRemoteURL) {
            return RepoOverridePresentation(
                resolvedURL: inherited,
                provenanceLabel: "inherited from product `\(product.slug)`",
                provenance: .productDefault(productSlug: product.slug)
            )
        }
        return RepoOverridePresentation(
            resolvedURL: nil,
            provenanceLabel: "(none — work item cannot dispatch)",
            provenance: .none
        )
    }

    private static func nonEmpty(_ value: String?) -> String? {
        guard let value, !value.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            return nil
        }
        return value
    }
}

/// Presentation model for the kanban card's upstream-link affordance.
/// Derived from `WorkTask.externalRef`; `nil` when no external ref is present.
///
/// Three states map to three visual treatments:
/// - `externalRef == nil` → `forTask` returns `nil` (no affordance)
/// - `externalRef.unboundAt == nil` → bound; label in accent color, opens URL
/// - `externalRef.unboundAt != nil` → stale; label dimmed/strikethrough, still opens URL
struct ExternalRefLinkPresentation: Equatable {
    /// Short label rendered on the card, e.g. `↗ #560`.
    let label: String
    /// Canonical browser URL to open on click.
    let url: String
    /// Hover tooltip text.
    let tooltip: String
    /// True when the upstream binding was cleared (`unboundAt` is set).
    let isStale: Bool

    /// Derive the presentation for a task. Returns `nil` when the task has no
    /// external ref — callers use this to suppress the affordance entirely.
    static func forTask(_ task: WorkTask) -> ExternalRefLinkPresentation? {
        guard let ref = task.externalRef else { return nil }
        let stale = ref.unboundAt != nil
        let label = issueLabel(from: ref.canonicalID)
        var tooltip = ref.canonicalID
        if stale {
            tooltip += "\nUpstream binding cleared"
        } else if let syncedAt = ref.syncedAt {
            tooltip += "\nLast synced: \(FriendlyDate.format(syncedAt) ?? "time unavailable")"
        }
        return ExternalRefLinkPresentation(label: label, url: ref.webURL, tooltip: tooltip, isStale: stale)
    }

    /// Extracts a short display label from a canonical ID. For GitHub
    /// (`"spinyfin/mono#560"`) this yields `"↗ #560"`. Any canonical ID
    /// without a `#` fragment falls back to `"↗ <canonical_id>"`.
    static func issueLabel(from canonicalID: String) -> String {
        if let hashIdx = canonicalID.lastIndex(of: "#") {
            let fragment = String(canonicalID[hashIdx...])
            return "↗ \(fragment)"
        }
        return "↗ \(canonicalID)"
    }
}

// ===========================================================================
// Pause-only forced dispatch — mirrors `boss_protocol::DispatchAdmission`
// and friends. See
// `tools/boss/docs/designs/operator-forced-dispatch-while-dispatch-is-paused.md`.
// ===========================================================================

/// One non-overridable reason dispatch would currently refuse for,
/// independent of the dispatch pause. `code` is one of the
/// `ADMISSION_BLOCKER_*` constants on the Rust side (e.g.
/// `"interactive_concurrency_cap"`, `"unmet_dependency"`).
struct DispatchAdmissionBlocker: Codable, Hashable, Identifiable {
    let code: String
    let message: String

    var id: String { code }
}

/// Blocker codes an explicit start (forced or not) has always bypassed —
/// reported for transparency, never a reason to bounce a drag back.
/// Mirrors `INFORMATIONAL_ONLY_BLOCKER_CODES` in
/// `coordinator/dispatch_admission.rs`.
let dispatchAdmissionInformationalOnlyBlockerCodes: Set<String> = [
    "churn_guard_parked", "autostart_disabled", "deliberate_parked",
]

/// Snapshot of the global dispatch pause, as `EvaluateDispatchAdmission`
/// reports it. `pausedSinceEpochS` doubles as the pause's "generation":
/// echoed back on a confirmed override so the engine can detect a pause
/// that changed between preview and confirmation.
struct DispatchPauseSnapshot: Codable, Hashable {
    var active: Bool
    var origin: String?
    var reason: String?
    var pausedSinceEpochS: UInt64?
    var overridable: Bool

    enum CodingKeys: String, CodingKey {
        case active
        case origin
        case reason
        case pausedSinceEpochS = "paused_since_epoch_s"
        case overridable
    }
}

/// Read-only answer to "would this work item dispatch right now, and if
/// not, why not?" — the reply to `EvaluateDispatchAdmission`.
struct DispatchAdmission: Codable, Hashable {
    var workItemID: String
    var wouldDispatch: Bool
    var pause: DispatchPauseSnapshot
    var blockers: [DispatchAdmissionBlocker]

    enum CodingKeys: String, CodingKey {
        case workItemID = "work_item_id"
        case wouldDispatch = "would_dispatch"
        case pause
        case blockers
    }

    /// Blockers that actually refuse dispatch even with force — everything
    /// except the informational-only codes. Mirrors
    /// `pause_bypass_decision`'s own filter on the engine side.
    var hardBlockers: [DispatchAdmissionBlocker] {
        blockers.filter { !dispatchAdmissionInformationalOnlyBlockerCodes.contains($0.code) }
    }
}

extension EngineClient {
    /// Repository suggestions are an on-demand history consumer, separate
    /// from the board. Decode only their URL strings, never historical cards.
    static func repositoryURLs(in payload: [String: Any]) -> [String] {
        let product = payload["product"] as? [String: Any] ?? [:]
        let rows = (payload["tasks"] as? [[String: Any]] ?? []) + (payload["chores"] as? [[String: Any]] ?? [])
        let sorted = rows.sorted { ($0["updated_at"] as? String ?? "") > ($1["updated_at"] as? String ?? "") }
        var seen: Set<String> = []
        return ([product] + sorted).compactMap {
            guard let url = ($0["repo_remote_url"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines),
                  !url.isEmpty, seen.insert(url).inserted else { return nil }
            return url
        }
    }
}

/// These exact calendar boundaries are sent to the engine and used locally.
/// In particular, calendar days across DST are not assumed to be 86,400 seconds.
struct WorkDoneSelection: Equatable, Sendable {
    struct Bucket: Equatable, Sendable {
        let id: String
        let title: String
        let start: Date?
        let end: Date?
        var defaultExpanded: Bool { id == "today" }
        var wire: [String: Any] {
            var result: [String: Any] = ["id": id]
            if let start { result["start_epoch_secs"] = Int64(start.timeIntervalSince1970) }
            if let end { result["end_epoch_secs"] = Int64(end.timeIntervalSince1970) }
            return result
        }
    }

    var expanded: Set<String>
    let buckets: [Bucket]
    /// Ask the engine for the root of every visible revision (navigator rows
    /// are per family).
    var visibleRevisionRoots = false

    init(now: Date = Date(), calendar: Calendar = .current, expanded: Set<String>? = nil) {
        let today = calendar.startOfDay(for: now)
        func day(_ offset: Int) -> Date { calendar.date(byAdding: .day, value: offset, to: today)! }
        let sinceStart = (calendar.component(.weekday, from: today) - calendar.firstWeekday + 7) % 7
        var buckets = [Bucket(id: "today", title: "Today", start: today, end: nil),
                       Bucket(id: "yesterday", title: "Yesterday", start: day(-1), end: today)]
        if sinceStart >= 2 {
            for ago in 2...sinceStart {
                buckets.append(Bucket(id: "weekday-\(ago)", title: FriendlyDate.weekdayName(day(-ago), calendar: calendar),
                                      start: day(-ago), end: day(1 - ago)))
            }
        }
        buckets.append(Bucket(id: "last-week", title: "Last Week", start: day(-sinceStart - 7),
                              end: min(day(-sinceStart), day(-1))))
        buckets.append(Bucket(id: "earlier", title: "Earlier", start: nil, end: day(-sinceStart - 7)))
        self.buckets = buckets
        self.expanded = expanded ?? Set((["merging"] + buckets.map(\.id)).filter {
            WorkBoardSectionCollapse.isExpanded(sectionID: "done-\($0)", defaultExpanded: $0 == "today" || $0 == "merging")
        })
    }

    var wire: [String: Any] {
        var result: [String: Any] = ["expanded_buckets": expanded.sorted(), "recency_buckets": buckets.map(\.wire)]
        if visibleRevisionRoots { result["visible_revision_roots"] = true }
        return result
    }

    func needsBoundaryRefresh(now: Date = Date(), calendar: Calendar = .current) -> Bool {
        let today = calendar.startOfDay(for: now)
        let days = (calendar.component(.weekday, from: today) - calendar.firstWeekday + 7) % 7
        return buckets.first?.start != today
            || buckets.last?.end != calendar.date(byAdding: .day, value: -days - 7, to: today)
    }

    func bucket(for date: Date?) -> String {
        guard let date else { return "earlier" }
        return buckets.first { ($0.start == nil || date >= $0.start!) && ($0.end == nil || date < $0.end!) }?.id ?? "earlier"
    }
}

struct WorkDoneScopeCounts: Equatable, Sendable {
    let chores: Int
    let productTasks: Int
    let projects: [String: Int]
    let parkedProjects: [String: Int]
    let parkedProduct: Int
    let parkedChores: Int

    init(_ wire: [String: Any]) {
        chores = wire["chore_count"] as? Int ?? 0
        productTasks = wire["product_task_count"] as? Int ?? 0
        projects = wire["project_counts"] as? [String: Int] ?? [:]
        parkedProjects = wire["parked_project_counts"] as? [String: Int] ?? [:]
        parkedProduct = wire["parked_product_count"] as? Int ?? 0
        parkedChores = wire["parked_chore_count"] as? Int ?? 0
    }
}

struct WorkDoneSummary: Equatable, Sendable {
    let id: String
    let expanded: Bool
    let total: Int
    let counts: WorkDoneScopeCounts
    let blockedCounts: WorkDoneScopeCounts
    var parkedProduct: Int { counts.parkedProduct }
    var parkedProjects: [String: Int] { counts.parkedProjects }
    struct QueueNotice: Equatable, Sendable {
        let id: String
        let projectID: String?
        let chore: Bool
        let parked: Bool
        let blocked: Bool
        let order: Int64
        let state: String
        var banner: String? {
            MergeQueueDetail(position: nil, state: nil, enqueuedAt: nil,
                             sectionOrder: order, source: "trunk", queueState: state).queueStateBanner
        }
    }
    let queueNotices: [QueueNotice]

    init?(_ wire: [String: Any]) {
        guard let id = wire["id"] as? String, let expanded = wire["expanded"] as? Bool,
              let total = wire["total_count"] as? Int else { return nil }
        self.id = id
        self.expanded = expanded
        self.total = total
        counts = WorkDoneScopeCounts(wire)
        blockedCounts = WorkDoneScopeCounts(wire["blocked_counts"] as? [String: Any] ?? [:])
        queueNotices = (wire["queue_notices"] as? [String: [String: Any]] ?? [:]).compactMap { id, row in
            guard let state = row["queue_state"] as? String else { return nil }
            return QueueNotice(id: id, projectID: row["project_id"] as? String,
                               chore: row["chore"] as? Bool ?? false, parked: row["parked"] as? Bool ?? false,
                               blocked: row["blocked"] as? Bool ?? false,
                               order: row["section_order"] as? Int64 ?? .max, state: state)
        }.sorted { $0.order == $1.order ? $0.id < $1.id : $0.order < $1.order }
    }
}

struct WorkDoneMetadata {
    var selection: WorkDoneSelection?
    var summaries: [WorkDoneSummary] = []
    var references: [WorkTask] = []
    var countsOnly = false
    var deltaSequence: UInt64?
    var deltaBaseSequence: UInt64?
    var repositoryURLs: [String]?
    /// Ids of the work items a `work_tree_update` delta changed; `nil` for a
    /// full snapshot, which carries no such information.
    var changedItemIDs: Set<String>?
}

/// Requests can originate on the decode queue during delta recovery.
final class WorkDoneRequests: Sendable {
    struct State {
        var fullHistory: Set<String> = []
        var pagedHistory: Set<String> = []
        var pinned: [String: Set<String>] = [:]
        var selections: [String: WorkDoneSelection] = [:]
        var requests: [String: (selection: WorkDoneSelection, issued: Date)] = [:]
        var repositoryRequests: Set<String> = []
    }
    private let state = OSAllocatedUnfairLock(initialState: State())

    func pin(_ bucket: String, productID: String, expanded: Bool) {
        state.withLock {
            if expanded { $0.pinned[productID, default: []].insert(bucket) }
            else { $0.pinned[productID]?.remove(bucket) }
        }
    }

    func isPinned(_ bucket: String, productID: String) -> Bool {
        state.withLock { $0.pinned[productID]?.contains(bucket) == true }
    }

    func coversPinnedBuckets(_ selection: WorkDoneSelection, productID: String) -> Bool {
        state.withLock { ($0.pinned[productID] ?? []).isSubset(of: selection.expanded) }
    }

    func setFullHistory(_ full: Bool, productID: String) {
        state.withLock {
            if full { $0.fullHistory.insert(productID) } else { $0.fullHistory.remove(productID) }
        }
    }

    func setPagedHistory(_ paged: Bool, productID: String) {
        state.withLock {
            if paged { $0.pagedHistory.insert(productID) } else { $0.pagedHistory.remove(productID) }
        }
    }

    func selection(productID: String, requestID: String, repositoryHistory: Bool = false) -> WorkDoneSelection {
        state.withLock {
            var selection = WorkDoneSelection()
            selection.expanded.formUnion($0.pinned[productID] ?? [])
            if $0.pagedHistory.contains(productID) {
                // Completed rows come from the page resource. Saved Kanban
                // expansions must not enlarge the navigator's live snapshot.
                selection.expanded = ["merging"]
                selection.visibleRevisionRoots = true
            }
            if repositoryHistory || $0.fullHistory.contains(productID) {
                selection.expanded = Set(selection.buckets.map(\.id) + ["merging"])
            }
            if !repositoryHistory { $0.selections[productID] = selection }
            // Only outstanding requests need their boundary definition retained.
            let now = Date()
            $0.requests = $0.requests.filter { now.timeIntervalSince($0.value.issued) < 300 }
            $0.repositoryRequests.formIntersection($0.requests.keys)
            if repositoryHistory { $0.repositoryRequests.insert(requestID) }
            $0.requests[requestID] = (selection, now)
            return selection
        }
    }

    func takeRepositoryRequest(_ requestID: String?) -> Bool {
        guard let requestID else { return false }
        return state.withLock { $0.repositoryRequests.remove(requestID) != nil }
    }

    func take(requestID: String?) -> WorkDoneSelection? {
        guard let requestID else { return nil }
        return state.withLock { $0.requests.removeValue(forKey: requestID)?.selection }
    }

    func current(productID: String) -> WorkDoneSelection? {
        state.withLock { $0.selections[productID] }
    }
}

/// Survives unrelated layout invalidations. Dates and sorting change only
/// when the visible Done rows or the authoritative day boundaries change.
@MainActor
final class WorkDoneSectionCache {
    private var previous: [WorkTask] = []
    private var boundaries: [WorkDoneSelection.Bucket] = []
    private var sections: [WorkBoardSection] = []
    private var dates: [String: (stamp: String, date: Date?, merging: Bool, bucket: String)] = [:]
    private var sortedIDs: [String: [String]] = [:]
    private var mergingBanner: String?
    private(set) var rebuildCount = 0
    private(set) var classificationCount = 0
    private(set) var sortCount = 0

    nonisolated static func parseDate(_ stamp: String) -> Date? {
        let trimmed = stamp.trimmingCharacters(in: .whitespacesAndNewlines)
        let parsed = AutomationTime.parse(trimmed) ?? AutomationTime.parse(
            trimmed.replacingOccurrences(of: " ", with: "T") + "Z"
        )
        return parsed.map { Date(timeIntervalSince1970: floor($0.timeIntervalSince1970)) }
    }

    func bucket(for task: WorkTask, selection: WorkDoneSelection) -> String {
        task.isInMergingSection ? "merging" : selection.bucket(for: Self.parseDate(task.completedAt ?? task.updatedAt))
    }

    func sections(items: [WorkTask], selection: WorkDoneSelection) -> [WorkBoardSection] {
        if previous == items && boundaries == selection.buckets { return sections }
        rebuildCount += 1
        let boundaryChanged = boundaries != selection.buckets
        let oldRows = Dictionary(uniqueKeysWithValues: previous.map { ($0.id, $0) })
        let rows = Dictionary(uniqueKeysWithValues: items.map { ($0.id, $0) })
        previous = items
        boundaries = selection.buckets
        var dirty: Set<String> = []
        for (id, entry) in dates where rows[id] == nil {
            dirty.insert(entry.bucket)
            dates.removeValue(forKey: id)
        }
        var groups: [String: [String]] = [:]
        for task in items {
            let stamp = task.completedAt ?? task.updatedAt
            let old = dates[task.id]
            if boundaryChanged || old?.stamp != stamp || old?.merging != task.isInMergingSection {
                if let old { dirty.insert(old.bucket) }
                let date = old?.stamp == stamp ? old?.date : Self.parseDate(stamp)
                let bucket = task.isInMergingSection ? "merging" : selection.bucket(for: date)
                classificationCount += 1
                dates[task.id] = (stamp, date, task.isInMergingSection, bucket)
                dirty.insert(bucket)
            }
            let bucket = dates[task.id]!.bucket
            groups[bucket, default: []].append(task.id)
            if bucket == "merging", oldRows[task.id]?.mergeQueueDetail != task.mergeQueueDetail { dirty.insert(bucket) }
        }
        for bucket in dirty {
            sortCount += 1
            let ids = groups[bucket] ?? []
            if bucket == "merging" {
                let section = ChatViewModel.mergingSection(items: ids.compactMap { rows[$0] })
                sortedIDs[bucket] = section?.items.map(\.id) ?? []
                mergingBanner = section?.queueBannerText
            } else {
                sortedIDs[bucket] = ids.sorted {
                    doneDateSort(
                        lhsDate: dates[$0]?.date ?? .distantPast, lhsID: $0,
                        rhsDate: dates[$1]?.date ?? .distantPast, rhsID: $1
                    )
                }
            }
        }
        sections = []
        if let ids = sortedIDs["merging"], !ids.isEmpty {
            sections.append(WorkBoardSection(id: "done-merging", title: "Merging", items: ids.compactMap { rows[$0] },
                                             isCollapsible: true, defaultExpanded: true, groupKey: .merging,
                                             queueBannerText: mergingBanner))
        }
        sections += selection.buckets.compactMap { bucket in
            guard let ids = sortedIDs[bucket.id], !ids.isEmpty else { return nil }
            return WorkBoardSection(id: "done-\(bucket.id)", title: bucket.title, items: ids.compactMap { rows[$0] },
                                    isCollapsible: true, defaultExpanded: bucket.defaultExpanded, groupKey: .completed)
        }
        return sections
    }
}
