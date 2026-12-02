import AVFoundation
import CryptoKit
import Dispatch
import Combine
import Foundation

struct PhoneNote: Codable, Identifiable, Equatable, Sendable {
    enum Kind: String, Codable, CaseIterable, Sendable { case note, dictation, meeting }
    let id: UUID
    let kind: Kind
    let date: Date
    var title: String
    var text: String
    var audioFile: String?
    var duration: TimeInterval?
    var thoughtRevision: ThoughtRevision?

    /// Whether iPhone search may show it: a meeting holds other people's words, so it
    /// stays inside Sona.
    var isSearchable: Bool { kind != .meeting }
}

/// What iPhone search holds of the library, as far as a finished write says, kept on
/// disk. A write that fails (the protected index is closed while the phone is locked)
/// confirms nothing, so the next pass, even after a relaunch, sends it again; a note
/// deleted while its removal failed is removed on a later pass.
struct SearchIndexBook {
    struct Plan: Equatable {
        let changed: [PhoneNote]
        let removed: [UUID]

        var isEmpty: Bool { changed.isEmpty && removed.isEmpty }
    }

    private let file: URL
    /// Each indexed note's fingerprint, so a changed note is written again.
    private var indexed: [UUID: String]

    init(file: URL) {
        self.file = file
        indexed = (try? Data(contentsOf: file)).flatMap { try? JSONDecoder().decode([UUID: String].self, from: $0) } ?? [:]
    }

    func plan(_ notes: [PhoneNote]) -> Plan {
        let searchable = notes.filter(\.isSearchable)
        let kept = Set(searchable.map(\.id))
        return Plan(
            changed: searchable.filter { indexed[$0.id] != Self.fingerprint($0) },
            removed: indexed.keys.filter { !kept.contains($0) }.sorted { $0.uuidString < $1.uuidString }
        )
    }

    mutating func confirm(_ plan: Plan) {
        for id in plan.removed { indexed[id] = nil }
        for note in plan.changed { indexed[note.id] = Self.fingerprint(note) }
        save()
    }

    mutating func clear() {
        indexed = [:]
        save()
    }

    private func save() {
        try? JSONEncoder().encode(indexed)
            .write(to: file, options: [.atomic, .completeFileProtectionUntilFirstUserAuthentication])
    }

    private static func fingerprint(_ note: PhoneNote) -> String {
        let encoder = JSONEncoder()
        encoder.outputFormatting = .sortedKeys
        return sha256Base64URL((try? encoder.encode(note)) ?? Data())
    }
}

private final class PhoneLibraryDisk: @unchecked Sendable {
    struct Snapshot: Sendable {
        let revision: UInt64
        let notes: [PhoneNote]
    }

    let directory: URL
    private let queue: DispatchQueue
    private var notes: [PhoneNote] = []
    private var loaded = false
    private var revision: UInt64 = 0
    private var index: URL { directory.appending(path: "index.json") }

    init(directory: URL, queue: DispatchQueue) {
        self.directory = directory
        self.queue = queue
    }

    func load() async throws -> Snapshot {
        try await perform {
            try self.loadIfNeeded()
            return Snapshot(revision: self.revision, notes: self.notes)
        }
    }

    private func loadIfNeeded() throws {
        guard !loaded else { return }
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        do { notes = try JSONDecoder().decode([PhoneNote].self, from: Data(contentsOf: index)) }
        catch let error as CocoaError where error.code == .fileReadNoSuchFile {}
        loaded = true
    }

    private func perform<T: Sendable>(_ work: @escaping @Sendable () throws -> T) async throws -> T {
        try await withCheckedThrowingContinuation { continuation in
            queue.async {
                do { continuation.resume(returning: try work()) }
                catch { continuation.resume(throwing: error) }
            }
        }
    }

    func keep(_ note: PhoneNote, audio: CapturedAudio?) async throws -> Snapshot {
        try await perform { try self.keepOnQueue(note, audio: audio) }
    }

    func update(_ note: PhoneNote) async throws -> Snapshot {
        try await perform {
            try self.loadIfNeeded()
            return try self.save(self.notes.map { $0.id == note.id ? note : $0 })
        }
    }

    func delete(_ note: PhoneNote) async throws -> (Snapshot, Error?) {
        try await perform {
            try self.loadIfNeeded()
            let snapshot = try self.save(self.notes.filter { $0.id != note.id })
            do {
                if let file = note.audioFile { try FileManager.default.removeItem(at: self.directory.appending(path: file)) }
                return (snapshot, nil)
            } catch { return (snapshot, error) }
        }
    }

    private func keepOnQueue(_ note: PhoneNote, audio: CapturedAudio?) throws -> Snapshot {
        try loadIfNeeded()
        if notes.contains(where: { $0.id == note.id }) {
            return Snapshot(revision: revision, notes: notes)
        }
        if let audio, let file = note.audioFile {
            try Self.writeWave(audio, to: directory.appending(path: file))
        }
        do { return try save([note] + notes) }
        catch {
            if let file = note.audioFile { try? FileManager.default.removeItem(at: directory.appending(path: file)) }
            throw error
        }
    }

