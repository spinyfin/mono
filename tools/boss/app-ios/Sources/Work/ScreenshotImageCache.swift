import Foundation

/// Bounded in-memory cache for screenshot bytes fetched from the engine.
///
/// The cost limit bounds retained compressed data; decoded thumbnails are
/// downsampled separately. NSCache also evicts under memory pressure.
final class ScreenshotImageCache: NSObject, NSCacheDelegate, @unchecked Sendable {
    static let shared = ScreenshotImageCache()

    private final class Entry: NSObject {
        let key: String
        let data: Data

        init(key: String, data: Data) {
            self.key = key
            self.data = data
        }
    }

    private let cache = NSCache<NSString, Entry>()
    private let lock = NSLock()
    private var keys = Set<String>()

    let totalCostLimit: Int
    let countLimit: Int

    init(totalCostLimit: Int = 64 * 1024 * 1024, countLimit: Int = 96) {
        self.totalCostLimit = totalCostLimit
        self.countLimit = countLimit
        super.init()
        cache.totalCostLimit = totalCostLimit
        cache.countLimit = countLimit
        cache.delegate = self
    }

    func data(for key: String) -> Data? {
        cache.object(forKey: key as NSString)?.data
    }

    func insert(_ data: Data, for key: String) {
        guard !data.isEmpty else { return }
        lock.lock()
        keys.insert(key)
        lock.unlock()
        cache.setObject(Entry(key: key, data: data), forKey: key as NSString, cost: data.count)
    }

    func removeAll() {
        lock.lock()
        keys.removeAll()
        lock.unlock()
        cache.removeAllObjects()
    }

    var storedCount: Int {
        lock.lock()
        defer { lock.unlock() }
        return keys.count
    }

    func cache(_ cache: NSCache<AnyObject, AnyObject>, willEvictObject obj: Any) {
        guard let entry = obj as? Entry else { return }
        lock.lock()
        keys.remove(entry.key)
        lock.unlock()
    }
}