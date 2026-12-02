import Foundation
import WatchConnectivity

struct WatchRecordingAttempt: Equatable, Sendable {
    private static let captureKey = "watch_capture_id"
    private static let attemptKey = "watch_attempt_id"

    let captureID: UUID
    let attemptID: UUID

    init(captureID: UUID, attemptID: UUID = UUID()) {
        self.captureID = captureID
        self.attemptID = attemptID
    }

    static func read<Value>(_ values: [String: Value]) throws -> Self? {
        guard values[captureKey] != nil || values[attemptKey] != nil else { return nil }
        guard let capture = values[captureKey] as? String, let captureID = UUID(uuidString: capture),
              let attempt = values[attemptKey] as? String, let attemptID = UUID(uuidString: attempt)
        else { throw CocoaError(.fileReadCorruptFile) }
        return Self(captureID: captureID, attemptID: attemptID)
    }

    var fields: [String: String] {
        [Self.captureKey: captureID.uuidString, Self.attemptKey: attemptID.uuidString]
    }
}

struct WatchRecordingReceipt: Sendable {
    enum Outcome: String, Sendable {
        case arrived, intakeFailed
    }

    private static let outcomeKey = "watch_recording_receipt"
    let attempt: WatchRecordingAttempt
    let outcome: Outcome

    init(attempt: WatchRecordingAttempt, outcome: Outcome) {
        self.attempt = attempt
        self.outcome = outcome
    }

    init?<Value>(userInfo: [String: Value]) {
        guard let raw = userInfo[Self.outcomeKey] as? String, let outcome = Outcome(rawValue: raw),
              let attempt = try? WatchRecordingAttempt.read(userInfo)
        else { return nil }
        self.init(attempt: attempt, outcome: outcome)
    }

    var userInfo: [String: String] {
        var fields = attempt.fields
        fields[Self.outcomeKey] = outcome.rawValue
        return fields
    }
}

extension WCSession {
    func sendWatchRecording(_ recording: WatchRecording, attempt: WatchRecordingAttempt, at url: URL) {
        var metadata = attempt.fields.mapValues { $0 as Any }
        metadata["recorded_at_utc_ms"] = NSNumber(value: recording.recordedAtUtcMs)
        metadata["duration_ms"] = recording.durationMs.map(NSNumber.init(value:))
        metadata["audio_codec"] = "aac_adts"
        transferFile(url, metadata: metadata)
    }

    func sendWatchReceipt(_ receipt: WatchRecordingReceipt) {
        guard activationState == .activated else { return }
        transferUserInfo(receipt.userInfo)
    }

    var outstandingWatchRecordings: Set<UUID> {
        Set(outstandingFileTransfers.compactMap { transfer in
            if let attempt = try? WatchRecordingAttempt.read(transfer.file.metadata ?? [:]) {
                return attempt.captureID
            }
            return WatchRecordingJournal.id(of: transfer.file.fileURL)
        })
    }
}

struct WatchRecording: Codable, Equatable, Identifiable, Sendable {
    enum Failure: String, Codable, Sendable {
        case transport, intake
    }

    enum State: Codable, Equatable, Sendable {
        case kept(Failure?)
        case queued(UUID)
        case arrived
    }

    let id: UUID
    let recordedAtUtcMs: Int64
    let durationMs: Int64?
    var state: State = .kept(nil)
}

struct WatchRecordingJournal {
    let root: URL

    init(root: URL = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]) {
        self.root = root
    }

    static func id(of url: URL) -> UUID? {
        let name = url.deletingPathExtension().lastPathComponent
        guard name.hasPrefix("watch-") else { return nil }
        return UUID(uuidString: String(name.dropFirst("watch-".count)))
    }

    func audioURL(for id: UUID) -> URL {
        root.appending(path: "watch-\(id.uuidString).aac")
    }

    func recordings() throws -> [WatchRecording] {
        let files = FileManager.default
        let keys: Set<URLResourceKey> = [.isRegularFileKey, .fileSizeKey, .creationDateKey]
        let entries = try files.contentsOfDirectory(at: root, includingPropertiesForKeys: Array(keys))
        let ids = Set(entries.compactMap { Self.id(of: $0) })
        return ids.compactMap { id in
            let stored = (try? Data(contentsOf: metadataURL(for: id))).flatMap { data in
                try? JSONDecoder().decode(WatchRecording.self, from: data)
            }
            let audio = audioURL(for: id)
            if let stored, stored.id == id, stored.state == .arrived {
                try? files.removeItem(at: audio)
                return stored
            }
            guard let values = try? audio.resourceValues(forKeys: keys), values.isRegularFile == true,
                  let size = values.fileSize, size > 0 else { return nil }
            if let stored, stored.id == id { return stored }
            // An interrupted save or older app can leave only the stable-ID audio file.
            let date = values.creationDate ?? Date()
            return WatchRecording(id: id, recordedAtUtcMs: Int64(date.timeIntervalSince1970 * 1000), durationMs: nil)
        }.sorted { ($0.recordedAtUtcMs, $0.id.uuidString) > ($1.recordedAtUtcMs, $1.id.uuidString) }
    }

    func save(_ recording: WatchRecording) throws {
        try JSONEncoder().encode(recording).write(to: metadataURL(for: recording.id), options: .atomic)
    }

    func receive(_ receipt: WatchRecordingReceipt, for recording: WatchRecording) throws -> WatchRecording {
        guard receipt.attempt.captureID == recording.id, recording.state != .arrived else { return recording }
        switch receipt.outcome {
        case .arrived:
            var received = recording
            received.state = .arrived
            try save(received)
            try? FileManager.default.removeItem(at: audioURL(for: recording.id))
            return received
        case .intakeFailed:
            return try markFailed(receipt.attempt, reason: .intake, for: recording)
        }
    }

    func markFailed(
        _ attempt: WatchRecordingAttempt, reason: WatchRecording.Failure, for recording: WatchRecording
    ) throws -> WatchRecording {
        guard attempt.captureID == recording.id, recording.state == .queued(attempt.attemptID) else { return recording }
        var failed = recording
        failed.state = .kept(reason)
        try save(failed)
        return failed
    }

    private func metadataURL(for id: UUID) -> URL {
        audioURL(for: id).deletingPathExtension().appendingPathExtension("json")
    }
}
