import Darwin
import Foundation

/// A meeting recording's part of a queued object.
struct QueuedRecording: Codable, Equatable {
    var durationMs: Int64
    var title: String
    var audioByteLength: Int
    var audioSha256: String
    var personalNotes: String?
    var calendarEvent: DeviceRecordingManifest.CalendarEvent?
    var bookmarkOffsetsMs: [Int64]?
    var placeReading: DeviceRecordingManifest.PlaceReading?
    /// nil for a recording queued before uploads were encoded: capture-format PCM.
    var audioCodec: String? = nil

    var audioFile: String {
        audioCodec == UploadAudioFormat.codec ? UploadAudioFormat.fileName : UploadQueue.captureAudioFile
    }
}

/// A thought's part of a queued object. Attachment files live in the item directory
/// under the names the attachments carry.
struct QueuedThought: Codable, Equatable {
    var origin: ThoughtOrigin
    var text: String
    var link: String?
    var attachments: [ThoughtAttachment]
}

/// A question for Sona's agent waiting to reach the vault.
struct QueuedAsk: Codable, Equatable {
    var conversationId: String
    var question: String
    var recentTurns: [AgentAskManifest.Turn]
}

/// Where a question stands in this iPhone's outbox.
enum AskOutbox: Equatable {
    /// Uploaded: it left the outbox.
    case left
    /// Next to go, with nothing uploading.
    case waiting
    /// The outbox is sending, this question or another one: its clock is paused.
    case busy
    /// The Worker refused it for good, so it will not leave without a new attempt.
    case refused
}

enum QueuedPayload: Codable, Equatable {
    case recording(QueuedRecording)
    case thought(QueuedThought)
    case ask(QueuedAsk)
    case workAction(WorkActionManifest)
}

/// One object on its way into the vault.
///
/// Every id is minted when the object is enqueued and never regenerated, so a retry is
/// the same write to the Worker rather than a second object.
struct QueuedObject: Codable, Equatable, Identifiable {
    var objectId: String
    var revisionId: String
    var uploadId: String
    var capturedAtUtcMs: Int64
    var payload: QueuedPayload
    /// The vault whose root the staged ciphertext is bound to, once staged.
    var stagedForVaultId: String?
    var stagingDirectory: String? = nil
    var chunkSizes: [Int]
    var chunkDigests: [String]
    var attempts: Int
    var nextAttemptUtcMs: Int64
    var lastError: String?
    /// Set when the Worker refused in a way no retry can change.
    var parked: Bool
    /// The plan's writer signature, made once per staged revision and kept. CryptoKit's
    /// Ed25519 signatures are randomized, so signing again for a retry would change the
    /// create body and the Worker would refuse it as an idempotency conflict forever.
    var writerSignature: String? = nil

    var id: String { objectId }

    /// Someone is waiting on it: a question for the agent, or a decision for the Mac.
    var isAwaited: Bool {
        switch payload {
        case .ask, .workAction: return true
        case .recording, .thought: return false
        }
    }

    static func nextRetry(in items: [Self], after now: Date) -> Date? {
        let utcMs = Int64(now.timeIntervalSince1970 * 1000)
        return items.lazy.filter { !$0.parked && $0.nextAttemptUtcMs > utcMs }
            .map(\.nextAttemptUtcMs).min()
            .map { Date(timeIntervalSince1970: Double($0) / 1000) }
    }
}

enum UploadQueueError: Error, Equatable {
    case notPaired
    case missingAudio
    case incompleteAttachment
    case commitIncomplete(state: String)
    /// The Worker no longer holds this upload (purged after its lifetime), so the
    /// same ids can never complete.
    case uploadGone
}

