import Foundation

/// On-disk copy of unsent coordinator composer text so an operator-driven
/// `exit(0)` (the `bossctl update` restart) does not drop it.
///
/// Attachments are omitted: they are in-memory image data and may not fit
/// the crash-floor JSON. Restore runs once at attach and consumes the file.
struct CoordinatorChatDraftRecord: Codable, Equatable {
    var text: String
    var savedAt: Date
}

enum CoordinatorChatDraftStore {
    static func fileURL(
        environment: [String: String] = ProcessInfo.processInfo.environment,
        isIsolated: Bool = BossEnginePaths.isIsolatedInstance,
        fileManager: FileManager = .default
    ) -> URL {
        if isIsolated, let sock = environment["BOSS_SOCKET_PATH"], !sock.isEmpty {
            return URL(fileURLWithPath: sock)
                .deletingLastPathComponent()
                .appendingPathComponent("coordinator-chat-draft.json")
        }
        let appSupport = fileManager
            .urls(for: .applicationSupportDirectory, in: .userDomainMask)
            .first
            ?? URL(fileURLWithPath: NSHomeDirectory()).appendingPathComponent("Library/Application Support")
        return appSupport.appendingPathComponent("Boss/coordinator-chat-draft.json")
    }

    /// `false` when the draft on disk does not reflect `text`.
    @discardableResult
    static func save(
        text: String,
        to url: URL? = nil,
        now: Date = Date(),
        fileManager: FileManager = .default
    ) -> Bool {
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        let destination = url ?? fileURL()
        if trimmed.isEmpty {
            guard fileManager.fileExists(atPath: destination.path) else { return true }
            return (try? fileManager.removeItem(at: destination)) != nil
        }
        let record = CoordinatorChatDraftRecord(text: trimmed, savedAt: now)
        let encoder = JSONEncoder()
        encoder.dateEncodingStrategy = .iso8601
        do {
            let data = try encoder.encode(record)
            try fileManager.createDirectory(
                at: destination.deletingLastPathComponent(),
                withIntermediateDirectories: true
            )
            try data.write(to: destination, options: .atomic)
            return true
        } catch {
            return false
        }
    }

    /// Load and delete the persisted draft. Empty or missing files are a no-op.
    @MainActor
    @discardableResult
    static func restore(
        into draft: CoordinatorChatDraft,
        from url: URL? = nil,
        fileManager: FileManager = .default
    ) -> String? {
        let source = url ?? fileURL()
        let decoder = JSONDecoder()
        decoder.dateDecodingStrategy = .iso8601
        guard let data = try? Data(contentsOf: source),
              let record = try? decoder.decode(CoordinatorChatDraftRecord.self, from: data)
        else {
            return nil
        }
        try? fileManager.removeItem(at: source)
        guard !record.text.isEmpty else { return nil }
        if draft.text.isEmpty {
            draft.text = record.text
        }
        return record.text
    }
}
