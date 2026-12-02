import CryptoKit
import Foundation

struct PhoneCaptureJournal: Codable, Sendable {
    private static let metadataFile = "capture.json"
    private static let audioFile = "audio.pcm"
    private static let fileProtection = FileProtectionType.completeUntilFirstUserAuthentication
    private static let writeOptions: Data.WritingOptions = [.atomic, .completeFileProtectionUntilFirstUserAuthentication]
    private static let watchIntakeLock = NSLock()
    static let defaultRoot = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
        .appending(path: "unfinished-recordings", directoryHint: .isDirectory)

    enum WatchSource: String, Codable, Sendable {
        case aac = "watch.aac"
        case wave = "watch.wav"
    }

    let id: UUID
    let recordedAtUtcMs: Int64
    var bookmarkOffsetsMs: [Int64] = []
    var watchSource: WatchSource? = nil
    var watchDurationMs: Int64? = nil
    var requiresWatchReceipt: Bool? = nil

    /// Returns nil for a transfer already accepted, even after the journal moves to the outbox.
    static func receiveWatch(
        source: URL, format: WatchSource, recordedAtUtcMs: Int64, durationMs: Int64? = nil,
        deliveryID: UUID? = nil, root: URL = defaultRoot
    ) throws -> Self? {
        try watchIntakeLock.withLock {
            let journal = Self(
                id: deliveryID ?? UUID(), recordedAtUtcMs: recordedAtUtcMs, watchSource: format,
                watchDurationMs: durationMs, requiresWatchReceipt: deliveryID == nil ? nil : true
            )
            if deliveryID != nil, try journal.hasWatchReceipt(under: root) { return nil }
            let directory = journal.directory(under: root)
            let files = FileManager.default
            if files.fileExists(atPath: directory.path) {
                let saved = try load(from: directory)
                guard saved.requiresWatchReceipt == true else { throw CaptureError.unsupportedFormat }
                try saved.writeWatchReceipt(under: root)
                return saved
            }
            try journal.prepareRoot(root)
            let staged = root.appending(path: ".incoming-\(journal.id.uuidString)", directoryHint: .isDirectory)
            if files.fileExists(atPath: staged.path) { try files.removeItem(at: staged) }
            try files.createDirectory(
                at: staged, withIntermediateDirectories: false, attributes: [.protectionKey: fileProtection]
            )
            defer { try? files.removeItem(at: staged) }
            try journal.writeMetadata(in: staged)
            try validateWatchAudio(at: source)
            let audio = staged.appending(path: format.rawValue)
            try files.moveItem(at: source, to: audio)
            try files.setAttributes([.protectionKey: fileProtection], ofItemAtPath: audio.path)
            try files.moveItem(at: staged, to: directory)
            if deliveryID != nil { try journal.writeWatchReceipt(under: root) }
            return journal
        }
    }

    /// No Watch journal can leave recovery until its receipt survives that handoff.
    func confirmWatchIntake(under root: URL) throws {
        guard requiresWatchReceipt == true else { return }
        try Self.watchIntakeLock.withLock {
            if try !hasWatchReceipt(under: root) { try writeWatchReceipt(under: root) }
        }
    }

    private func receiptURL(under root: URL) -> URL {
        root.appending(path: ".watch-receipts", directoryHint: .isDirectory).appending(path: id.uuidString)
    }

    private func hasWatchReceipt(under root: URL) throws -> Bool {
        do {
            let values = try receiptURL(under: root).resourceValues(forKeys: [.isRegularFileKey, .isSymbolicLinkKey])
            return values.isRegularFile == true && values.isSymbolicLink == false
        } catch let error as CocoaError where error.code == .fileReadNoSuchFile {
            return false
        }
    }

    private func writeWatchReceipt(under root: URL) throws {
        guard let watchSource else { throw CaptureError.unsupportedFormat }
        try Self.validateWatchAudio(at: directory(under: root).appending(path: watchSource.rawValue))
        let receipt = receiptURL(under: root)
        try FileManager.default.createDirectory(
            at: receipt.deletingLastPathComponent(), withIntermediateDirectories: true,
            attributes: [.protectionKey: Self.fileProtection]
        )
        try Data().write(to: receipt, options: Self.writeOptions)
    }

    private static func validateWatchAudio(at url: URL) throws {
        let values = try url.resourceValues(forKeys: [.isRegularFileKey, .isSymbolicLinkKey, .fileSizeKey])
        guard values.isRegularFile == true, values.isSymbolicLink == false, let size = values.fileSize, size > 0
        else { throw CaptureError.unsupportedFormat }
    }

    func directory(under root: URL) -> URL {
        root.appending(path: id.uuidString, directoryHint: .isDirectory)
    }

