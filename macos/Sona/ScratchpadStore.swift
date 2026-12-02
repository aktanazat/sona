import Foundation

/// One note as the core keeps it: the words, the title they earn, and when.
struct ScratchNote: Decodable, Identifiable, Equatable {
    let id: String
    /// The first words of the body, or "Untitled" while it is too short to
    /// name itself. The core derives it on every save.
    var title: String
    var body: String
    var pinned: Bool
    let createdAtMs: Int64
    var updatedAtMs: Int64
    /// Private to this Mac's owner and the agents it is shared with, until it
    /// is moved into a project, a task or a cycle.
    let personal: Bool

    /// The words after the ones the title took, on one line, for a list row,
    /// as a reader sees them: no markdown marks and none of Sona's own links.
    /// Empty when the title already says everything.
    var preview: String {
        var lines = body.split(whereSeparator: \.isNewline)
            .map { $0.trimmingCharacters(in: .whitespaces) }
            .filter { !$0.isEmpty }
        let titleStem = title.trimmingCharacters(in: CharacterSet(charactersIn: "…"))
        if let first = lines.first, first.hasPrefix(titleStem) || Self.plain(first).hasPrefix(titleStem) {
            lines.removeFirst()
        }
        return lines.map(Self.plain).filter { !$0.isEmpty }.joined(separator: " ")
    }

