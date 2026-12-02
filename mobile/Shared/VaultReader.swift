import CryptoKit
import Foundation

/// What the board knows about one object in the vault.
enum BoardObject: Codable, Equatable {
    case thought(ThoughtManifest)
    case card(CardManifest)
    case dictationProfile(DictationProfile)
    case meeting(PhoneMeeting)
    case memoryIndex(PortableMemoryIndex)
    case agentReply(AgentReplyManifest)
    case workToday(WorkToday)
    /// A recording or a format this build does not know.
    case other
}

struct BoardHead: Codable, Equatable {
    var revisionId: String
    /// The revision's chunk count, which every chunk's key and AAD bind.
    var chunkCount: Int
    var object: BoardObject
    var sequence: Int64?
}

/// The change feed folded into heads, keyed by object id. Pure: the reader decides
/// what to fetch, this decides what the fetch means.
struct BoardIndex: Codable, Equatable {
    var vaultId: String
    var cursor: String?
    var heads: [String: BoardHead] = [:]
    var readVersion: Int? = 4

    /// Whether `change` names a revision the index has not read yet.
    func needsRead(_ change: ChangeRow) -> Bool {
        guard !change.tombstone, let known = heads[change.objectId] else { return !change.tombstone }
        return known.revisionId != change.revisionId && (known.sequence.map { $0 < change.sequence } ?? true)
    }

    mutating func remove(_ objectId: String) {
        heads[objectId] = nil
    }

    mutating func set(_ change: ChangeRow, chunkCount: Int, object: BoardObject) {
        guard needsRead(change) else { return }
        heads[change.objectId] = BoardHead(
            revisionId: change.revisionId, chunkCount: chunkCount, object: object, sequence: change.sequence
        )
    }

    var thoughts: [(id: String, head: BoardHead, thought: ThoughtManifest)] {
        heads.compactMap { id, head in
            guard case let .thought(thought) = head.object else { return nil }
            return (id, head, thought)
        }
    }

    var cards: [(id: String, head: BoardHead, card: CardManifest)] {
        heads.compactMap { id, head in
            guard case let .card(card) = head.object else { return nil }
            return (id, head, card)
        }
    }

    var dictationProfile: DictationProfile? {
        heads.values.lazy.compactMap { head -> (Int64, DictationProfile)? in
            guard case .dictationProfile(let profile) = head.object else { return nil }
            return (head.sequence ?? 0, profile)
        }.max { $0.0 < $1.0 }?.1
    }

    var memoryIndex: PortableMemoryIndex? {
        heads.compactMap { id, head -> (Int64, String, PortableMemoryIndex)? in
            guard case .memoryIndex(let snapshot) = head.object, let sequence = head.sequence else { return nil }
            return (sequence, id, snapshot)
        }.max {
            $0.0 == $1.0 ? $0.1 < $1.1 : $0.0 < $1.0
        }?.2
    }

    /// The newest snapshot of a Mac's work for today.
    var workToday: WorkToday? {
        heads.compactMap { id, head -> (Int64, String, WorkToday)? in
            guard case .workToday(let today) = head.object, let sequence = head.sequence else { return nil }
            return (sequence, id, today)
        }.max {
            $0.0 == $1.0 ? $0.1 < $1.1 : $0.0 < $1.0
        }?.2
    }

    var meetings: [PhoneMeeting] {
        heads.values.compactMap { head in
            guard case .meeting(let meeting) = head.object else { return nil }
            return meeting
        }.sorted { $0.date > $1.date }
    }

    /// The Mac's replies to this phone's questions, keyed by the question's object id.
    /// A reply counts only at the object id derived from its question.
    var agentReplies: [String: AgentReplyManifest] {
        var replies: [String: AgentReplyManifest] = [:]
        for (id, head) in heads {
            guard case .agentReply(let reply) = head.object,
                  id == AgentAskObject.replyObjectId(askObjectId: reply.ask_object_id)
            else { continue }
            replies[reply.ask_object_id] = reply
        }
        return replies
    }
}