/// The on-disk outbox. Capture writes into it; uploading drains it; nothing else owns
/// a queued object's lifetime.
actor UploadQueue {
    static let captureAudioFile = "audio.pcm"
    /// Chunks of one upload sent at once, so a long recording or a thought with several
    /// photos does not wait a round trip per chunk.
    private static let chunksInFlight = 3

    private let root: URL
    private let identity: DeviceIdentity
    private var credentials: VaultCredentials?
    private var client: CompanionClient?
    /// A pass is running; another caller only asks it to go round once more, so two
    /// passes never stage and send the same item side by side.
    private var draining = false
    private var drainAgain = false
    /// The item the pass is sending; it cannot be withdrawn until the send ends.
    private var sending: String?

    init(root: URL, identity: DeviceIdentity, credentials: VaultCredentials?) {
        self.root = root
        self.identity = identity
        self.credentials = credentials
        try? FileManager.default.createDirectory(
            at: root, withIntermediateDirectories: true
        )
    }

    func setCredentials(_ value: VaultCredentials?) {
        credentials = value
        client = nil
    }

    func items() -> [QueuedObject] {
        itemDirectories().compactMap(loadItem).sorted { $0.capturedAtUtcMs < $1.capturedAtUtcMs }
    }

    /// Take ownership of a finished capture. The audio file is moved, not copied, so
    /// there is one copy of the bytes from here on. A capture directory that arrives
    /// with its encoded copy loses the capture-format file once it is queued.
    func enqueue(
        audio: CapturedAudio,
        recordedAtUtcMs: Int64,
        title: String,
        notes: String? = nil,
        calendarEvent: DeviceRecordingManifest.CalendarEvent? = nil,
        bookmarkOffsetsMs: [Int64] = [],
        placeReading: DeviceRecordingManifest.PlaceReading? = nil,
        captureDirectory: URL? = nil
    ) throws -> QueuedObject {
        let objectId = randomOpaqueId()
        let recording = QueuedRecording(
            durationMs: audio.durationMs,
            title: title,
            audioByteLength: audio.byteLength,
            audioSha256: audio.sha256,
            personalNotes: notes,
            calendarEvent: calendarEvent,
            bookmarkOffsetsMs: bookmarkOffsetsMs,
            placeReading: placeReading,
            audioCodec: audio.codec
        )
        let item = newItem(objectId: objectId, capturedAtUtcMs: recordedAtUtcMs, payload: .recording(recording))
        if let captureDirectory {
            let audioURL = captureDirectory.appending(path: recording.audioFile)
            guard audio.url.path == audioURL.path else { throw CaptureError.unsupportedFormat }
            try writeItem(item, in: captureDirectory)
            let queued = root.appending(path: directoryName(objectId))
            try FileManager.default.moveItem(at: captureDirectory, to: queued)
            if recording.audioFile != Self.captureAudioFile {
                try? FileManager.default.removeItem(at: queued.appending(path: Self.captureAudioFile))
            }
        } else {
            try adopt(audio.url, as: recording.audioFile, objectId: objectId)
            try save(item)
        }
        return item
    }

    /// Take ownership of a captured thought and every file behind its attachments.
    func enqueue(
        thought: QueuedThought,
        capturedAtUtcMs: Int64,
        files: [URL], revision: ThoughtRevision = .fresh()
    ) throws -> QueuedObject {
        precondition(files.count == thought.attachments.count)
        let objectId = revision.objectId
        for (file, attachment) in zip(files, thought.attachments) {
            try adopt(file, as: attachment.file, objectId: objectId)
        }
        let item = newItem(
            objectId: objectId, revisionId: revision.revisionId, capturedAtUtcMs: capturedAtUtcMs, payload: .thought(thought)
        )
        try save(item)
        return item
    }

    /// Take a question for the agent.
    func enqueue(ask: QueuedAsk, askedAtUtcMs: Int64) throws -> QueuedObject {
        let item = newItem(objectId: randomOpaqueId(), capturedAtUtcMs: askedAtUtcMs, payload: .ask(ask))
        try save(item)
        return item
    }

    /// Take a decision about the Mac's work.
    func enqueue(workAction: WorkActionManifest) throws -> QueuedObject {
        let item = newItem(objectId: randomOpaqueId(), capturedAtUtcMs: workAction.acted_at_utc_ms, payload: .workAction(workAction))
        try save(item)
        return item
    }

    /// Try every item that is due, one at a time: questions for the agent and decisions
    /// for the Mac first, because someone is waiting on them, then everything else oldest first.
    ///
    /// One pass at a time. A retryable failure ends the pass: the network or the Worker
    /// is unhappy and the remaining items would fail the same way. An upload the Worker
    /// purged starts over under new ids and the pass goes on.
    func drain() async {
        guard !draining else {
            drainAgain = true
            return
        }
        draining = true
        defer { draining = false }
        repeat {
            drainAgain = false
            await drainOnce()
        } while drainAgain
    }

    private func drainOnce() async {
        guard let credentials else { return }
        let client: CompanionClient
        do {
            client = try self.client ?? CompanionClient(endpoint: credentials.endpoint)
        } catch {
            return
        }
        self.client = client
        var tried: Set<String> = []
        var pending: [String: CachedItem] = [:]
        while let item = nextDue(
            now: Int64(Date().timeIntervalSince1970 * 1000), skipping: tried, pending: &pending
        ) {
            tried.insert(item.objectId)
            sending = item.objectId
            defer { sending = nil }
            do {
                try await upload(item, credentials: credentials, client: client)
                pending.removeValue(forKey: item.objectId)
            } catch UploadQueueError.uploadGone {
                restart(item)
            } catch {
                let retryable = (error as? CompanionError)?.isRetryable ?? true
                record(failure: error, on: item, retryable: retryable)
                if retryable { return }
            }
        }
    }

    /// Discover directories after every upload: a different actor or process can
    /// publish a question while this pass awaits the Worker.
    private func nextDue(
        now: Int64, skipping tried: Set<String>, pending: inout [String: CachedItem]
    ) -> QueuedObject? {
        var next: (priority: (Int, Int64), item: QueuedObject)?
        for directory in itemDirectories() {
            guard let item = pendingItem(in: directory, pending: &pending),
                  !tried.contains(item.objectId),
                  (!item.parked && item.nextAttemptUtcMs <= now) || needsThoughtRestaging(item)
            else { continue }
            let priority = (item.isAwaited ? 0 : 1, item.capturedAtUtcMs)
            if let next, next.priority <= priority { continue }
            next = (priority, item)
        }
        return next?.item
    }

    /// Take an item back unless it is being sent right now: its commit may already be on
    /// the way, so the caller keeps following it instead.
    func withdraw(objectId: String) -> Bool {
        guard sending != objectId else { return false }
        discard(objectId: objectId)
        return true
    }

    /// Where a question stands. While any item is being sent the question's wait does
    /// not count: it goes once the outbox is free.
    func state(of objectId: String) -> AskOutbox {
        guard let item = loadItem(root.appending(path: directoryName(objectId))) else { return .left }
        if item.parked { return .refused }
        return sending == nil ? .waiting : .busy
    }

    /// Clear every refusal so the next drain tries again.
    ///
    /// A refusal is only ever final for the reason that produced it; the operator
    /// reopening the app is the signal that the reason may have changed.
    func retryParked() {
        for var item in items() where item.parked {
            item.parked = false
            item.attempts = 0
            item.nextAttemptUtcMs = 0
            try? save(item)
        }
    }

    func discard(objectId: String) {
        try? FileManager.default.removeItem(at: root.appending(path: directoryName(objectId)))
    }

    // MARK: - Upload

    private func upload(
        _ item: QueuedObject,
        credentials: VaultCredentials,
        client: CompanionClient
    ) async throws {
        var item = try stage(item, credentials: credentials)
        let plan = try plan(item, credentials: credentials)
        if item.writerSignature == nil {
            item.writerSignature = plan.writerSignature
            try save(item)
        }
        let scope = idempotencyScope(item)
        let created = try await client.createObjectUpload(
            identity: identity,
            vaultId: credentials.vaultId,
            idempotencyKey: stableIdempotencyKey([scope, item.objectId, item.revisionId, "create"]),
            plan: plan
        )
        let accepted = Set(created.acceptedIndexes)
        let committed: UploadCommittedResponse
        do {
            let identity = identity
            let vaultId = credentials.vaultId
            let uploadId = item.uploadId
            let chunks = item.chunkSizes.indices.filter { !accepted.contains($0) }.map { index in
                (index: index, url: chunkURL(item, index: index),
                 key: stableIdempotencyKey([scope, item.objectId, item.revisionId, "chunk-\(index)"]))
            }
            try await withThrowingTaskGroup(of: Void.self) { group in
                for (sent, chunk) in chunks.enumerated() {
                    if sent >= Self.chunksInFlight { try await group.next() }
                    group.addTask {
                        _ = try await client.putChunk(
                            identity: identity,
                            vaultId: vaultId,
                            idempotencyKey: chunk.key,
                            uploadId: uploadId,
                            index: chunk.index,
                            ciphertext: try Data(contentsOf: chunk.url)
                        )
                    }
                }
                try await group.waitForAll()
            }
            committed = try await client.commitUpload(
                identity: identity,
                vaultId: credentials.vaultId,
                idempotencyKey: stableIdempotencyKey([scope, item.objectId, item.revisionId, "commit"]),
                uploadId: item.uploadId
            )
        } catch CompanionError.api(code: "upload_incomplete", _), CompanionError.api(code: "not_found", _) {
            throw UploadQueueError.uploadGone
        }
        guard committed.state == "committed" else {
            throw UploadQueueError.commitIncomplete(state: committed.state)
        }
        discard(objectId: item.objectId)
    }

    /// Encrypt the manifest and every chunk once, to disk.
    ///
    /// Nonces are random, so ciphertext cannot be reproduced: staging it makes a retry
    /// byte-identical, which is what the Worker's chunk digests require.
    private func stage(
        _ item: QueuedObject, credentials: VaultCredentials
    ) throws -> QueuedObject {
        var item = item
        if needsThoughtRestaging(item) {
            try JSONEncoder().encode(item).write(
                to: itemFile(item, "superseded-\(item.revisionId).json"), options: .atomic
            )
            item.revisionId = randomOpaqueId()
            item.uploadId = randomOpaqueId()
            item.stagingDirectory = "revision-\(item.revisionId)"
            item.stagedForVaultId = nil
            item.chunkSizes = []
            item.chunkDigests = []
            item.parked = false
            item.attempts = 0
            item.nextAttemptUtcMs = 0
            item.lastError = nil
            try save(item)
        }
        if item.stagedForVaultId == credentials.vaultId, !item.chunkDigests.isEmpty {
            return item
        }
        if item.stagedForVaultId != nil {
            /* A re-pairing moved the vault under this object; its AAD names the old one,
             * so the staged bytes are unusable and the revision starts over. */
            try? removeStagedFiles(item)
            item.revisionId = randomOpaqueId()
            item.uploadId = randomOpaqueId()
        }
        let chunkCount = self.chunkCount(item)
        try FileManager.default.createDirectory(
            at: stagingURL(item), withIntermediateDirectories: true
        )
        let sealedManifest = try sealObjectRevisionPayload(
            vaultRoot: credentials.vaultRoot,
            context: context(
                item, credentials: credentials,
                index: 0, total: chunkCount, contentKind: .manifest
            ),
            nonce: randomBytes(12),
            plaintext: try manifestPlaintext(item)
        )
        try sealedManifest.write(to: manifestURL(item), options: .atomic)
        var sizes: [Int] = []
        var digests: [String] = []
        for index in 0..<chunkCount {
            let sealed = try sealObjectRevisionPayload(
                vaultRoot: credentials.vaultRoot,
                context: context(
                    item, credentials: credentials,
                    index: index, total: chunkCount, contentKind: .chunk
                ),
                nonce: randomBytes(12),
                plaintext: try chunkPlaintext(item, index: index)
            )
            try sealed.write(to: chunkURL(item, index: index), options: .atomic)
            sizes.append(sealed.count)
            digests.append(sha256Base64URL(sealed))
        }
        item.stagedForVaultId = credentials.vaultId
        item.chunkSizes = sizes
        item.chunkDigests = digests
        item.writerSignature = nil
        try save(item)
        return item
    }

    private func needsThoughtRestaging(_ item: QueuedObject) -> Bool {
        guard case .thought = item.payload, !item.chunkDigests.isEmpty else { return false }
        return item.chunkSizes.dropLast().contains {
            $0 != DeviceRecordingObject.maxEncryptedChunkBytes
        }
    }

    private func plan(
        _ item: QueuedObject, credentials: VaultCredentials
    ) throws -> ObjectUploadPlan {
        let manifest = try Data(contentsOf: manifestURL(item))
        let manifestDigest = sha256Base64URL(manifest)
        let chunks = item.chunkSizes.indices.map { index in
            ObjectUploadPlan.Chunk(
                index: index,
                size: item.chunkSizes[index],
                sha256: item.chunkDigests[index]
            )
        }
        let totalBytes = item.chunkSizes.reduce(0, +)
        let signature = try item.writerSignature ?? Base64URL.encode(signEd25519(
            signingSeed: identity.signingSeed,
            message: canonicalUploadEnvelopeBytes(
                CanonicalUploadEnvelopeInput(
                    vaultId: credentials.vaultId,
                    kind: "object",
                    objectId: item.objectId,
                    revisionId: item.revisionId,
                    baseRevisionId: nil,
                    shareId: nil,
                    manifestDigest: manifestDigest,
                    cryptoVersion: UInt64(SonaProtocol.cryptoVersion),
                    totalBytes: UInt64(totalBytes),
                    chunks: chunks.map {
                        UploadEnvelopeChunk(
                            index: UInt64($0.index), size: UInt64($0.size), sha256: $0.sha256
                        )
                    }
                )
            )
        ))
        return ObjectUploadPlan(
            version: SonaProtocol.protocolVersion,
            cryptoVersion: SonaProtocol.cryptoVersion,
            uploadId: item.uploadId,
            objectId: item.objectId,
            revisionId: item.revisionId,
            manifest: Base64URL.encode(manifest),
            manifestSha256: manifestDigest,
            chunks: chunks,
            chunkCount: chunks.count,
            totalBytes: totalBytes,
            writerSignature: signature
        )
    }

    // MARK: - What each payload seals

    private func context(
        _ item: QueuedObject,
        credentials: VaultCredentials,
        index: Int,
        total: Int,
        contentKind: ObjectContentKind
    ) -> ObjectRevisionCryptoContext {
        ObjectRevisionCryptoContext(
            vaultId: credentials.vaultId,
            objectId: item.objectId,
            revisionId: item.revisionId,
            index: UInt64(index),
            total: UInt64(total),
            contentKind: contentKind,
            sourceFormat: sourceFormat(item)
        )
    }

    private func sourceFormat(_ item: QueuedObject) -> String {
        switch item.payload {
        case .recording: return DeviceRecordingObject.sourceFormat
        case .thought: return ThoughtObject.sourceFormat
        case .ask: return AgentAskObject.sourceFormat
        case .workAction: return WorkActionObject.sourceFormat
        }
    }

    /// The first idempotency-key part, which keeps a recording's keys byte-identical
    /// to the ones the app derived before thoughts existed.
    private func idempotencyScope(_ item: QueuedObject) -> String {
        switch item.payload {
        case .recording: return "device-recording"
        case .thought: return "thought"
        case .ask: return "agent-ask"
        case .workAction: return "work-action"
        }
    }

    private func chunkCount(_ item: QueuedObject) -> Int {
        switch item.payload {
        case let .recording(recording):
            return DeviceRecordingObject.chunkCount(audioByteLength: recording.audioByteLength)
        case let .thought(thought):
            return ThoughtObject.chunkCount(thought.attachments)
        case .ask, .workAction:
            return 1
        }
    }

    private func manifestPlaintext(_ item: QueuedObject) throws -> Data {
        switch item.payload {
        case let .recording(recording):
            return try DeviceRecordingObject.encodeManifest(
                DeviceRecordingObject.manifest(
                    deviceId: identity.deviceId,
                    recordedAtUtcMs: item.capturedAtUtcMs,
                    durationMs: recording.durationMs,
                    title: recording.title,
                    audioByteLength: recording.audioByteLength,
                    audioSha256: recording.audioSha256,
                    audioCodec: recording.audioCodec ?? RecordingAudioFormat.codec,
                    notes: recording.personalNotes,
                    calendarEvent: recording.calendarEvent,
                    bookmarkOffsetsMs: recording.bookmarkOffsetsMs ?? [],
                    placeReading: recording.placeReading
                )
            )
        case let .thought(thought):
            return try ThoughtObject.encodeManifest(
                ThoughtObject.manifest(
                    deviceId: identity.deviceId,
                    capturedAtUtcMs: item.capturedAtUtcMs,
                    origin: thought.origin,
                    text: thought.text,
                    link: thought.link.flatMap(URL.init(string:)),
                    attachments: thought.attachments
                )
            )
        case let .ask(ask):
            return try AgentAskObject.encodeManifest(
                AgentAskObject.manifest(
                    deviceId: identity.deviceId, askedAtUtcMs: item.capturedAtUtcMs,
                    conversationId: ask.conversationId, question: ask.question, recentTurns: ask.recentTurns
                )
            )
        case let .workAction(action):
            return try WorkActionObject.encodeManifest(action)
        }
    }

    private func chunkPlaintext(_ item: QueuedObject, index: Int) throws -> Data {
        switch item.payload {
        case let .recording(recording):
            let range = DeviceRecordingObject.chunkRange(
                index: index, audioByteLength: recording.audioByteLength
            )
            return try readSlice(itemFile(item, recording.audioFile), range)
        case let .thought(thought):
            guard let (attachment, range) = ThoughtObject.slice(thought.attachments, index: index)
            else { return Data() }
            var bytes = try readSlice(itemFile(item, attachment.file), range)
            let size = ThoughtObject.plaintextSize(
                thought.attachments, index: index, sourceBytes: bytes.count
            )
            if bytes.count < size {
                bytes.append(Data(count: size - bytes.count))
            }
            return bytes
        case .ask, .workAction:
            return Data()
        }
    }

    private func readSlice(_ url: URL, _ range: Range<Int>) throws -> Data {
        guard let handle = try? FileHandle(forReadingFrom: url) else {
            throw UploadQueueError.missingAudio
        }
        defer { try? handle.close() }
        try handle.seek(toOffset: UInt64(range.lowerBound))
        let bytes = try handle.read(upToCount: range.count) ?? Data()
        guard bytes.count == range.count else { throw UploadQueueError.incompleteAttachment }
        return bytes
    }

    // MARK: - Persistence

    private func newItem(
        objectId: String, revisionId: String = randomOpaqueId(), capturedAtUtcMs: Int64, payload: QueuedPayload
    ) -> QueuedObject {
        QueuedObject(
            objectId: objectId,
            revisionId: revisionId,
            uploadId: randomOpaqueId(),
            capturedAtUtcMs: capturedAtUtcMs,
            payload: payload,
            stagedForVaultId: nil,
            chunkSizes: [],
            chunkDigests: [],
            attempts: 0,
            nextAttemptUtcMs: 0,
            lastError: nil,
            parked: false
        )
    }

    /// Move a captured file into the item directory under its outbox name.
    private func adopt(_ source: URL, as name: String, objectId: String) throws {
        let directory = root.appending(path: directoryName(objectId))
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        let destination = directory.appending(path: name)
        if FileManager.default.fileExists(atPath: destination.path) {
            try FileManager.default.removeItem(at: destination)
        }
        try FileManager.default.moveItem(at: source, to: destination)
    }

    private func record(failure: Error, on item: QueuedObject, retryable: Bool) {
        guard var stored = loadItem(root.appending(path: directoryName(item.objectId))) else {
            return
        }
        stored.attempts += 1
        stored.lastError = String(describing: failure)
        stored.parked = !retryable
        /* Bounded backoff: a flapping network must not turn the outbox into a spin. */
        let delaySeconds = min(60 * (1 << min(stored.attempts - 1, 4)), 900)
        stored.nextAttemptUtcMs =
            Int64(Date().timeIntervalSince1970 * 1000) + Int64(delaySeconds) * 1000
        try? save(stored)
    }

    /// Start a purged upload over: drop the staged bytes and mint new revision and
    /// upload ids, so the next pass seals and sends it under keys the Worker has not
    /// seen. Due at once; the pass in flight does not try it again.
    private func restart(_ item: QueuedObject) {
        guard var stored = loadItem(root.appending(path: directoryName(item.objectId))) else {
            return
        }
        try? removeStagedFiles(stored)
        stored.revisionId = randomOpaqueId()
        stored.uploadId = randomOpaqueId()
        stored.stagedForVaultId = nil
        stored.chunkSizes = []
        stored.chunkDigests = []
        stored.writerSignature = nil
        stored.attempts += 1
        stored.lastError = String(describing: UploadQueueError.uploadGone)
        stored.parked = false
        stored.nextAttemptUtcMs = 0
        try? save(stored)
    }

    private struct ItemVersion: Equatable {
        var status: stat

        static func at(_ file: URL) -> Self? {
            var status = stat()
            return file.withUnsafeFileSystemRepresentation { path in
                guard let path, fstatat(AT_FDCWD, path, &status, 0) == 0 else { return nil }
                return Self(status: status)
            }
        }

        static func of(_ handle: FileHandle) -> Self? {
            var status = stat()
            guard fstat(handle.fileDescriptor, &status) == 0 else { return nil }
            return Self(status: status)
        }

        static func == (lhs: Self, rhs: Self) -> Bool {
            let a = lhs.status, b = rhs.status
            func same(_ lhs: timespec, _ rhs: timespec) -> Bool {
                lhs.tv_sec == rhs.tv_sec && lhs.tv_nsec == rhs.tv_nsec
            }
            return a.st_dev == b.st_dev && a.st_ino == b.st_ino && a.st_size == b.st_size
                && same(a.st_birthtimespec, b.st_birthtimespec)
                && same(a.st_ctimespec, b.st_ctimespec)
                && same(a.st_mtimespec, b.st_mtimespec)
        }
    }

    private struct CachedItem {
        var version: ItemVersion
        var item: QueuedObject
    }

    private func pendingItem(in directory: URL, pending: inout [String: CachedItem]) -> QueuedObject? {
        let name = directory.lastPathComponent
        let file = metadataFile(in: directory)
        if let cached = pending[name], ItemVersion.at(file) == cached.version {
            return cached.item
        }
        pending.removeValue(forKey: name)
        guard let handle = try? FileHandle(forReadingFrom: file) else { return nil }
        defer { try? handle.close() }
        // Bind the decode to the opened file, not a pathname an atomic writer can replace.
        let version = ItemVersion.of(handle)
        guard let bytes = try? handle.readToEnd(), let item = decodeItem(bytes) else { return nil }
        if let version, ItemVersion.of(handle) == version {
            pending[name] = CachedItem(version: version, item: item)
        }
        return item
    }

    private func metadataFile(in directory: URL) -> URL {
        directory.appending(path: "item.json")
    }

    private func itemDirectories() -> [URL] {
        (try? FileManager.default.contentsOfDirectory(
            at: root, includingPropertiesForKeys: nil
        )) ?? []
    }

    private func loadItem(_ directory: URL) -> QueuedObject? {
        guard let bytes = try? Data(contentsOf: metadataFile(in: directory)) else { return nil }
        return decodeItem(bytes)
    }

    private func decodeItem(_ bytes: Data) -> QueuedObject? {
        let decoder = JSONDecoder()
        if let item = try? decoder.decode(QueuedObject.self, from: bytes) {
            return item
        }
        guard let legacy = try? decoder.decode(LegacyQueuedRecording.self, from: bytes) else {
            return nil
        }
        let item = legacy.object
        try? save(item)
        return item
    }

    private func save(_ item: QueuedObject) throws {
        let directory = root.appending(path: directoryName(item.objectId))
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        try writeItem(item, in: directory)
    }

    private func writeItem(_ item: QueuedObject, in directory: URL) throws {
        try JSONEncoder().encode(item).write(
            to: metadataFile(in: directory), options: [.atomic, .completeFileProtectionUntilFirstUserAuthentication]
        )
    }

    private func removeStagedFiles(_ item: QueuedObject) throws {
        let directory = stagingURL(item)
        for name in try FileManager.default.contentsOfDirectory(atPath: directory.path)
        where name.hasPrefix("chunk-") || name == "manifest.bin" {
            try FileManager.default.removeItem(at: directory.appending(path: name))
        }
    }

    /// Object ids are base64url, which is already a safe directory name.
    private func directoryName(_ objectId: String) -> String { objectId }

    private func itemFile(_ item: QueuedObject, _ name: String) -> URL {
        root.appending(path: directoryName(item.objectId)).appending(path: name)
    }

    private func stagingURL(_ item: QueuedObject) -> URL {
        let directory = root.appending(path: directoryName(item.objectId))
        guard let stagingDirectory = item.stagingDirectory else { return directory }
        return directory.appending(path: stagingDirectory)
    }

    private func manifestURL(_ item: QueuedObject) -> URL {
        stagingURL(item).appending(path: "manifest.bin")
    }

    private func chunkURL(_ item: QueuedObject, index: Int) -> URL {
        stagingURL(item).appending(path: String(format: "chunk-%06d.bin", index))
    }
}