    private func save(_ next: [PhoneNote]) throws -> Snapshot {
        try JSONEncoder().encode(next).write(to: index, options: [.atomic, .completeFileProtectionUntilFirstUserAuthentication])
        notes = next
        revision += 1
        return Snapshot(revision: revision, notes: notes)
    }

    private static func writeWave(_ audio: CapturedAudio, to url: URL) throws {
        try RecordingAudioFormat.waveHeader(byteLength: audio.byteLength).write(to: url, options: .completeFileProtectionUntilFirstUserAuthentication)
        do {
            let source = try FileHandle(forReadingFrom: audio.url)
            defer { try? source.close() }
            let destination = try FileHandle(forWritingTo: url)
            defer { try? destination.close() }
            try destination.seekToEnd()
            while let bytes = try source.read(upToCount: 64 * 1024), !bytes.isEmpty {
                try destination.write(contentsOf: bytes)
            }
        } catch {
            try? FileManager.default.removeItem(at: url)
            throw error
        }
    }

}

extension RecordingAudioFormat {
    static func waveHeader(byteLength: Int) throws -> Data {
        guard let length = UInt32(exactly: byteLength), length <= UInt32.max - 36 else { throw CaptureError.unsupportedFormat }
        var header = Data("RIFF".utf8)
        func append<T: FixedWidthInteger>(_ value: T) {
            var little = value.littleEndian
            withUnsafeBytes(of: &little) { header.append(contentsOf: $0) }
        }
        append(length + 36); header.append(Data("WAVEfmt ".utf8))
        append(UInt32(16)); append(UInt16(1)); append(UInt16(1))
        append(UInt32(16000)); append(UInt32(32000)); append(UInt16(2)); append(UInt16(16))
        header.append(Data("data".utf8)); append(length)
        return header
    }
}

@MainActor
final class PhoneLibrary: ObservableObject {
    struct DictationDelivery {
        let draft: KeyboardDraft?
        let saving: Task<Bool, Never>
    }

    /// Nil until the disk has answered. Consumers may not mistake a cold or
    /// protected index for a library with nothing in it.
    @Published private(set) var notes: [PhoneNote]?
    @Published var error: String?
    private let disk: PhoneLibraryDisk
    private var reading: Task<[PhoneNote], Error>?
    private(set) var revision: UInt64?

    init(
        directory: URL = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
            .appending(path: "phone-library", directoryHint: .isDirectory),
        persistenceQueue: DispatchQueue = DispatchQueue(label: "com.aktanazat.sona.phone-library", qos: .utility)
    ) {
        disk = PhoneLibraryDisk(directory: directory, queue: persistenceQueue)
    }

    func loadedNotes() async throws -> [PhoneNote] {
        if let notes { return notes }
        if let reading { return try await reading.value }
        let reading = Task {
            do {
                let snapshot = try await disk.load()
                return apply(snapshot)
            } catch {
                if let notes { return notes }
                self.error = error.localizedDescription
                throw error
            }
        }
        self.reading = reading
        defer { self.reading = nil }
        return try await reading.value
    }

    func keep(kind: PhoneNote.Kind, title: String, text: String, date: Date = Date(), audio: CapturedAudio? = nil) async throws {
        try apply(await disk.keep(Self.note(id: UUID(), kind: kind, title: title, text: text, date: date, audio: audio), audio: audio))
    }

    func keepRecording(id: UUID, title: String, notes: String, date: Date, audio: CapturedAudio) async throws -> PhoneNote {
        let note = Self.note(id: id, kind: .meeting, title: title, text: notes, date: date, audio: audio)
        let kept = try await disk.keep(note, audio: audio)
        apply(kept)
        guard let saved = kept.notes.first(where: { $0.id == id }) else { throw CaptureError.writeFailed }
        return saved
    }

    func deliverDictation(
        id: UUID = UUID(), kind: PhoneNote.Kind, text: String, date: Date, audio: CapturedAudio?,
        keyboardStore: KeyboardDraftStore?, documentID: UUID?, removeSourceAfterSaving: Bool, thoughtRevision: ThoughtRevision? = nil
    ) -> DictationDelivery {
        var draft: KeyboardDraft?
        var draftError: String?
        do { draft = try keyboardStore?.save(text: text, documentID: documentID) }
        catch { draftError = error.localizedDescription; self.error = draftError }
        var note = Self.note(id: id, kind: kind, title: String(text.prefix(80)), text: text, date: date, audio: audio)
        note.thoughtRevision = thoughtRevision
        let saving = Task {
            do {
                if audio != nil || !text.isEmpty {
                    apply(try await disk.keep(note, audio: audio))
                }
                if removeSourceAfterSaving, let audio { try FileManager.default.removeItem(at: audio.url) }
                if let draftError { self.error = draftError }
                return true
            } catch {
                self.error = error.localizedDescription
                return false
            }
        }
        return DictationDelivery(draft: draft, saving: saving)
    }