    private static func plain(_ line: String) -> String {
        let text = line
            .replacing(/\[([^\]]*)\]\([^)]*\)/) { String($0.output.1) }
            .replacing(/sona:\/\/\S+/, with: "")
            .replacing(/^\s*(?:#{1,6}\s+|>\s*|(?:[-*+•]|\d+[.)])\s+(?:\[[ xX]\]\s+)?)/, with: "")
            .replacing(/\*\*|__|`/, with: "")
            .trimmingCharacters(in: .whitespaces)
        return text.allSatisfy { $0.isPunctuation || $0.isSymbol || $0.isWhitespace } ? "" : text
    }
}

/// One saved state of a note. The core lists them newest first; the newest
/// is the note's body now.
struct ScratchNoteVersion: Decodable, Identifiable, Equatable {
    enum Kind: String, Decodable {
        case edit
        case restore
        case synthesis
    }

    let id: Int64
    let noteId: String
    let kind: Kind
    let body: String
    let savedAtMs: Int64
    /// Who wrote it: you in the app, or an agent through the CLI or MCP.
    let actor: WorkActor
    /// The name the agent gave, when it gave one.
    let agent: String?

    /// "by Claude Code" or "by an agent" for an agent's save; nil for yours.
    var byline: String? {
        guard actor == .agent else { return nil }
        return agent.map { "by \($0)" } ?? "by an agent"
    }
}

/// `scratchpad-changed-event`: some note was written or deleted, by this
/// window or another caller.
struct ScratchpadChanged: Decodable {
    let noteId: String
    let deleted: Bool
}

extension CoreEvent {
    static let scratchpadChanged = "scratchpad-changed-event"
}

private struct ScratchQueryParams: Encodable {
    let query: String
}

private struct ScratchIdParams: Encodable {
    let id: String
}

private struct ScratchCreateParams: Encodable {
    let body: String
}

private struct ScratchBodyParams: Encodable {
    let id: String
    let body: String
}

private struct ScratchPinParams: Encodable {
    let id: String
    let pinned: Bool
}

private struct ScratchRestoreParams: Encodable {
    let id: String
    let versionId: Int64
}

struct ScratchSourceRef: Encodable, Hashable {
    let kind: String
    let id: String

    var key: String { "\(kind):\(id)" }
}

struct ScratchSource: Codable, Identifiable, Equatable {
    let kind: String
    let id: String
    let title: String
    let link: String
    let revision: Int64?
    let available: Bool

    var target: ScratchSourceRef { ScratchSourceRef(kind: kind, id: id) }
    var key: String { target.key }
}

struct PhoneThoughtReference: Decodable, Identifiable {
    let vaultId: String
    let objectId: String
    let revisionId: String
    let noteId: String
    let capturedAtUtcMs: Int64
    let origin: String
    let deviceId: String
    let link: String?
    let sourceDeleted: Bool
    let changeSequence: Int64

    var id: String { "\(objectId)/\(revisionId)" }
}

struct ScratchNoteMemory: Decodable {
    let note: ScratchNote
    let sources: [ScratchSource]
    let phoneSources: [PhoneThoughtReference]
    let relatedNotes: [ScratchNote]
    let passages: [ScratchPassage]
    let interpretation: Bool
    let connections: [ScratchConnection]
    /// The projects, milestones, tasks and cycles the note is a document of.
    let documents: [ScratchDocumentOf]
}

/// One thing a note was written for. `id` is a cycle's number for a cycle.
struct ScratchDocumentOf: Decodable, Identifiable, Equatable {
    enum Kind: String, Decodable {
        case project, milestone, task, cycle
    }

    let kind: Kind
    let targetId: String
    let title: String

    var id: String { "\(kind.rawValue):\(targetId)" }

    private enum CodingKeys: String, CodingKey {
        case kind
        case targetId = "id"
        case title
    }
}

struct ScratchSourceEvidence: Decodable, Identifiable {
    let source: ScratchSource
    let text: String
    var id: String { source.key }
}

struct ScratchSourceCandidate: Decodable, Identifiable {
    let kind: String
    let id: String
    let title: String
    let link: String
    var key: String { "\(kind):\(id)" }
    var target: ScratchSourceRef { ScratchSourceRef(kind: kind, id: id) }

    init(note: ScratchNote) {
        kind = "note"
        id = note.id
        title = note.title
        link = "sona://note/\(note.id)"
    }

    init(source: ScratchSource) {
        kind = source.kind
        id = source.id
        title = source.title
        link = source.link
    }
}

private struct ScratchSourceSearchPage: Decodable {
    let entries: [ScratchSourceCandidate]
}

private struct ScratchLinkParams: Encodable {
    let id: String
    let source: ScratchSourceRef
}

private struct ScratchSynthesisParams: Encodable {
    let sources: [ScratchSourceRef]
}

struct ScratchPassage: Decodable, Identifiable {
    let meetingId: String
    let segmentId: String
    let startMs: Int64
    let endMs: Int64
    let personId: String?
    let wording: String
    let link: String
    var id: String { "\(meetingId):\(segmentId)" }
}

struct ScratchConnection: Decodable {
    let noteId: String
    let reasons: [String]
}

struct ScratchReviewSource: Codable, Identifiable {
    let source: ScratchSource
    let text: String
    var id: String { source.key }
}

struct ScratchSynthesisDraft: Codable {
    var body: String
    let sources: [ScratchReviewSource]
    let authorship: String
}

struct ScratchReviewCandidates: Decodable {
    let sources: [ScratchSource]
    let hasMore: Bool
    let conversationsUnavailable: Bool
}

struct ScratchSubject: Decodable, Identifiable {
    let id: String
    let title: String
    let currentNoteId: String?
    let createdAtMs: Int64
}

struct ScratchSubjectPage: Decodable, Identifiable {
    let subject: ScratchSubject
    let current: ScratchNote?
    let history: [ScratchNote]
    var id: String { subject.id }
}

private struct ScratchAcceptParams: Encodable {
    let draft: ScratchSynthesisDraft
}

private struct ScratchPassageParams: Encodable {
    let meetingId: String
    let segmentId: String
    let excerpt: String
    let personId: String?
    let body: String
}

private struct ScratchSubjectNoteParams: Encodable {
    let id: String
    let noteId: String
    let action: String
}

/// The scratchpad: the notes, the search over them, and the one note open in
/// the editor with its autosave.
///
/// The editor saves 1.2 seconds after the last keystroke, when it loses
/// focus, and when the note is left. A blank body is never saved: a new note
/// with nothing in it is dropped on leaving, and an existing note emptied
/// keeps its last words. The core refuses blanks too; the editor only avoids
/// asking.
@MainActor
@Observable
final class ScratchpadStore {
    enum Phase: Equatable {
        case loading
        case ready
        case failed(String)
    }

    /// Where the editor's words stand against the store.
    enum SaveState: Equatable {
        case clean
        case unsaved
        case saving
        /// Nothing but whitespace: nothing that will be written.
        case blank
    }

    /// The notes matching `activeQuery`: pinned first, then newest modified.
    private(set) var notes: [ScratchNote] = []
    private(set) var phase: Phase = .loading
    /// The search the rows on screen answer to.
    private(set) var activeQuery = ""
    /// What is in the search field. Typing settles into `activeQuery`.
    var query = "" {
        didSet { scheduleSearch() }
    }

    /// The editor is showing a note, new or saved.
    private(set) var editing = false
    /// The open note's id, once it has one. A new note earns its id with its
    /// first saved words.
    private(set) var openId: String?
    /// The words in the editor.
    private(set) var body = ""
    /// The last state the core confirmed for the open note.
    private(set) var saved: ScratchNote?
    private(set) var saveState: SaveState = .clean
    /// Bumped when a note is opened, so the editor takes focus.
    private(set) var focusRequest = 0
    /// The last thing the core could not do, until the next success.
    private(set) var error: String?
    /// The new editor's first save makes a personal document, not a note.
    private(set) var draftPersonal = false
    /// The agents the open personal document is shared with.
    private(set) var collaborators: [ScratchCollaborator] = []

    /// The open note's saved states, once the history is asked for.
    private(set) var versions: [ScratchNoteVersion]?
    private(set) var versionsLoading = false
    private(set) var versionsError: String?
    private(set) var restoring = false
    private(set) var memory: ScratchNoteMemory?
    private(set) var memoryLoading = false
    private(set) var synthesizing = false
    private(set) var viewedVersion: ScratchNoteVersion?
    private(set) var openedSubject: ScratchSubjectPage?
    private(set) var evidenceRevision = 0

    var sourceCandidates: [ScratchSourceCandidate] {
        var candidates = [ScratchSourceCandidate]()
        if let saved { candidates.append(ScratchSourceCandidate(note: saved)) }
        candidates += (memory?.sources ?? []).filter(\.available).map(ScratchSourceCandidate.init(source:))
        candidates += (memory?.relatedNotes ?? []).map(ScratchSourceCandidate.init(note:))
        candidates += notes.map(ScratchSourceCandidate.init(note:))
        var seen = Set<String>()
        return candidates.filter { seen.insert($0.key).inserted }
    }


    /// Quit may proceed only when there is neither a write on its way nor
    /// nonblank words the core has not acknowledged.
    var hasPendingSave: Bool {
        inFlight != nil || hasUnsavedWords
    }

    private var hasUnsavedWords: Bool {
        editing && !isBlank(body) && body != saved?.body
    }

    @ObservationIgnored private let core: Core
    @ObservationIgnored private var loaded = false
    @ObservationIgnored private var listRead = 0
    @ObservationIgnored private var noteReads: [String: UUID] = [:]
    @ObservationIgnored private var searchTask: Task<Void, Never>?
    @ObservationIgnored private var saveTask: Task<Void, Never>?
    /// One write at a time, shared by every flush. Its result belongs to all
    /// callers waiting on it, so a failed create cannot look like a saved draft.
    @ObservationIgnored private var inFlight: Task<Bool, Never>?
    /// Changes when a different note takes the editor. A save that comes back
    /// for an earlier one updates the list and leaves the editor alone.
    private(set) var session = UUID()

    private static let searchPause = Duration.milliseconds(200)
    private static let savePause = Duration.milliseconds(1200)

    init(core: Core) {
        self.core = core
        core.observe(CoreEvent.scratchpadChanged) { [weak self] line in
            guard let change: ScratchpadChanged = try? Core.payload(line) else { return }
            Task { await self?.changed(change) }
        }
        for event in [CoreEvent.meetingSessionChanged, CoreEvent.meetingTranscriptChanged, CoreEvent.meetingRemoved] {
            core.observe(event) { [weak self] _ in
                guard let self else { return }
                self.evidenceRevision += 1
                self.memory = nil
                if self.editing { Task { await self.loadMemory() } }
            }
        }
    }

    // MARK: - The list

    /// The first load, and the read the screen falls back on after a failure.
    func start() async {
        if !loaded { phase = .loading }
        await load()
    }

    private func load() async {
        listRead += 1
        let request = listRead
        do {
            let list: [ScratchNote] = try await core.request(
                "scratchpad_list", ScratchQueryParams(query: activeQuery))
            guard request == listRead else { return }
            notes = list
            loaded = true
            phase = .ready
        } catch {
            guard request == listRead else { return }
            phase = .failed(error.localizedDescription)
        }
    }

    private func scheduleSearch() {
        searchTask?.cancel()
        let typed = query
        searchTask = Task { [weak self] in
            try? await Task.sleep(for: Self.searchPause)
            guard !Task.isCancelled, let self, self.query == typed, self.activeQuery != typed else { return }
            self.activeQuery = typed
            await self.load()
        }
    }

    /// Puts one note the core just confirmed where the list keeps it, or
    /// drops it when it no longer matches the search.
    private func merge(_ note: ScratchNote) {
        notes.removeAll { $0.id == note.id }
        guard matches(note, activeQuery) else { return }
        notes.append(note)
        notes.sort { lhs, rhs in
            if lhs.pinned != rhs.pinned { return lhs.pinned }
            if lhs.updatedAtMs != rhs.updatedAtMs { return lhs.updatedAtMs > rhs.updatedAtMs }
            return lhs.createdAtMs > rhs.createdAtMs
        }
    }

    /// The core's rule, so a merged row lands as the next read would put it:
    /// the trimmed phrase, regardless of case, in the title or the body.
    private func matches(_ note: ScratchNote, _ query: String) -> Bool {
        let needle = query.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        if needle.isEmpty { return true }
        return note.title.lowercased().contains(needle) || note.body.lowercased().contains(needle)
    }

    private func changed(_ change: ScratchpadChanged) async {
        evidenceRevision += 1
        if loaded {
            let id = change.noteId
            let request = UUID()
            noteReads[id] = request
            if change.deleted {
                notes.removeAll { $0.id == id }
            } else {
                do {
                    let note: ScratchNote? = try await core.request("scratchpad_get", ScratchIdParams(id: id))
                    guard noteReads[id] == request else { return }
                    if let note { merge(note) } else { notes.removeAll { $0.id == id } }
                } catch {
                    guard noteReads[id] == request else { return }
                    await load()
                }
            }
            if noteReads[id] == request { noteReads[id] = nil }
        } else {
            await load()
        }
        if editing { await loadMemory() }
        guard editing, change.noteId == openId else { return }
        if change.deleted {
            leaveEditor()
            return
        }
        // Words of our own in the editor outrank whatever another caller
        // wrote; they are saved over it next.
        guard saveState == .clean, inFlight == nil,
            let note = notes.first(where: { $0.id == change.noteId })
        else { return }
        saved = note
        if body != note.body {
            body = note.body
            versions = nil
        }
        await loadCollaborators()
    }

    // MARK: - The editor

    /// Opens one note only after the current draft is saved. A failed save
    /// leaves its words and error in the editor.
    func open(_ note: ScratchNote) async {
        let current = session
        guard await flush(), current == session, !hasPendingSave else { return }
        take(notes.first(where: { $0.id == note.id }) ?? note)
    }

    /// An empty editor. The note is only made once it has words.
    func newNote() async {
        let current = session
        guard await flush(), current == session, !hasPendingSave else { return }
        take(nil)
    }

    /// An empty editor whose first saved words make a personal document:
    /// private to the owner until it is shared or moved.
    func newPersonalDocument() async {
        let current = session
        guard await flush(), current == session, !hasPendingSave else { return }
        take(nil)
        draftPersonal = true
    }

    func retainDictation(_ text: String, error message: String) {
        guard !isBlank(text) else { return }
        if !hasPendingSave { take(nil) }
        saveTask?.cancel()
        saveTask = nil
        body = isBlank(body) ? text : body + "\n\n" + text
        saveState = .unsaved
        error = message
        focusRequest += 1
    }

    private func take(_ note: ScratchNote?) {
        session = UUID()
        viewedVersion = nil
        openId = note?.id
        saved = note
        body = note?.body ?? ""
        saveState = .clean
        versions = nil
        versionsError = nil
        error = nil
        draftPersonal = false
        collaborators = []
        editing = true
        focusRequest += 1
        memory = nil
        memoryLoading = false
        Task {
            await loadMemory()
            await loadCollaborators()
        }
    }

    /// Bring a retained draft back into focus after quitting was cancelled.
    func focusDraft() {
        guard editing else { return }
        focusRequest += 1
    }

    /// Every keystroke, and every dictation the system lands in the editor.
    func typeBody(_ text: String) {
        guard editing, text != body else { return }
        body = text
        saveState = isBlank(text) ? .blank : (text == saved?.body ? .clean : .unsaved)
        scheduleSave()
    }

    private func scheduleSave() {
        saveTask?.cancel()
        saveTask = Task { [weak self] in
            try? await Task.sleep(for: Self.savePause)
            guard !Task.isCancelled, let self else { return }
            _ = await self.flush()
        }
    }

    /// Drains the current draft, including words entered during a write.
    /// Every caller awaits the same write before starting another, so a new
    /// note earns exactly one id. A failed save keeps the draft and reports
    /// failure to any caller about to replace it or shut down the core.
    @discardableResult
    func flush() async -> Bool {
        let current = session
        while current == session {
            saveTask?.cancel()
            saveTask = nil
            if let task = inFlight {
                let succeeded = await task.value
                if inFlight == task { inFlight = nil }
                guard current == session else { return false }
                guard succeeded else {
                    saveTask?.cancel()
                    saveTask = nil
                    return false
                }
                // Re-read the body after every await, not the snapshot the
                // completed write carried.
                continue
            }
            guard hasUnsavedWords else { return true }
            let text = body
            let id = openId
            saveState = .saving
            inFlight = Task { await self.save(session: current, id: id, text: text) }
        }
        return false
    }

    private func save(session current: UUID, id: String?, text: String) async -> Bool {
        do {
            let note: ScratchNote =
                if let id {
                    try await core.request("scratchpad_update_body", ScratchBodyParams(id: id, body: text))
                } else if draftPersonal {
                    try await core.request("scratchpad_create_personal", ScratchCreateParams(body: text))
                } else {
                    try await core.request("scratchpad_create", ScratchCreateParams(body: text))
                }
            merge(note)
            guard current == session else { return false }
            openId = note.id
            saved = note
            error = nil
            if memory == nil { Task { await loadMemory() } }
            saveState = body == text ? .clean : (isBlank(body) ? .blank : .unsaved)
            return true
        } catch {
            guard current == session else { return false }
            saveState = isBlank(body) ? .blank : .unsaved
            self.error = error.localizedDescription
            return false
        }
    }

    /// Losing the page does not discard a failed save. An empty new editor
    /// is still dropped, and clearing a saved note still keeps its last words.
    func leave() async {
        let current = session
        guard await flush(), current == session, !hasPendingSave else { return }
        if editing, openId == nil, isBlank(body) {
            leaveEditor()
        }
    }

    /// Back to the list only when leaving loses no unsaved words.
    func close() async {
        let current = session
        guard await flush(), current == session, !hasPendingSave else { return }
        leaveEditor()
    }

    private func leaveEditor() {
        saveTask?.cancel()
        saveTask = nil
        session = UUID()
        viewedVersion = nil
        editing = false
        openId = nil
        saved = nil
        body = ""
        saveState = .clean
        versions = nil
        memory = nil
        memoryLoading = false
    }

    // MARK: - Pin, delete, history

    func togglePin() async {
        guard let id = openId, let note = saved else { return }
        do {
            let pinned: ScratchNote = try await core.request(
                "scratchpad_set_pinned", ScratchPinParams(id: id, pinned: !note.pinned))
            merge(pinned)
            if openId == id { saved = pinned }
            error = nil
        } catch {
            self.error = error.localizedDescription
        }
    }

    /// Removes the open note and its history, after the alert agreed.
    func delete() async {
        guard let id = openId else {
            leaveEditor()
            return
        }
        saveTask?.cancel()
        _ = await inFlight?.value
        do {
            try await core.request("scratchpad_delete", ScratchIdParams(id: id))
            notes.removeAll { $0.id == id }
            error = nil
            if openId == id { leaveEditor() }
        } catch {
            self.error = error.localizedDescription
        }
    }

    func loadVersions() async {
        let current = session
        versionsLoading = true
        versionsError = nil
        defer { versionsLoading = false }
        // Read history only after the current words have reached it. A
        // failed flush must not present an older version as "Current".
        guard await flush() else {
            if current == session { versionsError = error }
            return
        }
        guard current == session, !hasPendingSave else { return }
        guard let id = openId else {
            versions = []
            return
        }
        do {
            let list: [ScratchNoteVersion] = try await core.request(
                "scratchpad_versions", ScratchIdParams(id: id))
            guard current == session else { return }
            versions = list
        } catch {
            guard current == session else { return }
            versionsError = error.localizedDescription
        }
    }

    /// Save first, then restore through the same write slot as autosave.
    /// Typing during the restore stays in the editor and is saved afterward,
    /// rather than being replaced by an older reply.
    func restore(_ version: ScratchNoteVersion) async {
        guard !restoring, let id = openId, version.noteId == id else { return }
        let current = session
        restoring = true
        defer { restoring = false }
        guard await flush() else {
            if current == session { versionsError = error }
            return
        }
        guard current == session, !hasPendingSave else { return }
        let text = body
        let task = Task {
            await self.restoreSavedVersion(version, session: current, replacing: text)
        }
        inFlight = task
        let restored = await task.value
        if inFlight == task { inFlight = nil }
        guard restored, current == session else { return }
        await loadVersions()
    }

    private func restoreSavedVersion(
        _ version: ScratchNoteVersion, session current: UUID, replacing text: String
    ) async -> Bool {
        do {
            let note: ScratchNote = try await core.request(
                "scratchpad_restore_version",
                ScratchRestoreParams(id: version.noteId, versionId: version.id))
            merge(note)
            guard current == session else { return false }
            saved = note
            if body == text { body = note.body }
            saveState = body == note.body ? .clean : (isBlank(body) ? .blank : .unsaved)
            error = nil
            versionsError = nil
            return true
        } catch {
            guard current == session else { return false }
            self.error = error.localizedDescription
            versionsError = error.localizedDescription
            return false
        }
    }

    func open(id: String, versionId: Int64? = nil) async {
        do {
            let selected: ScratchNoteVersion?
            if let versionId {
                let history: [ScratchNoteVersion] = try await core.request("scratchpad_versions", ScratchIdParams(id: id))
                guard let version = history.first(where: { $0.id == versionId && $0.noteId == id }) else {
                    error = "This saved version is no longer available."
                    return
                }
                selected = version
            } else {
                selected = nil
            }
            let note: ScratchNote? = try await core.request("scratchpad_get", ScratchIdParams(id: id))
            guard let note else {
                error = "This note no longer exists."
                return
            }
            await open(note)
            if openId == id { viewedVersion = selected }
        } catch {
            self.error = error.localizedDescription
        }
    }

    func loadMemory() async {
        guard let id = openId else { return }
        let revision = evidenceRevision
        memoryLoading = true
        defer { if openId == id { memoryLoading = false } }
        do {
            let result: ScratchNoteMemory? = try await core.request("scratchpad_memory", ScratchIdParams(id: id))
            guard openId == id, evidenceRevision == revision else { return }
            memory = result
        } catch {
            guard openId == id, evidenceRevision == revision else { return }
            self.error = error.localizedDescription
        }
    }

    func capturedSource(_ source: ScratchSource) async throws -> ScratchSourceEvidence? {
        guard let id = openId else { return nil }
        let revision = evidenceRevision
        let evidence: ScratchSourceEvidence? = try await core.request(
            "scratchpad_source_evidence", ScratchLinkParams(id: id, source: source.target))
        guard openId == id, evidenceRevision == revision else {
            throw CoreError.remote(.string("The source changed. Open it again."))
        }
        return evidence
    }

    /// Notes, meetings and people matching `query`, ten of each at most, so
    /// tasks and dictations in the shared search never take a source's place.
    func searchSources(_ query: String) async throws -> [ScratchSourceCandidate] {
        async let notes = searchSources(query, scope: "notes")
        async let meetings = searchSources(query, scope: "meetings")
        async let people = searchSources(query, scope: "people")
        return try await notes + meetings + people
    }

    private func searchSources(_ query: String, scope: String) async throws -> [ScratchSourceCandidate] {
        let page: ScratchSourceSearchPage = try await core.request(
            "sona_query_search",
            ["scope": .string(scope), "query": .string(query), "limit": .number(10), "cursor": .null] as [String: JSONValue]
        )
        return page.entries
    }

    func link(_ target: ScratchSourceRef) async -> Bool {
        guard await flush(), let id = openId else { return false }
        do {
            let result: ScratchNoteMemory = try await core.request(
                "scratchpad_link", ScratchLinkParams(id: id, source: target))
            guard openId == id else { return false }
            memory = result
            error = nil
            return true
        } catch {
            self.error = error.localizedDescription
            return false
        }
    }

    func unlink(_ source: ScratchSource) async {
        guard let id = openId else { return }
        do {
            try await core.request("scratchpad_unlink", ScratchLinkParams(id: id, source: source.target))
            await loadMemory()
        } catch {
            self.error = error.localizedDescription
        }
    }

    func closeVersion() { viewedVersion = nil }

    func openSubject(id: String) async {
        guard await flush() else { return }
        do {
            guard let page = try await subject(id: id) else {
                error = "This subject no longer exists."
                return
            }
            openedSubject = page
        } catch { self.error = error.localizedDescription }
    }

    func closeSubject() { openedSubject = nil }

    func prepareSynthesis(_ targets: [ScratchSourceRef]) async throws -> ScratchSynthesisDraft {
        guard !synthesizing, await flush() else {
            throw CoreError.remote(.string(error ?? "Save the current note first."))
        }
        synthesizing = true
        defer { synthesizing = false }
        return try await core.request("scratchpad_prepare_synthesis", ScratchSynthesisParams(sources: targets))
    }

    func manualReview(_ targets: [ScratchSourceRef]) async throws -> ScratchSynthesisDraft {
        guard await flush() else { throw CoreError.remote(.string(error ?? "Save the current note first.")) }
        let sources: [ScratchReviewSource] = try await core.request(
            "scratchpad_review_sources", ScratchSynthesisParams(sources: targets))
        return ScratchSynthesisDraft(body: "", sources: sources, authorship: "explicit_note")
    }

    func reviewCandidates(period: String) async throws -> ScratchReviewCandidates {
        try await core.request("scratchpad_review_candidates", ["period": period])
    }

    func acceptSynthesis(_ draft: ScratchSynthesisDraft) async -> Bool {
        guard !synthesizing, await flush() else { return false }
        synthesizing = true
        defer { synthesizing = false }
        do {
            let note: ScratchNote = try await core.request("scratchpad_accept_synthesis", ScratchAcceptParams(draft: draft))
            merge(note)
            guard await flush() else { return false }
            take(note)
            return true
        } catch {
            self.error = error.localizedDescription
            return false
        }
    }

    func capturePassage(meetingId: String, segmentId: String, excerpt: String, personId: String?, body: String) async -> Bool {
        guard await flush() else { return false }
        do {
            let note: ScratchNote = try await core.request("scratchpad_capture_passage",
                ScratchPassageParams(meetingId: meetingId, segmentId: segmentId, excerpt: excerpt, personId: personId, body: body))
            merge(note)
            guard await flush() else { return false }
            take(note)
            return true
        } catch {
            self.error = error.localizedDescription
            return false
        }
    }

    func subjects() async throws -> [ScratchSubject] {
        try await core.request("scratchpad_subjects")
    }

    func subject(id: String) async throws -> ScratchSubjectPage? {
        try await core.request("scratchpad_subject", ScratchIdParams(id: id))
    }

    func createSubject(title: String) async throws -> ScratchSubject {
        try await core.request("scratchpad_subject_create", ["title": title])
    }

    func subjectNote(id: String, noteId: String, action: String) async throws -> ScratchSubjectPage {
        guard await flush() else { throw CoreError.remote(.string(error ?? "Save the current note first.")) }
        return try await core.request("scratchpad_subject_note", ScratchSubjectNoteParams(id: id, noteId: noteId, action: action))
    }

    func deleteSubject(id: String) async throws {
        try await core.request("scratchpad_subject_delete", ScratchIdParams(id: id))
    }

    /// The notes filed under cycle `number`, newest modified first.
    func cycleNotes(_ number: Int64) async throws -> [ScratchNote] {
        try await core.request("scratchpad_cycle_notes", ScratchCycleParams(number: number))
    }

    /// Files note `id` under cycle `number`, or takes it off.
    func fileUnderCycle(_ id: String, number: Int64, filed: Bool) async throws {
        try await core.request(filed ? "scratchpad_link_cycle" : "scratchpad_unlink_cycle",
                               ScratchCycleLinkParams(id: id, number: number))
    }

    /// The agents the open personal document is shared with.
    func loadCollaborators() async {
        let current = session
        guard let id = openId, saved?.personal == true else {
            collaborators = []
            return
        }
        do {
            let loaded: [ScratchCollaborator] = try await core.request(
                "scratchpad_collaborators", ScratchIdParams(id: id))
            guard current == session else { return }
            collaborators = loaded
        } catch {
            guard current == session else { return }
            self.error = error.localizedDescription
        }
    }

    /// Shares the open personal document with `agent` at `role`, changes the
    /// role it has, or with no role takes the agent off.
    func share(agent: String, role: ScratchNoteRole?) async throws {
        guard let id = openId else { return }
        collaborators = try await core.request(
            "scratchpad_share", ScratchShareParams(id: id, agent: agent, role: role))
    }

    /// Takes the open note back into the personal space: off every project,
    /// task and cycle it was filed under, private again.
    func makePrivate() async {
        guard let id = openId else { return }
        do {
            let note: ScratchNote = try await core.request("scratchpad_make_personal", ScratchIdParams(id: id))
            merge(note)
            saved = note
            error = nil
            await loadCollaborators()
            await loadMemory()
        } catch {
            self.error = error.localizedDescription
        }
    }

    /// Reads the open note again once it was filed elsewhere, so a moved
    /// personal document shows as the ordinary note it now is.
    func refreshOpen() async {
        await load()
        guard let id = openId, let note = notes.first(where: { $0.id == id }) else { return }
        saved = note
        await loadCollaborators()
        await loadMemory()
    }

    private func isBlank(_ text: String) -> Bool {
        text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }
}

private struct ScratchCycleParams: Encodable {
    let number: Int64
}

private struct ScratchCycleLinkParams: Encodable {
    let id: String
    let number: Int64
}

enum ScratchNoteRole: String, Codable, CaseIterable, Identifiable {
    case view, comment, edit
    var id: String { rawValue }

    var title: String {
        switch self {
        case .view: "Can view"
        case .comment: "Can comment"
        case .edit: "Can edit"
        }
    }
}

/// One agent a personal document is shared with.
struct ScratchCollaborator: Decodable, Identifiable, Equatable {
    let agent: String
    let role: ScratchNoteRole
    let addedAtMs: Int64
    var id: String { agent.lowercased() }
}

private struct ScratchShareParams: Encodable {
    let id: String
    let agent: String
    let role: ScratchNoteRole?
}

extension AppModel {
    /// A note about a project, held as one of its sources and opened to write in.
    /// The note still opens when the link is refused.
    func newNote(about project: PlanningProject) {
        newDocument(titled: project.title, of: "project") { id in
            try await self.projects.linkSource(targetKind: .project, targetId: project.id, sourceKind: .note,
                                               sourceId: id, atMs: nil, operationId: UUID().uuidString.lowercased())
        }
    }

    /// A note about cycle `number`, filed under it and opened to write in.
    func newNote(aboutCycle number: Int64, titled title: String) {
        newDocument(titled: title, of: "cycle") { id in
            try await self.scratchpad.fileUnderCycle(id, number: number, filed: true)
        }
    }

    private func newDocument(titled title: String, of kind: String, file: @escaping (String) async throws -> Void) {
        Task {
            let note: ScratchNote
            do {
                note = try await core.request("scratchpad_create", ["body": "\(title)\n\n"])
            } catch {
                workFocus.announce(error.localizedDescription, undoes: false)
                return
            }
            do {
                try await file(note.id)
            } catch {
                workFocus.announce("The note couldn’t be linked to the \(kind). \(error.localizedDescription)", undoes: false)
            }
            open(link: "sona://note/\(note.id)")
        }
    }
}
