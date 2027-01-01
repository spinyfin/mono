import Darwin
import Foundation

enum RunbookPersistenceBackend: Sendable {
    case inMemory
    case file(URL)

    static func defaultInteractiveBackend() -> RunbookPersistenceBackend {
        let base: URL
        if let home = ProcessInfo.processInfo.environment["HOME"], !home.isEmpty {
            base = URL(fileURLWithPath: home, isDirectory: true)
                .appendingPathComponent("Library/Application Support", isDirectory: true)
        } else {
            base = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask).first
                ?? FileManager.default.temporaryDirectory
        }
        // Strictly isolated directory; never reads or writes ~/Library/Application Support/Boss/.
        let directory = base.appendingPathComponent("RunbookPrototype", isDirectory: true)
        return .file(directory.appendingPathComponent("state-v1.json"))
    }
}

struct RunbookPersistence: Sendable {
    let backend: RunbookPersistenceBackend

    func load() -> PersistedPrototypeSnapshot? {
        switch backend {
        case .inMemory:
            return nil
        case .file(let url):
            guard let data = try? Data(contentsOf: url) else { return nil }
            let decoder = JSONDecoder()
            guard let snapshot = try? decoder.decode(PersistedPrototypeSnapshot.self, from: data),
                  snapshot.schemaVersion == PersistedPrototypeSnapshot.currentSchemaVersion else {
                return nil
            }
            return snapshot
        }
    }

    func save(_ snapshot: PersistedPrototypeSnapshot) {
        switch backend {
        case .inMemory:
            return
        case .file(let url):
            do {
                let folder = url.deletingLastPathComponent()
                try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
                let encoder = JSONEncoder()
                encoder.outputFormatting = [.prettyPrinted, .sortedKeys]
                let data = try encoder.encode(snapshot)
                // Same-directory temp file + POSIX rename avoids Foundation's `.atomic`
                // NSItemReplacementDirectory lookup in /var/folders under Seatbelt sandboxes.
                let tmpURL = folder.appendingPathComponent(".\(url.lastPathComponent).tmp-\(UUID().uuidString)")
                try data.write(to: tmpURL)
                if Darwin.rename(tmpURL.path, url.path) != 0 {
                    try? FileManager.default.removeItem(at: tmpURL)
                }
            } catch {
                // Non-fatal in an interactive UI prototype.
            }
        }
    }

    func reset() {
        switch backend {
        case .inMemory:
            return
        case .file(let url):
            try? FileManager.default.removeItem(at: url)
        }
    }
}