    func audioURL(under root: URL) -> URL {
        directory(under: root).appending(path: Self.audioFile)
    }

    func begin(under root: URL) throws {
        let files = FileManager.default
        try prepareRoot(root)
        let folder = directory(under: root)
        try files.createDirectory(at: folder, withIntermediateDirectories: false, attributes: [.protectionKey: Self.fileProtection])
        do {
            try save(under: root)
            guard files.createFile(atPath: audioURL(under: root).path, contents: nil, attributes: [.protectionKey: Self.fileProtection]) else {
                throw CaptureError.writeFailed
            }
        } catch {
            try? files.removeItem(at: folder)
            throw error
        }
    }

    private func prepareRoot(_ root: URL) throws {
        try FileManager.default.createDirectory(
            at: root, withIntermediateDirectories: true, attributes: [.protectionKey: Self.fileProtection]
        )
        var backup = URLResourceValues()
        backup.isExcludedFromBackup = true
        var excluded = root
        try excluded.setResourceValues(backup)
    }

    func save(under root: URL) throws {
        try writeMetadata(in: directory(under: root))
    }

    private func writeMetadata(in directory: URL) throws {
        try JSONEncoder().encode(self).write(to: directory.appending(path: Self.metadataFile), options: Self.writeOptions)
    }

    static func pending(under root: URL) throws -> [URL] {
        let keys: Set<URLResourceKey> = [.isDirectoryKey, .isSymbolicLinkKey]
        let folders: [URL]
        do {
            folders = try FileManager.default.contentsOfDirectory(at: root, includingPropertiesForKeys: Array(keys))
        } catch let error as CocoaError where error.code == .fileReadNoSuchFile {
            return []
        }
        return try folders.filter { url in
            guard UUID(uuidString: url.lastPathComponent) != nil else { return false }
            do {
                let values = try url.resourceValues(forKeys: keys)
                guard values.isDirectory == true, values.isSymbolicLink == false else { return false }
                _ = try url.appending(path: metadataFile).resourceValues(forKeys: [.isRegularFileKey])
                return true
            } catch let error as CocoaError where error.code == .fileReadNoSuchFile {
                return false
            }
        }
    }

    static func load(from directory: URL) throws -> Self {
        let file = directory.appending(path: metadataFile)
        let metadata = try file.resourceValues(forKeys: [.isRegularFileKey, .isSymbolicLinkKey, .fileSizeKey])
        guard metadata.isRegularFile == true, metadata.isSymbolicLink == false,
              let bytes = metadata.fileSize, bytes <= 1_048_576
        else { throw CaptureError.unsupportedFormat }
        let capture = try JSONDecoder().decode(Self.self, from: Data(contentsOf: file))
        guard capture.id.uuidString == directory.lastPathComponent else { throw CaptureError.unsupportedFormat }
        return capture
    }

    func recoverAudio(under root: URL) throws -> CapturedAudio? {
        if let watchSource {
            return try transcodeToCaptureFormat(
                source: directory(under: root).appending(path: watchSource.rawValue),
                destination: audioURL(under: root)
            )
        }
        let url = audioURL(under: root)
        let metadata: URLResourceValues
        do {
            metadata = try url.resourceValues(forKeys: [.isRegularFileKey, .isSymbolicLinkKey, .fileSizeKey])
        } catch let error as CocoaError where error.code == .fileReadNoSuchFile {
            return nil
        }
        guard metadata.isRegularFile == true, metadata.isSymbolicLink == false, let byteCount = metadata.fileSize else {
            throw CaptureError.unsupportedFormat
        }
        let frameSize = RecordingAudioFormat.bytesPerFrame * RecordingAudioFormat.channels
        let length = byteCount - byteCount % frameSize
        guard length > 0 else { return nil }
        guard length <= Int(UInt32.max) - 36 else { throw CaptureError.unsupportedFormat }
        let file = try length == byteCount ? FileHandle(forReadingFrom: url) : FileHandle(forUpdating: url)
        defer { try? file.close() }
        if length != byteCount {
            try file.truncate(atOffset: UInt64(length))
            try file.seek(toOffset: 0)
        }
        var digest = SHA256()
        var remaining = length
        while remaining > 0 {
            guard let bytes = try file.read(upToCount: min(remaining, 64 * 1024)), !bytes.isEmpty else {
                throw CaptureError.writeFailed
            }
            digest.update(data: bytes)
            remaining -= bytes.count
        }
        return CapturedAudio(url: url, byteLength: length, sha256: Base64URL.encode(Data(digest.finalize())),
                             durationMs: Int64(length / frameSize) * 1000 / Int64(RecordingAudioFormat.sampleRateHz))
    }
}