/// The item shape the app wrote before thoughts existed. A phone that updates with
/// recordings still in its outbox keeps them: the ids, the staged ciphertext, and the
/// idempotency keys all carry over unchanged.
private struct LegacyQueuedRecording: Decodable {
    var objectId: String
    var revisionId: String
    var uploadId: String
    var recordedAtUtcMs: Int64
    var durationMs: Int64
    var title: String
    var audioByteLength: Int
    var audioSha256: String
    var stagedForVaultId: String?
    var chunkSizes: [Int]
    var chunkDigests: [String]
    var attempts: Int
    var nextAttemptUtcMs: Int64
    var lastError: String?
    var parked: Bool

    var object: QueuedObject {
        QueuedObject(
            objectId: objectId,
            revisionId: revisionId,
            uploadId: uploadId,
            capturedAtUtcMs: recordedAtUtcMs,
            payload: .recording(
                QueuedRecording(
                    durationMs: durationMs,
                    title: title,
                    audioByteLength: audioByteLength,
                    audioSha256: audioSha256
                )
            ),
            stagedForVaultId: stagedForVaultId,
            chunkSizes: chunkSizes,
            chunkDigests: chunkDigests,
            attempts: attempts,
            nextAttemptUtcMs: nextAttemptUtcMs,
            lastError: lastError,
            parked: parked
        )
    }
}