/// One tile on the board: a thought and the card the sorter wrote about it, if any.
struct BoardTile: Identifiable, Equatable {
    /// The thought's object id.
    var id: String
    var head: BoardHead
    var thought: ThoughtManifest
    var card: CardManifest?

    /// The card's title, else the thought's first line; nil when it has no words.
    var title: String? {
        if let card { return card.title }
        let line = thought.text
            .split(whereSeparator: { $0.isNewline })
            .first.map { $0.trimmingCharacters(in: .whitespaces) } ?? ""
        return line.isEmpty ? nil : line
    }
}

/// One group of tiles: a cluster the sorter named, or the thoughts still waiting for one.
struct BoardSection: Identifiable, Equatable {
    /// The cluster key, or empty for the unsorted group.
    var id: String
    var cluster: CardManifest.Cluster?
    var tiles: [BoardTile]
}

extension BoardIndex {
    /// The board: unsorted thoughts first, then clusters by name. Inside a section,
    /// pinned tiles lead and the rest run newest first. An archived card hides its
    /// thought. User filings beat model filings, which beat placeholders;
    /// the newest card within each of those groups counts.
    func sections() -> [BoardSection] {
        var newest: [String: CardManifest] = [:]
        for head in heads.values {
            guard case let .card(card) = head.object else { continue }
            if let known = newest[card.thought_id] {
                let knownRank = Self.filingRank(known)
                let rank = Self.filingRank(card)
                if knownRank > rank
                    || (knownRank == rank && known.written_at_utc_ms >= card.written_at_utc_ms) {
                    continue
                }
            }
            newest[card.thought_id] = card
        }
        var grouped: [String: BoardSection] = [:]
        for (id, head) in heads {
            guard case let .thought(thought) = head.object else { continue }
            let card = newest[id]
            if card?.archived == true { continue }
            let key = card?.cluster.key ?? ""
            grouped[key, default: BoardSection(id: key, cluster: card?.cluster, tiles: [])]
                .tiles.append(BoardTile(id: id, head: head, thought: thought, card: card))
        }
        return grouped.values
            .map { (section: BoardSection) -> BoardSection in
                var sorted = section
                sorted.tiles.sort(by: BoardIndex.leads)
                return sorted
            }
            .sorted(by: BoardIndex.leads)
    }

    private static func filingRank(_ card: CardManifest) -> Int {
        if card.writer.role == "user" { return 2 }
        return card.sorter == nil ? 0 : 1
    }

    /// Pinned before unpinned, then newest first.
    private static func leads(_ a: BoardTile, _ b: BoardTile) -> Bool {
        let pinnedA = a.card?.pinned ?? false
        let pinnedB = b.card?.pinned ?? false
        if pinnedA != pinnedB { return pinnedA }
        return a.thought.captured_at_utc_ms > b.thought.captured_at_utc_ms
    }

    /// The unsorted group first, then clusters by name.
    private static func leads(_ a: BoardSection, _ b: BoardSection) -> Bool {
        switch (a.cluster, b.cluster) {
        case (nil, _): return true
        case (_, nil): return false
        case let (x?, y?): return x.name == y.name ? x.key < y.key : x.name < y.name
        }
    }
}

enum VaultReaderError: Error, Equatable {
    case notPaired
    case integrity
    /// The object is not in this iPhone's copy of the vault yet.
    case notInIndex
}