    /// Keeps what the keyboard dictated by itself. Each note takes its dictation's id, so a
    /// dictation kept before a crash removed it from the queue is not kept twice.
    func importKeyboardDictations(from queue: KeyboardDictationQueue) async {
        guard (try? await loadedNotes()) != nil else { return }
        for record in (try? queue.pending()) ?? [] {
            if notes?.contains(where: { $0.id == record.id }) == true {
                if let audio = record.audio { try? FileManager.default.removeItem(at: queue.audioURL(audio.file)) }
            } else {
                let audio = await Task.detached { record.audio.flatMap { Self.captured($0, in: queue) } }.value
                let delivery = deliverDictation(
                    id: record.id, kind: .dictation, text: record.text, date: record.date, audio: audio,
                    keyboardStore: nil, documentID: nil, removeSourceAfterSaving: true
                )
                guard await delivery.saving.value else { continue }
            }
            try? queue.remove(record)
        }
        try? queue.removeOrphanedAudio(olderThan: 60 * 60)
    }

    private nonisolated static func captured(_ audio: KeyboardDictationRecord.Audio, in queue: KeyboardDictationQueue) -> CapturedAudio? {
        let url = queue.audioURL(audio.file)
        guard let bytes = try? Data(contentsOf: url) else { return nil }
        return CapturedAudio(url: url, byteLength: bytes.count, sha256: Base64URL.encode(Data(SHA256.hash(data: bytes))),
                             durationMs: audio.durationMs)
    }

    func update(_ note: PhoneNote) async throws { try apply(await disk.update(note)) }

    func delete(_ note: PhoneNote) async throws {
        let (snapshot, removalError) = try await disk.delete(note)
        apply(snapshot)
        if let removalError { throw removalError }
    }

    func audioURL(_ note: PhoneNote) -> URL? {
        note.audioFile.map { disk.directory.appending(path: $0) }
    }

    func audioURL(for revision: ThoughtRevision) async -> URL? {
        guard let index = try? await loadedNotes(),
              let note = index.first(where: { $0.thoughtRevision == revision }),
              let url = audioURL(note), FileManager.default.fileExists(atPath: url.path) else { return nil }
        return url
    }

    @discardableResult
    private func apply(_ snapshot: PhoneLibraryDisk.Snapshot) -> [PhoneNote] {
        if let revision, snapshot.revision <= revision, let notes {
            if snapshot.revision == revision { error = nil }
            return notes
        }
        revision = snapshot.revision
        notes = snapshot.notes
        error = nil
        return snapshot.notes
    }

    private static func note(id: UUID, kind: PhoneNote.Kind, title: String, text: String, date: Date, audio: CapturedAudio?) -> PhoneNote {
        return PhoneNote(id: id, kind: kind, date: date, title: title, text: text,
                         audioFile: audio.map { _ in "\(id.uuidString).wav" },
                         duration: audio.map { Double($0.durationMs) / 1000 })
    }
}

@MainActor
final class NotePlayback: ObservableObject {
    @Published private(set) var playing = false
    @Published private(set) var position: TimeInterval = 0
    @Published private(set) var duration: TimeInterval = 0
    @Published var rate: Float = 1 { didSet { player?.rate = rate } }
    @Published var error: String?
    private var player: AVAudioPlayer?
    private var ticker: Task<Void, Never>?

    func load(_ url: URL) {
        do {
            player = try AVAudioPlayer(contentsOf: url)
            player?.enableRate = true
            duration = player?.duration ?? 0
            error = nil
        } catch { self.error = error.localizedDescription }
    }

    func toggle() {
        guard let player else { return }
        if player.isPlaying { stop(); return }
        do {
            try AVAudioSession.sharedInstance().setCategory(.playback)
            try AVAudioSession.sharedInstance().setActive(true)
            if player.currentTime >= player.duration { player.currentTime = 0 }
            player.rate = rate
            guard player.play() else { throw CaptureError.unsupportedFormat }
            playing = true
            ticker = Task { [weak self] in
                while !Task.isCancelled {
                    try? await Task.sleep(for: .milliseconds(200))
                    guard !Task.isCancelled, let self, let player = self.player else { return }
                    position = player.currentTime
                    if !player.isPlaying { stop(); return }
                }
            }
        } catch { self.error = error.localizedDescription }
    }

    func seek(_ value: TimeInterval) { player?.currentTime = value; position = value }
    func unload(releaseSession: Bool) {
        if playing { stop(releaseSession: releaseSession) }
        player = nil
        position = 0
        duration = 0
    }
    func stop(releaseSession: Bool = true) {
        player?.pause()
        playing = false
        ticker?.cancel()
        ticker = nil
        if releaseSession { try? AVAudioSession.sharedInstance().setActive(false, options: .notifyOthersOnDeactivation) }
    }
}