/// The phone's read side of the vault: the change feed kept on disk as a head index,
/// and the bytes of one attachment when a screen asks for them.
actor VaultReader {
    private let file: URL
    private let identity: DeviceIdentity
    private var credentials: VaultCredentials?
    private var client: CompanionClient?
    private var index: BoardIndex?
    /// Saved pages advance `index` without replacing what the Board may show.
    private var completeIndex: BoardIndex?
    /// Overlap only sealed manifests. Portable payload chunks still open one
    /// at a time, so a page of large revisions cannot multiply plaintext memory.
    private static let manifestWindow = 4
    /// The fold in flight, so a delete lands after it rather than under it.
    private var syncing: Task<BoardIndex, Error>?

    init(root: URL, identity: DeviceIdentity, credentials: VaultCredentials?) {
        try? FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        file = root.appending(path: "index.json")
        self.identity = identity
        self.credentials = credentials
        if let bytes = try? Data(contentsOf: file),
           let stored = try? JSONDecoder().decode(BoardIndex.self, from: bytes),
           stored.vaultId == credentials?.vaultId, stored.readVersion == 4
        {
            index = stored
            completeIndex = stored
        }
    }

    func setCredentials(_ value: VaultCredentials?) {
        guard credentials != value else { return }
        credentials = value
        client = nil
        if index?.vaultId != value?.vaultId {
            index = nil
            completeIndex = nil
        }
    }

    func current() -> BoardIndex? { completeIndex }

    func resumeState() -> (board: BoardIndex?, profile: DictationProfile?) {
        (completeIndex, index.map { $0.dictationProfile ?? .empty })
    }

    /// Fold every change since the cursor into the index, one saved page at a time.
    func sync() async throws -> BoardIndex {
        if let syncing { return try await syncing.value }
        let task = Task { try await fold() }
        syncing = task
        defer { syncing = nil }
        return try await task.value
    }

    private func fold() async throws -> BoardIndex {
        let (credentials, client) = try session()
        var index = self.index ?? BoardIndex(vaultId: credentials.vaultId)
        while true {
            let page: ChangesPage
            do {
                page = try await client.changes(
                    identity: identity, vaultId: credentials.vaultId, cursor: index.cursor
                )
            } catch CompanionError.api(code: "cursor_expired", status: _) {
                index = try await rebuild(index, credentials: credentials, client: client)
                continue
            }
            try requireSession(client)
            let changed = try await apply(page.changes, to: &index, credentials: credentials, client: client)
            try requireSession(client)
            if self.index == nil || changed || index.cursor != page.nextCursor {
                index.cursor = page.nextCursor
                try store(index)
            }
            if !page.hasMore {
                completeIndex = index
                return index
            }
        }
    }

    /// One attachment's bytes, opened chunk by chunk under the thought's revision.
    func attachment(
        objectId: String, head: BoardHead, chunkStart: Int, chunkCount: Int,
        byteLength: Int, sha256: String
    ) async throws -> Data {
        guard byteLength > 0, byteLength <= 16 * 1024 * 1024 else { throw VaultReaderError.integrity }
        var bytes = Data()
        bytes.reserveCapacity(byteLength)
        try await readAttachment(objectId: objectId, head: head, chunkStart: chunkStart, chunkCount: chunkCount,
                                 byteLength: byteLength, sha256: sha256) { bytes.append($0) }
        return bytes
    }

    func readAttachment(objectId: String, head: BoardHead, chunkStart: Int, chunkCount: Int,
                        byteLength: Int, sha256: String, receive: (Data) throws -> Void) async throws {
        let maximum = DeviceRecordingObject.maxPlaintextChunkBytes
        guard chunkStart >= 0, byteLength > 0, chunkCount == 1 + (byteLength - 1) / maximum,
              chunkCount <= head.chunkCount, chunkStart <= head.chunkCount - chunkCount
        else { throw VaultReaderError.integrity }
        let (credentials, client) = try session()
        var remaining = byteLength
        var digest = SHA256()
        for index in chunkStart..<(chunkStart + chunkCount) {
            try Task.checkCancellation()
            let sealed = try await client.chunk(
                identity: identity, vaultId: credentials.vaultId,
                objectId: objectId, revisionId: head.revisionId, index: index
            )
            guard sealed.count <= DeviceRecordingObject.maxEncryptedChunkBytes
            else { throw VaultReaderError.integrity }
            try requireSession(client)
            let plain = try openObjectRevisionPayload(
                    vaultRoot: credentials.vaultRoot,
                    context: ObjectRevisionCryptoContext(
                        vaultId: credentials.vaultId,
                        objectId: objectId,
                        revisionId: head.revisionId,
                        index: UInt64(index),
                        total: UInt64(head.chunkCount),
                        contentKind: .chunk,
                        sourceFormat: ThoughtObject.sourceFormat
                    ),
                    encryptedPayload: sealed
                )
            let count = min(remaining, maximum)
            guard plain.count >= count, plain.dropFirst(count).allSatisfy({ $0 == 0 }) else { throw VaultReaderError.integrity }
            let bytes = plain.prefix(count)
            digest.update(data: bytes)
            try receive(bytes)
            remaining -= count
        }
        guard Base64URL.encode(Data(digest.finalize())) == sha256 else { throw VaultReaderError.integrity }
    }

    /// Tombstone a thought and every card written about it, cards first so a failure
    /// part way leaves a thought the sorter files again rather than orphaned cards.
    /// Waits for a sync in flight: its copy of the index would put the heads back.
    func deleteThought(_ id: String) async throws {
        if let syncing { _ = try? await syncing.value }
        guard let index else { return }
        for card in index.cards where card.card.thought_id == id {
            try await tombstone(objectId: card.id)
        }
        try await tombstone(objectId: id)
    }

    /// Tombstone one object of a question for the agent: the ask, or the Mac's reply.
    /// Throws `notInIndex` until a sync has brought it here, so a caller retries instead
    /// of taking a missing object for a deleted one.
    func deleteAgentObject(_ objectId: String) async throws {
        if let syncing { _ = try? await syncing.value }
        guard index?.heads[objectId] != nil else { throw VaultReaderError.notInIndex }
        try await tombstone(objectId: objectId)
    }

    /// Tombstone one object over the head this index holds, and drop it locally.
    private func tombstone(objectId: String) async throws {
        let (credentials, client) = try session()
        guard var index else { return }
        guard let head = index.heads[objectId] else {
            completeIndex?.remove(objectId)
            return
        }
        let tombstoneRevisionId = randomOpaqueId()
        _ = try await client.tombstone(
            identity: identity,
            vaultId: credentials.vaultId,
            idempotencyKey: stableIdempotencyKey([
                "tombstone", objectId, head.revisionId, tombstoneRevisionId,
            ]),
            objectId: objectId,
            baseRevisionId: head.revisionId,
            tombstoneRevisionId: tombstoneRevisionId
        )
        try requireSession(client)
        index.remove(objectId)
        try store(index)
        completeIndex?.remove(objectId)
    }

    // MARK: - Internals

    private func session() throws -> (VaultCredentials, CompanionClient) {
        guard let credentials else { throw VaultReaderError.notPaired }
        let client = try self.client ?? CompanionClient(endpoint: credentials.endpoint)
        self.client = client
        return (credentials, client)
    }

    private func requireSession(_ client: CompanionClient) throws {
        try Task.checkCancellation()
        guard self.client === client else { throw VaultReaderError.notPaired }
    }

    /// Revisions of distinct objects may be fetched ahead, but a second change
    /// for the same object must see its predecessor's actual folded head.
    /// Every manifest request remains separately signed and authorized.
    @discardableResult
    private func apply(
        _ changes: [ChangeRow], to index: inout BoardIndex,
        credentials: VaultCredentials, client: CompanionClient
    ) async throws -> Bool {
        var changed = false
        var pending = changes[...]
        while !pending.isEmpty {
            var ids = Set<String>()
            let window = pending.prefix(Self.manifestWindow).prefix { ids.insert($0.objectId).inserted }
            let manifests = try await withThrowingTaskGroup(of: (String, RevisionManifestResponse).self) { group in
                for change in window where index.needsRead(change) {
                    let identity = identity
                    group.addTask {
                        let response = try await client.manifest(
                            identity: identity, vaultId: credentials.vaultId,
                            objectId: change.objectId, revisionId: change.revisionId
                        )
                        return (change.objectId, response)
                    }
                }
                var opened: [String: RevisionManifestResponse] = [:]
                for try await (id, response) in group { opened[id] = response }
                return opened
            }
            try requireSession(client)
            for change in window {
                if change.tombstone {
                    if index.heads.removeValue(forKey: change.objectId) != nil { changed = true }
                } else if let manifest = manifests[change.objectId] {
                    let (chunkCount, object) = try await open(
                        manifest, for: change, credentials: credentials, client: client
                    )
                    try requireSession(client)
                    index.set(change, chunkCount: chunkCount, object: object)
                    changed = true
                }
            }
            pending = pending.dropFirst(window.count)
        }
        return changed
    }

    /// Replace the heads with the Worker's at one high water, then resume the change
    /// feed right after it. The cursor is built in the Worker's own encoding because
    /// the snapshot reply carries no resume cursor.
    private func rebuild(
        _ old: BoardIndex, credentials: VaultCredentials, client: CompanionClient
    ) async throws -> BoardIndex {
        try requireSession(client)
        var index = BoardIndex(vaultId: credentials.vaultId)
        var highWater: String?
        var after: String?
        while true {
            let page = try await client.snapshot(
                identity: identity, vaultId: credentials.vaultId,
                highWater: highWater, after: after
            )
            try requireSession(client)
            highWater = page.highWater
            for head in page.heads where !head.tombstone {
                if let known = old.heads[head.objectId], known.revisionId == head.revisionId {
                    index.heads[head.objectId] = known
                }
            }
            try await apply(page.heads.filter { !$0.tombstone }, to: &index, credentials: credentials, client: client)
            after = page.after
            if !page.hasMore { break }
        }
        guard let highWater, let sequence = VaultReader.snapshotSequence(highWater) else {
            throw VaultReaderError.integrity
        }
        index.cursor = VaultReader.changeCursor(after: sequence)
        try requireSession(client)
        try store(index)
        return index
    }

    /// Open a head's manifest as a thought, a card, or something else in the vault.
    ///
    /// `source_format` never travels on the wire. AES-GCM accepts only the format
    /// the writer sealed, and recognized formats must also pass their payload checks.
    private func open(
        _ response: RevisionManifestResponse, for head: ChangeRow,
        credentials: VaultCredentials, client: CompanionClient
    ) async throws -> (Int, BoardObject) {
        let envelope = response.envelope
        guard envelope.objectId == head.objectId,
              envelope.revisionId == head.revisionId,
              envelope.cryptoVersion == SonaProtocol.cryptoVersion,
              envelope.chunkCount > 0,
              let sealed = Base64URL.decode(response.manifest),
              sha256Base64URL(sealed) == envelope.manifestSha256
        else { throw VaultReaderError.integrity }
        func open(_ sourceFormat: String) -> Data? {
            try? openObjectRevisionPayload(
                vaultRoot: credentials.vaultRoot,
                context: ObjectRevisionCryptoContext(
                    vaultId: credentials.vaultId,
                    objectId: head.objectId,
                    revisionId: head.revisionId,
                    index: 0,
                    total: UInt64(envelope.chunkCount),
                    contentKind: .manifest,
                    sourceFormat: sourceFormat
                ),
                encryptedPayload: sealed
            )
        }
        let decoder = JSONDecoder()
        if let plaintext = open(ThoughtObject.sourceFormat),
           let thought = try? decoder.decode(ThoughtManifest.self, from: plaintext),
           thought.kind == ThoughtObject.kind, thought.format_version == 1
        {
            return (envelope.chunkCount, .thought(thought))
        }
        if let plaintext = open(CardObject.sourceFormat),
           let card = try? decoder.decode(CardManifest.self, from: plaintext),
           card.kind == CardObject.kind, card.format_version == 1
        {
            return (envelope.chunkCount, .card(card))
        }
        if let plaintext = open(AgentAskObject.replySourceFormat),
           let reply = try? decoder.decode(AgentReplyManifest.self, from: plaintext),
           reply.kind == AgentAskObject.replyKind, reply.format_version == 1
        {
            return (envelope.chunkCount, .agentReply(reply))
        }
        for format in [DictationProfile.sourceFormat, PhoneMeeting.sourceFormat, PhoneMeeting.phoneSourceFormat,
                       PortableMemoryIndex.sourceFormat, WorkToday.sourceFormat] {
            guard let manifestBytes = open(format) else { continue }
            let manifest = try decoder.decode(PhoneObjectManifest.self, from: manifestBytes)
            guard manifest.version == 1, manifest.source_format == format,
                  manifest.chunk_count == envelope.chunkCount,
                  (1...3).contains(manifest.chunk_count),
                  (1...(8 * 1024 * 1024)).contains(manifest.plaintext_bytes)
            else { throw VaultReaderError.integrity }
            if format == PortableMemoryIndex.sourceFormat {
                let memoryManifest = try decoder.decode(PortableMemoryIndex.Manifest.self, from: manifestBytes)
                guard memoryManifest.kind == PortableMemoryIndex.kind else { throw VaultReaderError.integrity }
            }
            var plaintext = Data()
            plaintext.reserveCapacity(manifest.plaintext_bytes)
            var encryptedBytes = 0
            for index in 0..<manifest.chunk_count {
                let chunk = try await client.chunk(identity: identity, vaultId: credentials.vaultId,
                                                  objectId: head.objectId, revisionId: head.revisionId, index: index)
                try requireSession(client)
                guard chunk.count <= DeviceRecordingObject.maxEncryptedChunkBytes else { throw VaultReaderError.integrity }
                encryptedBytes += chunk.count
                plaintext.append(try openObjectRevisionPayload(vaultRoot: credentials.vaultRoot,
                    context: ObjectRevisionCryptoContext(vaultId: credentials.vaultId, objectId: head.objectId,
                        revisionId: head.revisionId, index: UInt64(index), total: UInt64(manifest.chunk_count),
                        contentKind: .chunk, sourceFormat: format), encryptedPayload: chunk))
                guard plaintext.count <= manifest.plaintext_bytes else { throw VaultReaderError.integrity }
            }
            guard plaintext.count == manifest.plaintext_bytes, Int64(encryptedBytes) == envelope.totalBytes,
                  sha256Base64URL(plaintext) == manifest.plaintext_sha256 else { throw VaultReaderError.integrity }
            if format == DictationProfile.sourceFormat {
                let profile = try decoder.decode(DictationProfile.self, from: plaintext)
                guard profile.version == 1 else { throw VaultReaderError.integrity }
                return (envelope.chunkCount, .dictationProfile(profile))
            }
            if format == PortableMemoryIndex.sourceFormat {
                return (envelope.chunkCount, .memoryIndex(try decoder.decode(PortableMemoryIndex.self, from: plaintext)))
            }
            if format == WorkToday.sourceFormat {
                let today = try decoder.decode(WorkToday.self, from: plaintext)
                guard today.format_version == 1, today.kind == WorkToday.kind else { throw VaultReaderError.integrity }
                return (envelope.chunkCount, .workToday(today))
            }
            let meeting = try decoder.decode(PhoneMeeting.self, from: plaintext)
            guard meeting.format_version == 1 else { throw VaultReaderError.integrity }
            return (envelope.chunkCount, .meeting(meeting))
        }
        return (envelope.chunkCount, .other)
    }

    private func store(_ index: BoardIndex) throws {
        try JSONEncoder().encode(index).write(to: file, options: [.atomic, .completeFileProtectionUntilFirstUserAuthentication])
        self.index = index
    }

    /// The sequence a snapshot `high_water` token names: `h.` + base64url of
    /// `{"v":1,"w":<sequence>}`.
    static func snapshotSequence(_ token: String) -> Int64? {
        guard token.hasPrefix("h."),
              let bytes = Base64URL.decode(String(token.dropFirst(2))),
              let decoded = try? JSONDecoder().decode(SnapshotHighWater.self, from: bytes),
              decoded.v == 1
        else { return nil }
        return decoded.w
    }

    /// The change cursor after `sequence`, in the Worker's own `c.` encoding.
    static func changeCursor(after sequence: Int64) -> String {
        "c." + Base64URL.encode(Data("{\"v\":1,\"a\":\(sequence)}".utf8))
    }

    private struct SnapshotHighWater: Decodable {
        var v: Int
        var w: Int64
    }
}
