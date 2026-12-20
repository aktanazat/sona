import AppKit
import Foundation
import Observation

enum WorkDomain: String, Decodable, CaseIterable {
    case board, counts, views, cycles, sessions, favorites, subscriptions, follows, inbox, bin, inboxSettings, archive
    case details, sessionDetails, projectViews, initiatives, projectTemplates, comments, loops
}

/// The complete tracker is shared by search, pickers, navigation and undo.
/// A scoped read does not replace it: the queue still needs offscreen rows
/// and their current revisions, including archived and snoozed work.
@MainActor
@Observable
final class WorkStore {
    private(set) var items: [WorkItemRow]? {
        didSet {
            childrenIndex = nil
            itemIndex = nil
            projectIndex = nil
            cycleIndex = nil
        }
    }
    @ObservationIgnored private var childrenIndex: [String: [WorkItemRow]]?
    @ObservationIgnored private var itemIndex: [String: WorkItemRow]?
    @ObservationIgnored private var projectIndex: [String: [Int]]?
    @ObservationIgnored private var cycleIndex: [Int64: [Int]]?

    func rows(inProject id: String) -> [WorkItemRow] {
        guard let rows = items else { return [] }
        if projectIndex == nil {
            var grouped: [String: [Int]] = [:]
            for (index, row) in rows.enumerated() {
                if let project = row.projectId { grouped[project, default: []].append(index) }
            }
            projectIndex = grouped
        }
        return projectIndex?[id]?.map { rows[$0] } ?? []
    }

    func rows(inCycle number: Int64) -> [WorkItemRow] {
        guard let rows = items else { return [] }
        if cycleIndex == nil {
            var grouped: [Int64: [Int]] = [:]
            for (index, row) in rows.enumerated()
            where row.archivedAtMs == nil && row.status != .triage && row.status != .duplicate {
                if let cycle = row.cycle { grouped[cycle, default: []].append(index) }
            }
            cycleIndex = grouped
        }
        return cycleIndex?[number]?.map { rows[$0] } ?? []
    }

    static func personRows(core: Core, personId: String) async throws -> (owned: [WorkItemRow], owed: [WorkItemRow]) {
        let rows: [PersonTaskRow] = try await core.request("work_person_rows", PersonRowsParams(personId: personId))
        var owned: [WorkItemRow] = []
        var owed: [WorkItemRow] = []
        for row in rows {
            if row.owned { owned.append(row.item) }
            if row.owed { owed.append(row.item) }
        }
        return (owned, owed)
    }

    func item(for id: String) -> WorkItemRow? {
        guard let rows = items else { return nil }
        if itemIndex == nil {
            itemIndex = Dictionary(rows.lazy.map { ($0.id, $0) }, uniquingKeysWith: { first, _ in first })
        }
        return itemIndex?[id]
    }

    func visibleChildren(of parent: String) -> [WorkItemRow] {
        let rows = items
        if childrenIndex == nil {
            var groups: [String: [WorkItemRow]] = [:]
            for row in rows ?? [] where row.archivedAtMs == nil {
                if let id = row.parentId { groups[id, default: []].append(row) }
            }
            for key in groups.keys { groups[key]?.sort { $0.number < $1.number } }
            childrenIndex = groups
        }
        return childrenIndex?[parent] ?? []
    }
    private(set) var labels: [WorkLabel] = []
    private(set) var projects: [WorkProjectChoice] = []
    private(set) var people: [WorkPersonChoice] = []
    /// What Sona suggests for each item in triage, by item id.
    private(set) var suggestions: [String: [WorkFieldSuggestion]] = [:]
    /// Changes agents proposed for each item, by item id, oldest first.
    private(set) var proposals: [String: [WorkProposal]] = [:]
    /// Note, description and update edits automations proposed, oldest first.
    private(set) var documentProposals: [WorkDocProposal] = []
    /// Fields Sona filled by itself on items in Triage, by item id.
    private(set) var autoApplied: [String: [WorkAutoApplied]] = [:]
    /// False while the conversations cannot be opened: the list holds every
    /// item, but no meeting details and no people to choose.
    private(set) var conversationsAvailable = true
    private(set) var counts: WorkCounts?
    private(set) var views: [WorkView] = []
    /// Every cycle, oldest first, and how long they run.
    private(set) var cycles: [WorkCycle] = []
    private(set) var cycleSettings: WorkCycleSettings?
    /// The tasks a cycle usually finishes, from the last three that ended.
    private(set) var cycleCapacity: Int?
    private(set) var loading = false
    var listError: String? {
        WorkDomain.allCases.lazy.filter { $0 != .archive }.compactMap { self.readErrors[$0] }.first
    }
    private var readErrors: [WorkDomain: String] = [:]
    private(set) var mutationError: String?
    /// Each shown task's full read, by item id: the main window's open task
    /// and any task open in a window of its own.
    private(set) var details: [String: WorkItemDetail] = [:]
    private(set) var detailErrors: [String: String] = [:]
    private(set) var working: [String: WorkSession] = [:]
    private(set) var sessions: [String: [WorkSession]] = [:]
    private(set) var sessionsError: String?
    /// The words Sona listens for, oldest first.
    private(set) var watches: [WorkWatch] = []
    /// What `undo` would take back.
    private(set) var undoTitle: String?
    /// Starred tasks, projects, saved views and people, each at its place in
    /// its folder or at the top.
    private(set) var favorites: [WorkFavorite] = []
    /// The favorites folders, at their places at the top.
    private(set) var favoriteFolders: [WorkFavoriteFolder] = []
    /// The tasks the inbox follows, by item id.
    private(set) var subscriptions: [String: WorkSubscription] = [:]
    /// The projects, saved views and notes the inbox follows.
    private(set) var follows: [WorkFollow] = []
    /// Every notice not archived, snoozed ones too, newest first.
    private(set) var notifications: [WorkNotification] = [] {
        didSet { updateDockBadge() }
    }
    /// Whether the Dock icon shows the unread count.
    private(set) var dockBadge = true {
        didSet { updateDockBadge() }
    }
    /// Archived and deleted tasks, once the archive page has asked.
    private(set) var archive: WorkArchiveList?
    private(set) var archiveError: String?
    /// Tasks in Recently deleted by id, so a notice about one can still name it.
    private(set) var binned: [String: WorkBinned] = [:]
    /// The moment the lists are drawn at. It moves when work changes and on
    /// its own when a snooze ends, a wait comes due or the day turns, so
    /// work comes back on time with nobody touching the window.
    private(set) var now = TaskDates.now()

    @ObservationIgnored private let core: Core
    @ObservationIgnored private var refreshing = false
    @ObservationIgnored private var dirty: Set<WorkDomain> = []
    @ObservationIgnored private var detailIDs: Set<String> = []
    @ObservationIgnored private var sessionIDs: Set<String> = []
    @ObservationIgnored private var everyDetail = false
    @ObservationIgnored private var everySession = false
    @ObservationIgnored private var mutationGeneration = 0
    /// How many views show each task's detail; a refresh reads these again.
    @ObservationIgnored private var detailViewers: [String: Int] = [:]
    @ObservationIgnored private var detailReads: [String: Int] = [:]
    @ObservationIgnored private var detailTicket = 0
    @ObservationIgnored private var queue: Task<Void, Never>?
    @ObservationIgnored private var pending = 0
    @ObservationIgnored private var undoStack: [Undo] = []
    @ObservationIgnored private var undoSerial = 0
    @ObservationIgnored private var alarm: Task<Void, Never>?
    @ObservationIgnored private var sessionReads: [String: Int] = [:]
    @ObservationIgnored private var viewsLoaded = false
    @ObservationIgnored private var archiveAsked = false

    private static let base: Set<WorkDomain> = [
        .board, .counts, .views, .cycles, .sessions, .favorites, .subscriptions, .follows, .inbox,
        .bin, .inboxSettings, .archive, .details, .sessionDetails
    ]
    private static let taskChange: Set<WorkDomain> = [.board, .counts, .inbox, .cycles, .archive, .details]
    private static let everything = WorkQuery(includeArchived: true, includeSnoozed: true, includeCycles: false)

    init(core: Core) {
        self.core = core
        core.observe("work-changed") { [weak self] line in
            guard let self else { return }
            let change: WorkChange? = try? Core.payload(line)
            self.invalidate(change?.domains ?? Self.base, ids: change?.ids ?? [])
        }
        core.observe("planning-changed-event") { [weak self] line in
            guard let self else { return }
            let change: PlanningChange? = try? Core.payload(line)
            if let domains = change?.domains {
                if domains.contains(.workChoices) {
                    self.invalidate([.board])
                    let changed = change?.projectId
                    let affected = self.details.values.filter { changed == "" || $0.item.projectId == changed }.map(\.item.id)
                    if !affected.isEmpty { self.invalidate([.details], ids: affected) }
                }
                if domains.contains(.inbox) { self.invalidate([.inbox]) }
            } else {
                self.invalidate(Self.base)
            }
        }
        core.observe(CoreEvent.meetingRemoved) { [weak self] _ in
            self?.invalidate([.board, .archive, .inbox, .details])
        }
        core.observe(CoreEvent.peopleArtifactChanged) { [weak self] line in
            let event: PeopleArtifactChange? = try? Core.payload(line)
            if event?.sessionId == nil, event?.workChoicesChanged != false {
                self?.invalidate([.board, .archive, .details])
            }
        }
        core.observe("work-watches-changed") { [weak self] _ in
            Task { await self?.loadWatches() }
        }
    }

    func start() async {
        await refresh()
        await loadWatches()
        await adoptPinnedViews()
    }

    func refresh() async {
        markDirty(Self.base)
        await drain()
    }

    private func markDirty(_ domains: Set<WorkDomain>, ids: [String] = []) {
        let domains = domains.intersection(Self.base)
        dirty.formUnion(domains)
        if domains.contains(.details) {
            if ids.isEmpty { everyDetail = true } else { detailIDs.formUnion(ids) }
        }
        if domains.contains(.sessionDetails) {
            if ids.isEmpty { everySession = true } else { sessionIDs.formUnion(ids) }
        }
    }

    private func invalidate(_ domains: Set<WorkDomain>, ids: [String] = []) {
        markDirty(domains, ids: ids)
        scheduleRead()
    }

    private func scheduleRead() {
        guard pending == 0, !refreshing, !dirty.isEmpty else { return }
        Task { await drain() }
    }

    private func drain() async {
        guard pending == 0, !refreshing, !dirty.isEmpty else { return }
        refreshing = true
        defer {
            refreshing = false
            loading = false
        }
        while pending == 0, !dirty.isEmpty {
            let domains = dirty
            let detail = detailViewers.keys.filter { everyDetail || affectedDetail($0, by: detailIDs) }
            let session = detailViewers.keys.filter { everySession || sessionIDs.contains($0) }
            dirty = []
            detailIDs = []
            sessionIDs = []
            everyDetail = false
            everySession = false
            if domains.contains(.board) { loading = true }
            await withTaskGroup(of: Void.self) { group in
                for domain in domains where domain != .details && domain != .sessionDetails {
                    group.addTask { await self.load(domain) }
                }
                for id in detail { group.addTask { await self.loadDetail(id) } }
                for id in session { group.addTask { await self.loadSessions(id) } }
            }
        }
    }

    private func affectedDetail(_ id: String, by changed: Set<String>) -> Bool {
        if changed.contains(id) { return true }
        guard !changed.isEmpty, let detail = details[id] else { return false }
        return detail.parent.map { changed.contains($0.id) } == true
            || detail.subTasks.contains { changed.contains($0.id) }
            || detail.relations.contains { changed.contains($0.fromId) || changed.contains($0.toId) }
    }

    func showDetail(_ id: String) {
        detailViewers[id, default: 0] += 1
    }

    func hideDetail(_ id: String) {
        let left = (detailViewers[id] ?? 1) - 1
        detailViewers[id] = left > 0 ? left : nil
        guard left <= 0 else { return }
        details[id] = nil
        detailErrors[id] = nil
        detailReads[id] = nil
    }

    func loadDetail(_ id: String) async {
        detailTicket += 1
        let read = detailTicket
        detailReads[id] = read
        let generation = mutationGeneration
        do {
            let result: WorkItemDetail = try await core.request("work_item", IdParams(id: id))
            guard detailReads[id] == read else { return }
            if pending > 0 || generation != mutationGeneration {
                invalidate([.details], ids: [id])
                if details[id] != nil { return }
            }
            details[id] = result
            detailErrors[id] = nil
            fold(result.item)
        } catch {
            guard detailReads[id] == read else { return }
            details[id] = nil
            detailErrors[id] = error.localizedDescription
        }
    }

    /// A change written elsewhere can reach the item's own read before the
    /// list's; the newer row wins so every view of the task agrees.
    private func fold(_ fresh: WorkItemRow) {
        guard var rows = items, let index = rows.firstIndex(where: { $0.id == fresh.id }),
              rows[index].revision < fresh.revision else { return }
        rows[index] = fresh
        items = rows
        keepTime()
    }

    /// Posts a comment, then puts `files` on it. False when the comment was
    /// not saved; a file that fails leaves its reason in `mutationError`.
    func addComment(on itemId: String, body: String, replyTo: String? = nil, files: [URL] = []) async -> Bool {
        let comment: WorkComment
        do {
            comment = try await core.request("work_comment_add", CommentAddParams(
                operationId: Self.newId(), itemId: itemId, body: body, replyTo: replyTo))
            mutationError = nil
        } catch {
            mutationError = error.localizedDescription
            return false
        }
        if files.isEmpty {
            await loadDetail(itemId)
        } else {
            _ = await attach(files.map { .file($0) }, to: itemId, comment: comment.id)
        }
        return true
    }

    func editComment(_ id: String, on itemId: String, body: String) async -> Bool {
        await write(on: itemId, "work_comment_edit", CommentEditParams(operationId: Self.newId(), id: id, body: body))
    }

    func deleteComment(_ id: String, on itemId: String) async -> Bool {
        await write(on: itemId, "work_comment_delete", OperationIdParams(operationId: Self.newId(), id: id))
    }

    /// Copies a task beside it, with its sub-tasks when asked; hands back
    /// the copy.
    func copyTask(_ id: String, withSubtasks: Bool) async -> WorkItem? {
        do {
            let copies: [WorkItem] = try await core.request("work_copy", CopyParams(
                operationId: Self.newId(), id: id, withSubtasks: withSubtasks))
            mutationError = nil
            return copies.first
        } catch {
            mutationError = error.localizedDescription
            return nil
        }
    }

    /// Puts the user's emoji on a comment or a task, or takes it off;
    /// hands back every reaction on it.
    func react(_ subject: WorkReactionSubject, _ id: String, _ emoji: String, on: Bool) async -> [WorkReaction]? {
        do {
            let reactions: [WorkReaction] = try await core.request("work_react", ReactParams(
                operationId: Self.newId(), subject: subject, id: id, emoji: emoji, on: on))
            mutationError = nil
            return reactions
        } catch {
            mutationError = error.localizedDescription
            return nil
        }
    }

    func resolveComment(_ id: String, on itemId: String, resolved: Bool) async -> Bool {
        await write(on: itemId, "work_comment_resolve", CommentResolveParams(
            operationId: Self.newId(), id: id, resolved: resolved))
    }

    func attach(_ sources: [WorkAttachmentSource], to itemId: String, comment commentId: String? = nil) async -> Int {
        let had = Set(details[itemId]?.attachments.map(\.id) ?? [])
        var failure: String?
        var repeats = 0
        for source in sources {
            do {
                var params = source.params(itemId: itemId, operationId: Self.newId())
                params.commentId = commentId
                let made: WorkAttachment = try await core.request(source.method, params)
                if had.contains(made.id) { repeats += 1 }
            } catch {
                failure = error.localizedDescription
            }
        }
        mutationError = failure
        await loadDetail(itemId)
        return repeats
    }

    func renameAttachment(_ attachment: WorkAttachment, to title: String) async -> Bool {
        await write(on: attachment.itemId, "work_attachment_rename", AttachmentRenameParams(
            operationId: Self.newId(), id: attachment.id, title: title))
    }

    /// Puts `metadata` in place of the attachment's key-value facts.
    func setAttachmentMetadata(_ attachment: WorkAttachment, to metadata: [String: String]) async -> Bool {
        await write(on: attachment.itemId, "work_attachment_metadata_set", AttachmentMetadataParams(
            operationId: Self.newId(), id: attachment.id, metadata: metadata))
    }

    func detach(_ attachment: WorkAttachment) async -> Bool {
        let kept: WorkAttachmentSource?
        if let url = attachment.linkURL, attachment.kind == .link {
            kept = .link(url.absoluteString, title: attachment.title, subtitle: attachment.subtitle)
        } else if let file = attachment.fileURL {
            let folder = FileManager.default.temporaryDirectory
                .appending(path: "sona-detached/\(Self.newId())", directoryHint: .isDirectory)
            let copy = folder.appending(path: attachment.originalName ?? file.lastPathComponent)
            do {
                try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
                try FileManager.default.copyItem(at: file, to: copy)
                kept = .file(copy, title: attachment.title)
            } catch {
                kept = nil
            }
        } else {
            kept = nil
        }
        let done = await write(on: attachment.itemId, "work_attachment_detach", OperationIdParams(
            operationId: Self.newId(), id: attachment.id))
        if done, let kept {
            _ = remember("Removed \(attachment.title)", .reattach(attachment.itemId, kept))
        }
        return done
    }

    private func write<P: Encodable & Sendable>(on itemId: String, _ method: String, _ params: P) async -> Bool {
        do {
            try await core.request(method, params)
            mutationError = nil
            await loadDetail(itemId)
            return true
        } catch {
            mutationError = error.localizedDescription
            return false
        }
    }

    func loadSessions(_ itemId: String) async {
        let ticket = (sessionReads[itemId] ?? 0) + 1
        sessionReads[itemId] = ticket
        do {
            let listed: [WorkSession] = try await core.request("work_sessions", SessionsParams(itemId: itemId, open: false))
            var full: [WorkSession] = []
            for session in listed {
                full.append(try await core.request("work_session", IdParams(id: session.id)))
            }
            guard ticket == sessionReads[itemId] else { return }
            sessions[itemId] = full
            sessionsError = nil
        } catch {
            guard ticket == sessionReads[itemId] else { return }
            sessionsError = error.localizedDescription
        }
    }

    func stopSession(_ id: String) async -> Bool {
        await sessionWrite("work_session_stop", OperationIdParams(operationId: Self.newId(), id: id))
    }

    func replySession(_ id: String, body: String?, value: String?) async -> Bool {
        await sessionWrite("work_session_reply", SessionReplyParams(
            operationId: Self.newId(), id: id, body: body, value: value))
    }

    private func sessionWrite<P: Encodable & Sendable>(_ method: String, _ params: P) async -> Bool {
        do {
            let session: WorkSession = try await core.request(method, params)
            sessionReads[session.itemId, default: 0] += 1
            mutationError = nil
            if var list = sessions[session.itemId], let at = list.firstIndex(where: { $0.id == session.id }) {
                list[at] = session
                sessions[session.itemId] = list
            }
            if working[session.itemId]?.id == session.id {
                working[session.itemId] = session.isOpen ? session : nil
            }
            return true
        } catch {
            mutationError = error.localizedDescription
            return false
        }
    }

    /// New tasks under `parentId`, one per title, in the parent's project.
    /// `made` runs once they exist.
    func createSubtasks(under parentId: String, titles: [String], made: @escaping @MainActor () -> Void = {}) {
        let titles = titles.map { $0.trimmingCharacters(in: .whitespaces) }.filter { !$0.isEmpty }
        guard let parent = rows([parentId]).first, !titles.isEmpty else { return }
        let inputs = titles.map { WorkItemInput(title: $0, projectId: parent.projectId) }
        enqueue {
            do {
                let _: [WorkItem] = try await self.core.request("work_subtask_create", SubtaskParams(
                    operationId: Self.newId(), parentId: parentId, inputs: inputs))
                made()
            } catch {
                self.mutationError = error.localizedDescription
            }
            self.markDirty(Self.taskChange, ids: [parentId])
        }
    }

    func setParent(of id: String, to parentId: String?) {
        guard id != parentId else { return }
        update([id], WorkPatch(parentId: parentId.map { .set($0) } ?? .clear))
    }

    // MARK: Changes

    /// A wait was just asked about: it leaves Follow up at once, and the
    /// read that follows says when it comes back.
    func nudged(_ id: String) {
        guard let before = rows([id]).first else { return }
        let asked = TaskDates.now()
        edit([id]) { $0.followUpAtMs = asked + 7 * 86_400_000 }
        enqueue {
            do {
                try await self.core.request("work_nudged", IdParams(id: id))
            } catch {
                self.edit([id]) { $0.followUpAtMs = before.followUpAtMs }
                self.mutationError = error.localizedDescription
            }
        }
    }

    func update(_ ids: [String], _ patch: WorkPatch) {
        let before = rows(ids)
        guard !before.isEmpty else { return }
        let undoable = patch.status == nil || !before.contains { $0.status == .duplicate }
        let undo = undoable
            ? remember(Self.describe(patch, count: before.count), .patches(Self.reversal(of: patch, on: before)))
            : nil
        send(patch, to: before.map(\.id), undo: undo)
    }

    func archive(_ ids: [String]) {
        let ids = rows(ids).filter { $0.archivedAtMs == nil }.map(\.id)
        guard !ids.isEmpty else { return }
        setArchived(ids, true, undo: remember(Self.counted("Archived", ids.count), .restore(ids)))
    }

    func restore(_ ids: [String]) {
        let ids = rows(ids).filter { $0.archivedAtMs != nil }.map(\.id)
        guard !ids.isEmpty else { return }
        setArchived(ids, false, undo: remember(Self.counted("Restored", ids.count), .archive(ids)))
    }

    /// Says each task still stands, which changes nothing but its last
    /// touch, so there is nothing to take back.
    func keep(_ ids: [String]) {
        let ids = rows(ids).map(\.id)
        guard !ids.isEmpty else { return }
        let now = ProjectsStore.milliseconds(.now)
        change(ids, undo: nil, { row in row.updatedAtMs = now }) { operationId, rows in
            try await self.core.request("work_keep", IdsParams(operationId: operationId, ids: rows.map(\.id)))
        }
    }

    /// Moves tasks in the manual order, keeping their order among themselves.
    func move(_ ids: [String], to place: WorkPlace) {
        let moving = rows(ids).sorted { ($0.sortOrder, $0.number) < ($1.sortOrder, $1.number) }
        guard !moving.isEmpty else { return }
        let ids = moving.map(\.id)
        let moved = Set(ids)
        let others = (items ?? []).filter { !moved.contains($0.id) }.map(\.sortOrder)
        let slot = Dictionary(uniqueKeysWithValues: ids.enumerated().map { ($1, Double($0)) })
        change(ids, undo: nil, { row in
            let index = slot[row.id] ?? 0
            switch place {
            case .top: row.sortOrder = (others.min() ?? 0) - Double(ids.count) + index
            case .bottom: row.sortOrder = (others.max() ?? 0) + 1 + index
            case .before, .after: break
            }
        }) { operationId, _ in
            try await self.core.request("work_move", MoveParams(operationId: operationId, ids: ids, place: place))
        }
    }

    /// Books the next free hour before the task is due in the Sona
    /// calendar. The row stops reading at risk at once; the hour shows
    /// when the calendar answers.
    func book(_ id: String) {
        guard let before = rows([id]).first, before.status.isOpen, before.timeBlock == nil else { return }
        let undo = remember("Booked time for 1 task", .unbook(id))
        edit([id]) { $0.atRisk = false }
        enqueue {
            do {
                let block: WorkTimeBlock = try await self.core.request(
                    "work_time_block", OperationIdParams(operationId: Self.newId(), id: id))
                self.edit([id]) { $0.timeBlock = block }
            } catch {
                self.edit([id]) { $0.atRisk = before.atRisk }
                self.forget(undo)
                self.mutationError = error.localizedDescription
            }
        }
    }

    func saveCycleSettings(_ settings: WorkCycleSettings) {
        guard let before = cycleSettings, before != settings else { return }
        cycleSettings = settings
        enqueue {
            do {
                let saved: WorkCycles = try await self.core.request(
                    "work_cycle_settings_save", CycleSettingsParams(operationId: Self.newId(), settings: settings))
                self.cycleSettings = saved.settings
                self.cycles = saved.cycles
                self.cycleCapacity = saved.capacity
            } catch {
                self.cycleSettings = before
                self.mutationError = error.localizedDescription
            }
        }
    }

    /// Names a cycle; an empty name goes back to its number.
    func renameCycle(_ number: Int64, to name: String) {
        changeCycles("work_cycle_save", CycleSaveParams(
            operationId: Self.newId(), number: number, name: name.trimmingCharacters(in: .whitespacesAndNewlines)))
    }

    /// Sets a cycle's goal/description; an empty string clears it.
    func describeCycle(_ number: Int64, to description: String) {
        changeCycles("work_cycle_save", CycleDescribeParams(
            operationId: Self.newId(), number: number, description: description.trimmingCharacters(in: .whitespacesAndNewlines)))
    }

    /// Moves a cycle's unfinished work into the cycle under way, or the next.
    func rolloverCycle(_ number: Int64) {
        changeCycles("work_cycle_rollover", CycleNumberParams(operationId: Self.newId(), number: number))
    }

    /// Starts a cycle today, ending the one before it now.
    func startCycleToday(_ number: Int64) {
        changeCycles("work_cycle_start_today", CycleNumberParams(operationId: Self.newId(), number: number))
    }

    /// Moves a cycle's days; `lastDay` is the last day it runs. The core
    /// keeps a cycle under way on its start and off its neighbours.
    func moveCycle(_ number: Int64, firstDay: Date?, lastDay: Date) {
        let calendar = Calendar.current
        let end = calendar.date(byAdding: .day, value: 1, to: calendar.startOfDay(for: lastDay)) ?? lastDay
        changeCycles("work_cycle_save", CycleMoveParams(
            operationId: Self.newId(), number: number,
            startDay: firstDay.map(CycleFormat.dayText), endDay: CycleFormat.dayText(end)))
    }

    /// Every cycle as an iCalendar file's text.
    func cycleCalendar() async throws -> String {
        try await core.request("work_cycle_calendar")
    }

    /// The newest changes across tasks, projects, cycles, views, labels,
    /// notes, meetings and comments, oldest first.
    func recentChanges(limit: Int = 60) async throws -> WorkChangePage {
        try await core.request("work_changes", RecentChangesParams(limit: limit, latest: true))
    }

    private func changeCycles<P: Encodable & Sendable>(_ method: String, _ params: P) {
        enqueue {
            do {
                let saved: WorkCycles = try await self.core.request(method, params)
                self.cycleSettings = saved.settings
                self.cycles = saved.cycles
                self.cycleCapacity = saved.capacity
            } catch {
                self.mutationError = error.localizedDescription
            }
        }
    }

    /// Scope, started and done as each day of a cycle ended, frozen once it closed.
    func progress(of number: Int64) async throws -> WorkCycleProgress {
        try await core.request("work_cycle", CycleParams(number: number))
    }

    /// Lead time and triage time over the last `days`, for the tasks `query` keeps.
    func insights(_ query: WorkQuery, days: Int) async throws -> WorkInsights {
        try await core.request("work_insights", InsightsParams(query: query, days: days))
    }

    var currentCycle: WorkCycle? { cycles.first { $0.state == .current } }

    /// The first cycle after the current one, past any cooldown.
    var nextCycle: WorkCycle? {
        guard let current = currentCycle else { return nil }
        return cycles.filter { $0.startsAtMs >= current.endsAtMs }.min { $0.startsAtMs < $1.startsAtMs }
    }

    private(set) var cleaningTriage = false

    func cleanTriage(force: Bool = false) async -> Result<WorkTriageCleanReport, Error> {
        guard !cleaningTriage else {
            return .failure(NSError(domain: "Sona.Triage", code: 1, userInfo: [
                NSLocalizedDescriptionKey: "Triage cleanup is already running."
            ]))
        }
        cleaningTriage = true
        defer { cleaningTriage = false }
        do {
            let report: WorkTriageCleanReport = try await core.request(
                "work_triage_clean", TriageCleanParams(force: force))
            await refresh()
            return .success(report)
        } catch {
            return .failure(error)
        }
    }

    private struct TriageCleanParams: Encodable {
        let force: Bool
    }

    func muteTriageMeeting(_ pattern: String, declineIds: [String]) async -> Result<Int, Error> {
        do {
            let count: Int = try await core.request(
                "work_triage_mute", TriageMuteParams(pattern: pattern, declineIds: declineIds))
            await refresh()
            return .success(count)
        } catch {
            return .failure(error)
        }
    }

    private struct TriageMuteParams: Encodable {
        let pattern: String
        let declineIds: [String]
    }

    func accept(_ ids: [String], applySuggestions: Bool) {
        let before = rows(ids).filter { $0.status == .triage }
        guard !before.isEmpty else { return }
        let touched = applySuggestions
            ? WorkPatch(status: .notStarted, projectId: .clear, owner: .nobody, dueAtMs: .clear)
            : WorkPatch(status: .notStarted)
        let undo = remember(Self.counted("Accepted", before.count), .patches(Self.reversal(of: touched, on: before)))
        let suggested = suggestions
        let now = ProjectsStore.milliseconds(.now)
        change(before.map(\.id), undo: undo, { row in
            if applySuggestions {
                for suggestion in suggested[row.id] ?? [] { self.take(suggestion, into: &row) }
            }
            row.status = .notStarted
            row.statusChangedAtMs = now
        }) { operationId, rows in
            try await self.core.request("work_triage_accept", AcceptParams(
                operationId: operationId, ids: rows.map(\.id), applySuggestions: applySuggestions))
        }
    }

    func decline(_ ids: [String], reason: String? = nil) {
        let reason = reason?.trimmingCharacters(in: .whitespacesAndNewlines)
        let before = rows(ids).filter { $0.status == .triage }
        guard !before.isEmpty else { return }
        let undo = remember(
            Self.counted("Declined", before.count), .patches(Self.reversal(of: WorkPatch(status: .canceled), on: before)))
        let now = ProjectsStore.milliseconds(.now)
        change(before.map(\.id), undo: undo, { row in
            row.status = .canceled
            row.statusChangedAtMs = now
        }) { operationId, rows in
            try await self.core.request("work_triage_decline", DeclineParams(
                operationId: operationId, ids: rows.map(\.id), reason: reason?.isEmpty == false ? reason : nil))
        }
    }

    func markDuplicate(_ id: String, of other: String) {
        let before = rows([id]).filter { $0.status != .duplicate }
        guard id != other, !before.isEmpty else { return }
        let undo = remember(
            "Marked as duplicate", .patches(Self.reversal(of: WorkPatch(status: .canceled), on: before)))
        let now = ProjectsStore.milliseconds(.now)
        change([id], undo: undo, { row in
            row.status = .duplicate
            row.duplicateOfId = other
            row.statusChangedAtMs = now
        }) { operationId, _ in
            let item: WorkItem = try await self.core.request("work_mark_duplicate", DuplicateParams(
                operationId: operationId, id: id, ofId: other))
            return [item]
        }
    }

    func acceptSuggestion(_ suggestion: WorkFieldSuggestion, on id: String) async {
        await decide("work_suggestion_accept", suggestion, on: id)
    }

    func dismissSuggestion(_ suggestion: WorkFieldSuggestion, on id: String) async {
        await decide("work_suggestion_dismiss", suggestion, on: id)
    }

    /// Accepts or declines an automation's proposed note or project edit;
    /// an accepted one lands in the automation's name.
    func decideDocProposal(_ proposal: WorkDocProposal, accept: Bool) async {
        documentProposals.removeAll { $0.id == proposal.id }
        do {
            let _: WorkDocProposal = try await core.request(
                accept ? "work_doc_proposal_accept" : "work_doc_proposal_reject",
                OperationIdParams(operationId: Self.newId(), id: proposal.id))
            mutationError = nil
        } catch {
            mutationError = error.localizedDescription
        }
        await refreshBoard()
    }

    /// Puts back a field Sona filled by itself, and stops it filling that
    /// suggestion again.
    func undoAutoApplied(_ applied: WorkAutoApplied) async {
        autoApplied[applied.taskId]?.removeAll { $0.id == applied.id }
        do {
            let _: WorkItem = try await core.request(
                "work_triage_undo", OperationIdParams(operationId: Self.newId(), id: applied.id))
            mutationError = nil
        } catch {
            mutationError = error.localizedDescription
        }
        await refreshBoard()
    }

    /// Puts back what one housekeeping notice reports Sona closed or
    /// archived; the notice moves to the archive.
    func undoBatch(_ notice: WorkNotification) async {
        do {
            let _: JSONValue = try await core.request(
                "work_housekeeping_undo", OperationIdParams(operationId: Self.newId(), id: notice.id))
            mutationError = nil
        } catch {
            mutationError = error.localizedDescription
        }
        markDirty(Self.taskChange)
        await drain()
    }

    private func decide(_ method: String, _ suggestion: WorkFieldSuggestion, on id: String) async {
        suggestions[id]?.removeAll { $0.id == suggestion.id }
        _ = await write(on: id, method, SuggestionParams(operationId: Self.newId(), id: id, suggestionId: suggestion.id))
        await refreshBoard()
    }

    func addRelation(from: String, to: String, kind: WorkRelationKind) {
        enqueue {
            do {
                let relation: WorkRelation = try await self.core.request("work_relation_add", RelationParams(
                    operationId: Self.newId(), fromId: from, toId: to, kind: kind))
                for id in [relation.fromId, relation.toId] {
                    guard var shown = self.details[id], !shown.relations.contains(where: { $0.id == relation.id })
                    else { continue }
                    shown.relations.append(relation)
                    self.details[id] = shown
                }
            } catch {
                self.mutationError = error.localizedDescription
            }
        }
    }

    func removeRelation(_ id: String) {
        let removed = details.values.lazy.flatMap(\.relations).first { $0.id == id }
        if let removed {
            for shown in [removed.fromId, removed.toId] { details[shown]?.relations.removeAll { $0.id == id } }
        }
        enqueue {
            do {
                try await self.core.request("work_relation_remove", OperationIdParams(operationId: Self.newId(), id: id))
            } catch {
                if let removed {
                    for shown in [removed.fromId, removed.toId] where self.details[shown] != nil {
                        self.details[shown]?.relations.append(removed)
                    }
                }
                self.mutationError = error.localizedDescription
            }
        }
    }

    /// An item's open proposals, oldest first: the open task's own read when
    /// it is that item, else the list's.
    func proposals(for id: String) -> [WorkProposal] {
        if let detail = details[id] { return detail.proposals }
        return proposals[id] ?? []
    }

    /// Accepts agents' proposals: the fields change at once, the core writes
    /// them in each agent's name, and undo sets them back.
    func acceptProposals(_ ids: [String]) {
        let taken = takeProposals(ids)
        guard !taken.isEmpty else { return }
        let patches = taken.reduce(into: [String: WorkPatch]()) { patches, proposal in
            Self.apply(proposal, to: &patches[proposal.itemId, default: WorkPatch()])
        }
        let before = rows(Array(patches.keys))
        let undoable = !before.contains { $0.status == .duplicate && patches[$0.id]?.status != nil }
        let reversal = before.flatMap { row in
            var touched = patches[row.id] ?? WorkPatch()
            if touched.projectId != nil { touched.milestoneId = .clear }
            return Self.reversal(of: touched, on: [row])
        }
        let undo = undoable ? remember(Self.accepted(taken), .patches(reversal)) : nil
        let now = ProjectsStore.milliseconds(.now)
        change(Array(patches.keys), undo: undo, { row in
            if let patch = patches[row.id] { self.patched(&row, patch, at: now) }
        }) { operationId, _ in
            do {
                return try await self.core.request(
                    "work_proposals_accept", IdsParams(operationId: operationId, ids: taken.map(\.id)))
            } catch {
                self.returnProposals(taken)
                throw error
            }
        }
    }

    /// Turns agents' proposals down; the tasks stay as they are.
    func rejectProposals(_ ids: [String]) {
        let taken = takeProposals(ids)
        guard !taken.isEmpty else { return }
        enqueue {
            do {
                try await self.core.request(
                    "work_proposals_reject", IdsParams(operationId: Self.newId(), ids: taken.map(\.id)))
            } catch {
                self.returnProposals(taken)
                self.mutationError = error.localizedDescription
            }
        }
    }

    /// Hands tasks to an agent, or takes them back with `nil`. The prompt the
    /// core writes for each lands on the clipboard, to paste into that agent.
    func delegate(_ ids: [String], to agent: String?) {
        let before = rows(ids)
        guard !before.isEmpty else { return }
        let noun = before.count == 1 ? "1 task" : "\(before.count) tasks"
        let title = agent.map { "Delegated \(noun) to \($0), prompt copied" } ?? "Took back \(noun)"
        let undo = remember(title, .delegate(before.map { (id: $0.id, agent: $0.doer?.agent) }))
        hand(before.map(\.id), to: agent, undo: undo) { prompts in
            let board = NSPasteboard.general
            board.clearContents()
            if !board.setString(prompts.joined(separator: "\n\n"), forType: .string) {
                self.mutationError = "The prompt could not be copied."
            }
        }
    }

    /// Hands one task to a coding agent and starts the agent on it in a terminal, in a
    /// folder picked for the task's project. When Sona's connection to that agent is on,
    /// the folder is added to it first, as Settings > Agents would, so the run shows on the
    /// task. A connection that is off stays off: turning it on would also bring back every
    /// agent and folder it held.
    func start(_ id: String, with agent: AgentLaunch) {
        guard let row = rows([id]).first, let folder = AgentLaunch.folder(for: row.projectId) else { return }
        let undo = remember("Started \(agent.name) on 1 task", .delegate([(id: row.id, agent: row.doer?.agent)]))
        enqueue {
            do {
                let settings: AgentBridgeAppSettings = try self.core.settings()
                guard let bridge = settings.agentBridge, bridge.masterEnabled, bridge.isEnabled(agent.bridgeAgent) else {
                    self.mutationError = "This run won't show here: turn on \(agent.name) in Settings > Agents."
                    return
                }
                let _: AgentBridgeSettings = try await self.core.request(
                    "authorize_agent_bridge_project", ["selectedPath": JSONValue.string(folder.path)])
            } catch {
                self.mutationError = "This run won't show here: \(error.localizedDescription)"
            }
        }
        hand([id], to: agent.name, undo: undo) { prompts in
            do {
                try agent.open(prompt: prompts[0], in: folder)
            } catch {
                self.mutationError = error.localizedDescription
            }
        }
    }

    /// Creates or changes a label; returns its id, which is in `labels` at once.
    @discardableResult
    func saveLabel(id: String?, name: String, hue: Double) -> String {
        let id = id ?? Self.newId()
        let before = labels.first { $0.id == id }
        place(WorkLabel(id: id, name: name, hue: hue, revision: before?.revision ?? 0,
                        group: before?.group, retiredAtMs: before?.retiredAtMs, scope: before?.scope ?? .all,
                        description: before?.description, groupMulti: before?.groupMulti ?? false))
        enqueue {
            do {
                let saved: WorkLabel = try await self.core.request("work_label_save", LabelParams(
                    operationId: Self.newId(), id: id, name: name, hue: hue))
                self.place(saved)
            } catch {
                if let before { self.place(before) } else { self.labels.removeAll { $0.id == id } }
                self.mutationError = error.localizedDescription
            }
        }
        return id
    }

    /// Says what a label is for; an empty text clears it. Label suggestions
    /// read it.
    func describeLabel(_ id: String, _ text: String) {
        guard var shown = labels.first(where: { $0.id == id }) else { return }
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        let value = trimmed.isEmpty ? nil : trimmed
        guard value != shown.description else { return }
        let before = shown
        shown.description = value
        changeLabel(before, to: shown, "work_label_save", LabelParams(
            operationId: Self.newId(), id: id, name: shown.name, hue: shown.hue, description: trimmed))
    }

    func deleteLabel(_ id: String) {
        guard labels.contains(where: { $0.id == id }) else { return }
        labels.removeAll { $0.id == id }
        let wearing = (items ?? []).filter { $0.labelIds.contains(id) }.map(\.id)
        edit(Set(wearing)) { row in row.labelIds.removeAll { $0 == id } }
        enqueue {
            do {
                try await self.core.request("work_label_delete", OperationIdParams(operationId: Self.newId(), id: id))
            } catch {
                self.mutationError = error.localizedDescription
                self.markDirty([.board, .details], ids: wearing)
            }
        }
    }

    /// Moves a label into `group`, or out of its group with `nil`. `settle`
    /// makes the group one label per item, and each item holding several of
    /// its labels keeps the first by name; without it the core refuses a
    /// move that would leave an item holding two, archived and binned ones
    /// included, and `crowded` gets what would lose a label.
    func groupLabel(
        _ id: String, into group: String?, settle: Bool = false, crowded: @escaping (LabelCrowding) -> Void = { _ in }
    ) {
        guard var shown = labels.first(where: { $0.id == id }) else { return }
        let name = group?.trimmingCharacters(in: .whitespacesAndNewlines)
        let value = name?.isEmpty == false ? name : nil
        guard value != shown.group else { return }
        let before = shown
        shown.group = value
        shown.groupMulti = settle ? false : value.flatMap { group in
            labels.first { $0.group == group && $0.id != id }?.groupMulti
        } ?? false
        let params = LabelGroupParams(
            operationId: Self.newId(), id: id, group: value, multi: settle && value != nil ? false : nil)
        let refusable = value != nil && !settle && !shown.groupMulti
        if !refusable { place(shown) }
        enqueue {
            do {
                let saved: WorkLabel = try await self.core.request("work_label_group", params)
                self.place(saved)
            } catch {
                self.place(before)
                if let refusal = (error as? CoreError)?.remote(as: LabelGroupRefusal.self) {
                    crowded(refusal.crowded)
                } else {
                    self.mutationError = error.localizedDescription
                }
            }
        }
    }

    /// Lets a task carry several labels of `group`, or only one.
    func setGroupMulti(_ group: String, _ multi: Bool) {
        let members = labels.filter { $0.group == group }
        guard let first = members.first, first.groupMulti != multi else { return }
        let before = members
        for member in members {
            var shown = member
            shown.groupMulti = multi
            place(shown)
        }
        enqueue {
            do {
                let saved: WorkLabel = try await self.core.request("work_label_group", LabelGroupParams(
                    operationId: Self.newId(), id: first.id, group: group, multi: multi))
                self.place(saved)
            } catch {
                before.forEach(self.place)
                self.mutationError = error.localizedDescription
            }
        }
    }

    /// Moves every task, project and initiative from one label to another
    /// and retires the first, which stays in the list on nothing.
    func mergeLabel(_ from: String, into: String) {
        guard from != into, var merged = labels.first(where: { $0.id == from }), labels.contains(where: { $0.id == into }) else { return }
        merged.retiredAtMs = merged.retiredAtMs ?? ProjectsStore.milliseconds(.now)
        place(merged)
        let wearing = (items ?? []).filter { $0.labelIds.contains(from) }.map(\.id)
        edit(Set(wearing)) { row in
            row.labelIds.removeAll { $0 == from }
            if !row.labelIds.contains(into) { row.labelIds.append(into) }
        }
        enqueue {
            do {
                let saved: WorkLabel = try await self.core.request("work_label_merge", LabelMergeParams(
                    operationId: Self.newId(), fromId: from, intoId: into))
                self.place(saved)
            } catch {
                self.mutationError = error.localizedDescription
                self.markDirty([.board, .details], ids: wearing)
            }
        }
    }

    func retireLabel(_ id: String, _ retired: Bool) {
        guard var shown = labels.first(where: { $0.id == id }), shown.retired != retired else { return }
        let before = shown
        shown.retiredAtMs = retired ? ProjectsStore.milliseconds(.now) : nil
        changeLabel(before, to: shown, "work_label_retire", LabelRetireParams(operationId: Self.newId(), id: id, retired: retired))
    }

    /// Keeps a label to tasks or to projects, or lets it go on both.
    func scopeLabel(_ id: String, _ scope: WorkLabelScope) {
        guard var shown = labels.first(where: { $0.id == id }), shown.scope != scope else { return }
        let before = shown
        shown.scope = scope
        changeLabel(before, to: shown, "work_label_scope", LabelScopeParams(operationId: Self.newId(), id: id, scope: scope))
    }

    private func changeLabel<P: Encodable & Sendable>(_ before: WorkLabel, to shown: WorkLabel, _ method: String, _ params: P) {
        place(shown)
        enqueue {
            do {
                let saved: WorkLabel = try await self.core.request(method, params)
                self.place(saved)
            } catch {
                self.place(before)
                self.mutationError = error.localizedDescription
            }
        }
    }

    /// Creates or changes a saved view; returns its id, which is in `views`
    /// at once. A view on a project shows on that project's page.
    @discardableResult
    func saveView(
        id: String?, name: String, query: WorkQuery, display: WorkDisplay, icon: String?, projectId: String?
    ) -> String {
        let id = id ?? Self.newId()
        let index = views.firstIndex { $0.id == id }
        let before = index.map { views[$0] }
        let shown = WorkView(id: id, name: name, query: query, display: display, revision: before?.revision ?? 0,
                             icon: icon, projectId: projectId)
        if let index { views[index] = shown } else { views.append(shown) }
        enqueue {
            do {
                let saved: WorkView = try await self.core.request("work_view_save", ViewParams(
                    operationId: Self.newId(), id: id,
                    view: ViewInput(name: name, query: query, display: display, icon: icon, projectId: projectId)))
                if let at = self.views.firstIndex(where: { $0.id == id }) { self.views[at] = saved }
            } catch {
                if let at = self.views.firstIndex(where: { $0.id == id }) {
                    if let before { self.views[at] = before } else { self.views.remove(at: at) }
                }
                self.mutationError = error.localizedDescription
            }
        }
        return id
    }

    func deleteView(_ id: String) {
        guard let index = views.firstIndex(where: { $0.id == id }) else { return }
        let removed = views.remove(at: index)
        enqueue {
            do {
                try await self.core.request("work_view_delete", OperationIdParams(operationId: Self.newId(), id: id))
            } catch {
                self.views.insert(removed, at: min(index, self.views.count))
                self.mutationError = error.localizedDescription
            }
        }
    }

    /// The tasks with these ids as a spreadsheet, one row each in this
    /// order, as the core writes it.
    func csv(_ ids: [String]) async throws -> String {
        try await core.request("work_csv", CsvParams(ids: ids))
    }

    /// Waits for earlier changes, so a label made a moment ago exists when
    /// the new item names it. A link is kept as the page the task came from.
    func create(
        title: String, details: String? = nil, status: WorkStatus? = nil, priority: Int? = nil,
        projectId: String? = nil, milestoneId: String? = nil, owner: WorkOwner? = nil, dueAtMs: Int64? = nil,
        labelIds: [String] = [], recurrence: String? = nil, link: WorkLink? = nil
    ) async -> WorkItem? {
        await queue?.value
        beginMutation()
        defer { settle() }
        mutationError = nil
        let input = WorkItemInput(
            title: title, details: details, status: status, priority: priority, projectId: projectId,
            milestoneId: milestoneId, owner: owner, dueAtMs: dueAtMs, labelIds: labelIds.isEmpty ? nil : labelIds,
            recurrence: recurrence)
        do {
            let item: WorkItem
            if let link {
                let source = LinkSource(url: link.url, title: link.title)
                item = try await core.request("work_capture", CaptureParams(operationId: Self.newId(), input: input, source: source))
            } else {
                item = try await core.request("work_create", CreateParams(operationId: Self.newId(), input: input))
            }
            if var rows = items, !rows.contains(where: { $0.id == item.id }) {
                rows.append(row(for: item, beside: nil))
                items = rows
            }
            return item
        } catch {
            mutationError = error.localizedDescription
            return nil
        }
    }

    /// Reads a typed title for its fields, leaving the `plain` words as
    /// text. It changes nothing, so it does not wait in the queue.
    func parse(_ text: String, plain: [String]) async -> WorkParse? {
        try? await core.request("work_parse", ParseParams(text: text, plain: plain, spoken: false))
    }

    /// A new label in the next hue along; returns its id.
    func makeLabel(named name: String) -> String {
        let hues: [Double] = [25, 60, 145, 200, 250, 290, 330]
        return saveLabel(id: nil, name: name, hue: hues[labels.count % hues.count])
    }

    func undo() {
        guard let last = undoStack.popLast() else { return }
        var taken = [last]
        while let group = last.group, let next = undoStack.last, next.group == group {
            taken.append(undoStack.removeLast())
        }
        undoTitle = undoStack.last?.title
        for undo in taken { reverse(undo.reversal) }
    }

    private func reverse(_ reversal: Reversal) {
        switch reversal {
        case let .patches(groups):
            for group in groups { send(group.patch, to: group.ids, undo: nil) }
        case let .archive(ids):
            setArchived(ids, true, undo: nil)
        case let .restore(ids):
            setArchived(ids, false, undo: nil)
        case let .delegate(doers):
            for (agent, handed) in Dictionary(grouping: doers, by: { $0.agent }) {
                hand(handed.map { $0.id }, to: agent, undo: nil)
            }
        case let .unbook(id):
            unbook(id)
        case let .undelete(ids):
            undelete(ids)
        case let .delete(ids):
            bin(rows(ids), undo: nil)
        case let .reattach(itemId, source):
            Task {
                _ = await attach([source], to: itemId)
                if case let .file(copy, _) = source {
                    try? FileManager.default.removeItem(at: copy.deletingLastPathComponent())
                }
            }
        }
    }

    private func unbook(_ id: String) {
        guard let before = rows([id]).first else { return }
        edit([id]) { $0.timeBlock = nil }
        enqueue {
            do {
                try await self.core.request(
                    "work_time_block_remove", OperationIdParams(operationId: Self.newId(), id: id))
            } catch {
                self.edit([id]) { $0.timeBlock = before.timeBlock }
                self.mutationError = error.localizedDescription
            }
            self.markDirty([.board, .details], ids: [id])
        }
    }

    // MARK: Bin, favorites, inbox

    /// Notices awake now and not archived, newest first.
    var inbox: [WorkNotification] {
        notifications.filter { ($0.snoozedUntilMs ?? 0) <= now }
    }

    var snoozedNotices: [WorkNotification] {
        notifications.filter { ($0.snoozedUntilMs ?? 0) > now }
    }

    var unread: Int { inbox.filter { $0.readAtMs == nil }.count }

    /// Moves tasks to Recently deleted; the toast can bring them back.
    func delete(_ ids: [String]) {
        let gone = rows(ids)
        guard let first = gone.first else { return }
        let title = gone.count == 1
            ? "Moved \(first.title) to Recently deleted" : "Moved \(gone.count) tasks to Recently deleted"
        bin(gone, undo: remember(title, .undelete(gone.map(\.id))))
    }

    private func bin(_ gone: [WorkItemRow], undo: Int?) {
        guard !gone.isEmpty else { return }
        let ids = gone.map(\.id)
        let wanted = Set(ids)
        items = items?.filter { !wanted.contains($0.id) }
        enqueue {
            do {
                let _: [WorkItem] = try await self.core.request(
                    "work_delete", IdsParams(operationId: Self.newId(), ids: ids))
            } catch {
                let shown = Set((self.items ?? []).map(\.id))
                self.items = (self.items ?? []) + gone.filter { !shown.contains($0.id) }
                self.forget(undo)
                self.mutationError = error.localizedDescription
            }
            self.markDirty(Self.taskChange.union([.bin, .favorites, .subscriptions]), ids: ids)
        }
    }

    func undelete(_ ids: [String]) {
        guard !ids.isEmpty else { return }
        enqueue {
            do {
                let _: [WorkItem] = try await self.core.request(
                    "work_undelete", IdsParams(operationId: Self.newId(), ids: ids))
            } catch {
                self.mutationError = error.localizedDescription
            }
            self.markDirty(Self.taskChange.union([.bin, .favorites, .subscriptions]), ids: ids)
        }
    }

    func loadArchive() async {
        archiveAsked = true
        markDirty([.archive])
        await drain()
    }

    /// Brings a task back from Recently deleted, or out of the archive.
    func restoreFromArchive(_ id: String) {
        guard var shown = archive else { return }
        if let binned = shown.deleted.first(where: { $0.id == id }) {
            shown.deleted.removeAll { $0.id == id }
            archive = shown
            if var rows = items, !rows.contains(where: { $0.id == id }) {
                rows.append(row(for: binned.item, beside: nil))
                items = rows
            }
            _ = remember("Restored \(binned.item.title)", .delete([id]))
            undelete([id])
        } else {
            shown.archived.removeAll { $0.id == id }
            archive = shown
            restore([id])
        }
    }

    func isFavorite(_ kind: WorkFavoriteKind, _ id: String) -> Bool {
        favorites.contains { $0.kind == kind && $0.targetId == id }
    }

    /// The folders and loose favorites at the top, in the sidebar's order.
    var favoriteTop: [WorkFavoriteEntry] {
        (favoriteFolders.map { ($0.position, WorkFavoriteEntry.folder(id: $0.id)) }
            + favorites.filter { $0.folderId == nil }.map { ($0.position, $0.entry) })
            .sorted { $0.0 < $1.0 }
            .map(\.1)
    }

    func favorites(in folder: String) -> [WorkFavorite] {
        favorites.filter { $0.folderId == folder }.sorted { $0.position < $1.position }
    }

    func setFavorite(_ kind: WorkFavoriteKind, _ id: String, _ on: Bool) {
        guard isFavorite(kind, id) != on else { return }
        let before = favorites
        if on {
            let last = (favoriteFolders.map(\.position) + favorites.filter { $0.folderId == nil }.map(\.position)).max()
            favorites.append(WorkFavorite(kind: kind, targetId: id, folderId: nil, position: (last ?? -1) + 1,
                                          createdAtMs: TaskDates.now()))
        } else {
            favorites.removeAll { $0.kind == kind && $0.targetId == id }
        }
        Task {
            do {
                let _: Bool = try await core.request(
                    "work_favorite_set", FavoriteParams(operationId: Self.newId(), kind: kind, id: id, on: on))
            } catch {
                favorites = before
                mutationError = error.localizedDescription
            }
        }
    }

    /// Moves a favorite into a folder or to the top, or a folder among the
    /// top, at `index` there counted without it, or last.
    func moveFavorite(_ entry: WorkFavoriteEntry, into folder: String?, at index: Int?) {
        if case .folder = entry, folder != nil { return }
        let before = folder.map { favorites(in: $0).map(\.entry) } ?? favoriteTop
        var after = before.filter { $0 != entry }
        let at = min(index ?? after.count, after.count)
        after.insert(entry, at: at)
        guard after != before else { return }
        let (keptFavorites, keptFolders) = (favorites, favoriteFolders)
        placeFavorites(after, in: folder)
        Task {
            do {
                let _: Bool = try await core.request("work_favorite_move", FavoriteMoveParams(
                    operationId: Self.newId(), entry: entry, into: folder, index: at))
            } catch {
                (favorites, favoriteFolders) = (keptFavorites, keptFolders)
                mutationError = error.localizedDescription
            }
        }
    }

    /// Makes a folder where `entry` sits at the top, or last, and moves `entry` into it.
    @discardableResult
    func createFavoriteFolder(_ name: String, holding entry: WorkFavoriteEntry? = nil) async -> WorkFavoriteFolder? {
        let at = entry.flatMap { favoriteTop.firstIndex(of: $0) }
        do {
            let folder: WorkFavoriteFolder = try await core.request("work_favorite_folder_save", FavoriteFolderParams(
                operationId: Self.newId(), id: nil, name: name, index: at))
            var top = favoriteTop
            favoriteFolders.append(folder)
            top.insert(.folder(id: folder.id), at: min(at ?? top.count, top.count))
            placeFavorites(top, in: nil)
            if let entry { moveFavorite(entry, into: folder.id, at: nil) }
            return folder
        } catch {
            mutationError = error.localizedDescription
            return nil
        }
    }

    func renameFavoriteFolder(_ id: String, _ name: String) {
        let name = name.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !name.isEmpty, let at = favoriteFolders.firstIndex(where: { $0.id == id }),
              favoriteFolders[at].name != name else { return }
        let before = favoriteFolders
        favoriteFolders[at].name = name
        Task {
            do {
                let _: WorkFavoriteFolder = try await core.request("work_favorite_folder_save", FavoriteFolderParams(
                    operationId: Self.newId(), id: id, name: name, index: nil))
            } catch {
                favoriteFolders = before
                mutationError = error.localizedDescription
            }
        }
    }

    /// Deletes a folder. Its favorites stay, at the top where it was.
    func deleteFavoriteFolder(_ id: String) {
        let (keptFavorites, keptFolders) = (favorites, favoriteFolders)
        let top = favoriteTop.flatMap { entry in
            entry == .folder(id: id) ? favorites(in: id).map(\.entry) : [entry]
        }
        placeFavorites(top, in: nil)
        favoriteFolders.removeAll { $0.id == id }
        Task {
            do {
                try await core.request("work_favorite_folder_delete", FavoriteFolderDeleteParams(
                    operationId: Self.newId(), id: id))
            } catch {
                (favorites, favoriteFolders) = (keptFavorites, keptFolders)
                mutationError = error.localizedDescription
            }
        }
    }

    /// Writes `entries` as the whole order of a folder, or of the top, as the
    /// core does.
    private func placeFavorites(_ entries: [WorkFavoriteEntry], in folder: String?) {
        for (position, entry) in entries.enumerated() {
            switch entry {
            case let .favorite(kind, id):
                guard let at = favorites.firstIndex(where: { $0.kind == kind && $0.targetId == id }) else { continue }
                favorites[at].folderId = folder
                favorites[at].position = position
            case let .folder(id):
                guard let at = favoriteFolders.firstIndex(where: { $0.id == id }) else { continue }
                favoriteFolders[at].position = position
            }
        }
    }

    func subscribe(_ id: String, _ on: Bool) {
        let before = subscriptions[id]
        guard (before != nil) != on else { return }
        subscriptions[id] = on ? WorkSubscription(itemId: id, reason: .subscribed, createdAtMs: TaskDates.now()) : nil
        Task {
            do {
                let _: [String] = try await core.request(
                    "work_subscribe", SubscribeParams(operationId: Self.newId(), ids: [id], on: on))
            } catch {
                subscriptions[id] = before
                mutationError = error.localizedDescription
            }
        }
    }

    func isFollowing(_ kind: WorkSubjectKind, _ id: String) -> Bool {
        follows.contains { $0.kind == kind && $0.targetId == id }
    }

    func follow(_ kind: WorkSubjectKind, _ id: String, _ on: Bool) {
        guard isFollowing(kind, id) != on else { return }
        let before = follows
        if on {
            follows.append(WorkFollow(kind: kind, targetId: id, createdAtMs: TaskDates.now()))
        } else {
            follows.removeAll { $0.kind == kind && $0.targetId == id }
        }
        Task {
            do {
                let _: Bool = try await core.request(
                    "work_follow", FollowParams(operationId: Self.newId(), kind: kind, id: id, on: on))
            } catch {
                follows = before
                mutationError = error.localizedDescription
            }
        }
    }

    func inboxSettings() async throws -> WorkInboxSettings {
        try await core.request("work_inbox_settings")
    }

    func saveInboxSettings(_ change: WorkInboxSettingsChange) async throws -> WorkInboxSettings {
        let saved: WorkInboxSettings = try await core.request(
            "work_inbox_settings_save", InboxSettingsSaveParams(operationId: Self.newId(), change: change))
        dockBadge = saved.dockBadge
        return saved
    }

    /// Marks notices read or unread, archives them or snoozes them until
    /// `until`.
    func mark(_ ids: [String], _ mark: WorkInboxMark, until: Int64? = nil) {
        let wanted = Set(ids)
        guard notifications.contains(where: { wanted.contains($0.id) }) else { return }
        let before = notifications
        let now = TaskDates.now()
        for index in notifications.indices where wanted.contains(notifications[index].id) {
            switch mark {
            case .read: notifications[index].readAtMs = notifications[index].readAtMs ?? now
            case .unread: notifications[index].readAtMs = nil
            case .archive: notifications[index].archivedAtMs = now
            case .unarchive: notifications[index].archivedAtMs = nil
            case .snooze: notifications[index].snoozedUntilMs = until
            }
        }
        notifications.removeAll { $0.archivedAtMs != nil }
        keepTime()
        Task {
            do {
                let _: [WorkNotification] = try await core.request(
                    "work_inbox_mark",
                    InboxMarkParams(operationId: Self.newId(), ids: Array(wanted), mark: mark, untilMs: until))
            } catch {
                notifications = before
                mutationError = error.localizedDescription
            }
        }
    }

    /// Opening a task marks every notice about it read.
    func markTaskRead(_ itemId: String) {
        guard notifications.contains(where: { $0.itemId == itemId && $0.readAtMs == nil }) else { return }
        let before = notifications
        let now = TaskDates.now()
        for index in notifications.indices where notifications[index].itemId == itemId {
            notifications[index].readAtMs = notifications[index].readAtMs ?? now
        }
        Task {
            do {
                let _: Int = try await core.request(
                    "work_inbox_mark_task", TaskReadParams(operationId: Self.newId(), taskId: itemId))
            } catch {
                notifications = before
                mutationError = error.localizedDescription
            }
        }
    }

    private func updateDockBadge() {
        let count = unread
        NSApplication.shared.dockTile.badgeLabel = dockBadge && count > 0 ? "\(count)" : nil
    }

    func descriptionVersions(_ id: String) async -> [WorkDescriptionVersion] {
        do {
            return try await core.request("work_description_versions", IdParams(id: id))
        } catch {
            mutationError = error.localizedDescription
            return []
        }
    }

    /// Puts an earlier description back; undo returns the one replaced.
    func restoreDescription(_ version: WorkDescriptionVersion) {
        guard let row = rows([version.itemId]).first, row.details != version.body else { return }
        let undo = remember(
            "Restored an earlier description",
            .patches([(ids: [row.id], patch: WorkPatch(details: Self.clearable(row.details)))]))
        change([row.id], undo: undo, { $0.details = version.body }) { operationId, rows in
            guard let row = rows.first else { return [] }
            let item: WorkItem = try await self.core.request("work_description_restore", DescriptionRestoreParams(
                operationId: operationId, id: row.id, expectedRevision: row.revision, versionId: version.id))
            return [item]
        }
    }

    /// Saved views pinned to the sidebar used to be kept on this Mac; they
    /// move into the core's favorites once the saved views have loaded, then
    /// the local list goes.
    private func adoptPinnedViews() async {
        let key = "tasks.favoriteViews"
        guard viewsLoaded, let stored = UserDefaults.standard.string(forKey: key) else { return }
        for id in stored.split(separator: ",").map(String.init)
        where views.contains(where: { $0.id == id }) && !isFavorite(.view, id) {
            do {
                let _: Bool = try await core.request(
                    "work_favorite_set", FavoriteParams(operationId: Self.newId(), kind: .view, id: id, on: true))
            } catch {
                mutationError = error.localizedDescription
                return
            }
        }
        UserDefaults.standard.removeObject(forKey: key)
        markDirty([.favorites])
        await drain()
    }

    // MARK: Ask, say, watch

    /// The tasks a sentence would change and how, or nil when it is not a
    /// change to tasks. Reads only, so it does not wait in the queue.
    func command(_ text: String, selection: [String] = []) async -> WorkCommand? {
        do {
            let read: WorkCommand? = try await core.request(
                "work_command", CommandParams(text: text, selection: selection))
            return read
        } catch {
            return nil
        }
    }

    /// One change to every task the command named, undone as one.
    func apply(_ command: WorkCommand) {
        let ids = command.items.map(\.id)
        switch command.change {
        case let .update(patch): update(ids, patch)
        case .archive: archive(ids)
        }
    }

    func ask(_ question: String) async throws -> WorkAnswer {
        try await core.request("work_ask", QuestionParams(question: question))
    }

    /// Triage tasks from answer lines, each keeping its words and where they
    /// were said. Waits for earlier changes, like `create`.
    @discardableResult
    func take(_ lines: [WorkAnswerLine]) async -> [WorkItem] {
        guard !lines.isEmpty else { return [] }
        await queue?.value
        beginMutation()
        defer { settle() }
        mutationError = nil
        let taken = lines.map { WorkTakenLine(quote: $0.quote, source: $0.source, personId: $0.personId) }
        do {
            let made: [WorkItem] = try await core.request(
                "work_take_lines", TakeParams(operationId: Self.newId(), lines: taken))
            if var rows = items {
                for item in made where !rows.contains(where: { $0.id == item.id }) {
                    rows.append(row(for: item, beside: nil))
                }
                items = rows
            }
            return made
        } catch {
            mutationError = error.localizedDescription
            return []
        }
    }

    func loadWatches() async {
        guard let read: [WorkWatch] = try? await core.request("work_watches") else { return }
        watches = read
    }

    /// Shows at once; the core's answer replaces it, or it goes again.
    func watch(_ phrase: String, personId: String? = nil, personName: String? = nil) {
        let phrase = phrase.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !phrase.isEmpty else { return }
        let already = watches.contains {
            $0.phrase.caseInsensitiveCompare(phrase) == .orderedSame && $0.personId == personId
        }
        guard !already else { return }
        let draft = WorkWatch(
            id: Self.newId(), phrase: phrase, personId: personId, personName: personName,
            createdAtMs: TaskDates.now(), hits: [])
        watches.append(draft)
        Task {
            do {
                let saved: WorkWatch = try await core.request(
                    "work_watch_save", WatchParams(phrase: phrase, personId: personId))
                if let index = watches.firstIndex(where: { $0.id == draft.id }) { watches[index] = saved }
            } catch {
                watches.removeAll { $0.id == draft.id }
                mutationError = error.localizedDescription
            }
        }
    }

    func unwatch(_ id: String) {
        guard let index = watches.firstIndex(where: { $0.id == id }) else { return }
        let gone = watches.remove(at: index)
        Task {
            do {
                try await core.request("work_watch_remove", IdParams(id: id))
            } catch {
                watches.insert(gone, at: min(index, watches.count))
                mutationError = error.localizedDescription
            }
        }
    }

    /// A Triage task from the line a watch heard; the hit keeps it.
    func task(from hit: WorkWatchHit) async -> WorkItem? {
        await queue?.value
        beginMutation()
        defer { settle() }
        do {
            let item: WorkItem = try await core.request("work_watch_task", HitParams(hitId: hit.id))
            if var rows = items, !rows.contains(where: { $0.id == item.id }) {
                rows.append(row(for: item, beside: nil))
                items = rows
            }
            await loadWatches()
            return item
        } catch {
            mutationError = error.localizedDescription
            return nil
        }
    }

    // MARK: Plumbing

    private struct Undo {
        let id: Int
        var title: String
        let reversal: Reversal
        /// Entries with one group undo together; each still goes on its own
        /// when its change fails.
        var group: Int?
    }

    private enum Reversal {
        case patches([(ids: [String], patch: WorkPatch)])
        case archive([String])
        case restore([String])
        case delegate([(id: String, agent: String?)])
        case unbook(String)
        case reattach(String, WorkAttachmentSource)
        case undelete([String])
        case delete([String])
    }

    private func refreshBoard() async {
        markDirty([.board, .counts])
        await drain()
    }

    private func load(_ domain: WorkDomain) async {
        switch domain {
        case .board:
            await read(domain, { try await core.request("work_list", QueryParams(query: Self.everything)) }) { (listed: WorkList) in
                items = listed.items
                labels = listed.labels
                projects = listed.projects
                people = listed.people
                suggestions = listed.suggestions
                proposals = listed.proposals
                documentProposals = listed.documentProposals
                autoApplied = listed.autoApplied
                conversationsAvailable = listed.conversationsAvailable
                keepTime()
            }
        case .counts:
            await read(domain, { try await core.request("work_counts") }) { (value: WorkCounts) in counts = value }
        case .views:
            await read(domain, { try await core.request("work_views") }) { (value: [WorkView]) in
                views = value
                viewsLoaded = true
            }
        case .cycles:
            await read(domain, { try await core.request("work_cycles") }) { (value: WorkCycles) in
                cycles = value.cycles
                cycleSettings = value.settings
                cycleCapacity = value.capacity
            }
        case .sessions:
            await read(domain, { try await core.request("work_sessions", SessionsParams(itemId: nil, open: true)) }) { (value: [WorkSession]) in
                working = Dictionary(value.map { ($0.itemId, $0) }) { newest, _ in newest }
            }
        case .favorites:
            await read(domain, { try await core.request("work_favorites") }) { (value: WorkFavorites) in
                favorites = value.favorites
                favoriteFolders = value.folders
            }
        case .subscriptions:
            await read(domain, { try await core.request("work_subscriptions") }) { (value: [WorkSubscription]) in
                subscriptions = Dictionary(value.map { ($0.itemId, $0) }) { first, _ in first }
            }
        case .follows:
            await read(domain, { try await core.request("work_follows") }) { (value: [WorkFollow]) in follows = value }
        case .inbox:
            await read(domain, { try await core.request("work_inbox", InboxParams(snoozed: true)) }) { (value: WorkInbox) in
                notifications = value.notifications
                keepTime()
            }
        case .bin:
            await read(domain, { try await core.request("work_bin") }) { (value: [WorkBinned]) in
                binned = Dictionary(value.map { ($0.id, $0) }) { first, _ in first }
            }
        case .inboxSettings:
            await read(domain, { try await core.request("work_inbox_settings") }) { (value: WorkInboxSettings) in
                dockBadge = value.dockBadge
            }
        case .archive:
            if archiveAsked {
                await read(domain, { try await core.request("work_archive_list") }) { (value: WorkArchiveList) in archive = value }
                archiveError = readErrors[domain]
            }
        case .details, .sessionDetails, .projectViews, .initiatives, .projectTemplates, .comments, .loops:
            break
        }
    }

    private func read<Value>(
        _ domain: WorkDomain, _ request: () async throws -> Value, _ apply: (Value) -> Void
    ) async {
        guard pending == 0 else { markDirty([domain]); return }
        let generation = mutationGeneration
        do {
            let value = try await request()
            guard pending == 0, generation == mutationGeneration else {
                invalidate([domain])
                return
            }
            apply(value)
            readErrors[domain] = nil
        } catch {
            readErrors[domain] = error.localizedDescription
        }
    }

    private func send(_ patch: WorkPatch, to ids: [String], undo: Int?) {
        let now = ProjectsStore.milliseconds(.now)
        change(ids, undo: undo, { row in self.patched(&row, patch, at: now) }) { operationId, rows in
            if rows.count == 1, let row = rows.first {
                let item: WorkItem = try await self.core.request("work_update", UpdateParams(
                    operationId: operationId, id: row.id, expectedRevision: row.revision, patch: patch))
                return [item]
            }
            return try await self.core.request("work_bulk_update", PatchParams(
                operationId: operationId, ids: rows.map(\.id), patch: patch))
        }
    }

    private func setArchived(_ ids: [String], _ archived: Bool, undo: Int?) {
        let now = ProjectsStore.milliseconds(.now)
        change(ids, undo: undo, { row in row.archivedAtMs = archived ? now : nil }) { operationId, rows in
            try await self.core.request(
                archived ? "work_archive" : "work_restore", IdsParams(operationId: operationId, ids: rows.map(\.id)))
        }
    }

    /// Sends each hand-over in its turn, then gives the prompts the core
    /// wrote, if any, to `deliver`.
    private func hand(
        _ ids: [String], to agent: String?, undo: Int?, deliver: (@MainActor ([String]) -> Void)? = nil
    ) {
        let before = rows(ids)
        let now = ProjectsStore.milliseconds(.now)
        edit(Set(ids)) { row in row.doer = agent.map { WorkDoer(agent: $0, sinceMs: now) } }
        enqueue {
            var prompts: [String] = []
            for (index, row) in before.enumerated() {
                do {
                    let handed: WorkDelegation = try await self.core.request(
                        "work_delegate", DelegateParams(operationId: Self.newId(), id: row.id, agent: agent))
                    self.edit([row.id]) { $0.doer = handed.doer }
                    if let prompt = handed.prompt { prompts.append(prompt) }
                } catch {
                    self.putBack(Array(before[index...]))
                    self.forget(undo)
                    self.mutationError = error.localizedDescription
                    break
                }
            }
            if let deliver, !prompts.isEmpty {
                deliver(prompts)
            }
            self.markDirty([.board, .counts, .details], ids: ids)
        }
    }

    /// Takes proposals off the screen at once; returns them, oldest first.
    private func takeProposals(_ ids: [String]) -> [WorkProposal] {
        let wanted = Set(ids)
        var taken: [String: WorkProposal] = [:]
        for (item, open) in proposals where open.contains(where: { wanted.contains($0.id) }) {
            for proposal in open where wanted.contains(proposal.id) { taken[proposal.id] = proposal }
            let kept = open.filter { !wanted.contains($0.id) }
            proposals[item] = kept.isEmpty ? nil : kept
        }
        for (id, var shown) in details where shown.proposals.contains(where: { wanted.contains($0.id) }) {
            for proposal in shown.proposals where wanted.contains(proposal.id) { taken[proposal.id] = proposal }
            shown.proposals.removeAll { wanted.contains($0.id) }
            details[id] = shown
        }
        return Self.oldestFirst(Array(taken.values))
    }

    /// Puts back proposals whose answer the core refused.
    private func returnProposals(_ taken: [WorkProposal]) {
        for (item, back) in Dictionary(grouping: taken, by: \.itemId) {
            proposals[item] = Self.oldestFirst((proposals[item] ?? []) + back)
            if var shown = details[item] {
                shown.proposals = Self.oldestFirst(shown.proposals + back)
                details[item] = shown
            }
        }
    }

    /// Shows a change at once, then sends it in its turn with the rows as
    /// they are then, so it carries the revisions earlier changes left.
    private func change(
        _ ids: [String], undo: Int?, _ shown: (inout WorkItemRow) -> Void,
        _ request: @escaping @MainActor (String, [WorkItemRow]) async throws -> [WorkItem]
    ) {
        let before = rows(ids)
        edit(Set(ids), shown)
        enqueue {
            do {
                self.merge(try await request(Self.newId(), self.rows(ids)))
            } catch {
                self.putBack(before)
                self.forget(undo)
                self.mutationError = error.localizedDescription
                self.markDirty(Self.taskChange, ids: ids)
            }
        }
    }

    private func beginMutation() {
        pending += 1
        mutationGeneration += 1
    }

    private func enqueue(_ work: @escaping @MainActor () async -> Void) {
        beginMutation()
        mutationError = nil
        let previous = queue
        queue = Task {
            await previous?.value
            await work()
            self.settle()
        }
    }

    /// A read that lands while changes are in flight is dropped, so it never
    /// shows a row going back; the last change to finish reads again.
    private func settle() {
        pending -= 1
        scheduleRead()
    }

    private func rows(_ ids: [String]) -> [WorkItemRow] {
        let wanted = Set(ids)
        return (items ?? []).filter { wanted.contains($0.id) }
    }

    private func edit(_ ids: Set<String>, _ transform: (inout WorkItemRow) -> Void) {
        if var rows = items {
            for index in rows.indices where ids.contains(rows[index].id) { transform(&rows[index]) }
            items = rows
            keepTime()
        }
        for id in ids {
            guard var shown = details[id] else { continue }
            transform(&shown.item)
            details[id] = shown
        }
    }

    /// Sets `now` and sleeps until the next moment a list changes by
    /// itself: the earliest snooze ending or wait coming due, or midnight.
    /// The counts are the core's, so they are read again then.
    private func keepTime() {
        let now = TaskDates.now()
        self.now = now
        var wake = TaskDates.day(1, hour: 0)
        func consider(_ moment: Int64?) {
            if let moment, moment > now, moment < wake { wake = moment }
        }
        for row in items ?? [] {
            consider(row.snoozedUntilMs)
            consider(row.followUpAtMs)
        }
        for notice in notifications { consider(notice.snoozedUntilMs) }
        alarm?.cancel()
        alarm = Task { [weak self] in
            try? await Task.sleep(for: .milliseconds(wake - now))
            guard !Task.isCancelled, let self else { return }
            keepTime()
            invalidate([.board, .counts, .inbox])
        }
    }

    private func merge(_ saved: [WorkItem]) {
        let byId = Dictionary(saved.map { ($0.id, $0) }, uniquingKeysWith: { _, last in last })
        edit(Set(byId.keys)) { row in
            if let item = byId[row.id] { row = self.row(for: item, beside: row) }
        }
    }

    /// Puts rows back as they were before a refused change, keeping the
    /// revision the core holds.
    private func putBack(_ before: [WorkItemRow]) {
        let byId = Dictionary(before.map { ($0.id, $0) }, uniquingKeysWith: { _, last in last })
        edit(Set(byId.keys)) { row in
            guard var old = byId[row.id] else { return }
            old.revision = row.revision
            row = old
        }
    }

    private func remember(_ title: String, _ reversal: Reversal) -> Int {
        undoSerial += 1
        undoStack.append(Undo(id: undoSerial, title: title, reversal: reversal))
        undoTitle = title
        return undoSerial
    }

    private func forget(_ id: Int?) {
        guard let id else { return }
        undoStack.removeAll { $0.id == id }
        undoTitle = undoStack.last?.title
    }

    /// Where the undo list stands, for `joinUndo(since:as:)`.
    var undoMark: Int { undoSerial }

    /// Groups the changes remembered since `mark` under one title, so one
    /// undo takes back a decision that made several, while a change that
    /// fails still drops only its own entry.
    func joinUndo(since mark: Int, as title: String) {
        guard let first = undoStack.first(where: { $0.id > mark }) else { return }
        for index in undoStack.indices where undoStack[index].id > mark {
            undoStack[index].group = first.id
            undoStack[index].title = title
        }
        undoTitle = title
    }

    private func place(_ label: WorkLabel) {
        labels.removeAll { $0.id == label.id }
        labels.append(label)
        labels.sort { ($0.name.lowercased(), $0.id) < ($1.name.lowercased(), $1.id) }
    }

    private func row(for item: WorkItem, beside old: WorkItemRow?) -> WorkItemRow {
        WorkItemRow(
            id: item.id, number: item.number, title: item.title, details: item.details, status: item.status,
            priority: item.priority, projectId: item.projectId, milestoneId: item.milestoneId,
            ownerPersonId: item.ownerPersonId, ownerIsSelf: item.ownerIsSelf, direction: item.direction,
            dueAtMs: item.dueAtMs, labelIds: item.labelIds, sourceLoopId: item.sourceLoopId,
            duplicateOfId: item.duplicateOfId, snoozedUntilMs: item.snoozedUntilMs, archivedAtMs: item.archivedAtMs,
            statusChangedAtMs: item.statusChangedAtMs, createdAtMs: item.createdAtMs, updatedAtMs: item.updatedAtMs,
            revision: item.revision, sortOrder: item.sortOrder, cycle: item.cycle, parentId: item.parentId,
            subTasks: old?.subTasks,
            projectTitle: projectTitle(item.projectId),
            ownerName: personName(item.ownerPersonId), doer: old?.doer, sourceMeetingId: old?.sourceMeetingId,
            sourceMeetingTitle: old?.sourceMeetingTitle, sourceQuote: old?.sourceQuote,
            sourceSpeaker: old?.sourceSpeaker, sourceDirection: old?.sourceDirection,
            sourceOwnerName: old?.sourceOwnerName, sourceFirmness: old?.sourceFirmness,
            sourceAtMs: old?.sourceAtMs,
            blockedByOpenCount: old?.blockedByOpenCount ?? 0, raisedIn: old?.raisedIn ?? 0,
            source: old?.source ?? .person, followUpAtMs: old?.followUpAtMs,
            atRisk: item.status.isOpen && (old?.atRisk ?? false), timeBlock: old?.timeBlock, repeat: old?.repeat,
            attachmentCount: old?.attachmentCount ?? 0)
    }

    private func patched(_ row: inout WorkItemRow, _ patch: WorkPatch, at now: Int64) {
        if let title = patch.title { row.title = title }
        if let details = patch.details { row.details = details.value }
        if let status = patch.status, status != row.status {
            if row.status == .duplicate { row.duplicateOfId = nil }
            row.status = status
            row.statusChangedAtMs = now
        }
        if let priority = patch.priority { row.priority = priority }
        if let project = patch.projectId {
            row.projectId = project.value
            row.projectTitle = projectTitle(row.projectId)
        }
        if let milestone = patch.milestoneId { row.milestoneId = milestone.value }
        if let owner = patch.owner { assign(&row, owner) }
        if let due = patch.dueAtMs { row.dueAtMs = due.value }
        if let labelIds = patch.labelIds { row.labelIds = labelIds }
        if let wake = patch.snoozedUntilMs { row.snoozedUntilMs = wake.value }
        if let cycle = patch.cycle { row.cycle = cycle.value }
        if let parent = patch.parentId { row.parentId = parent.value }
        row.updatedAtMs = now
    }

    private func take(_ suggestion: WorkFieldSuggestion, into row: inout WorkItemRow) {
        switch suggestion.value {
        case let .owner(owner): assign(&row, owner)
        case let .due(due): row.dueAtMs = due
        case let .project(id):
            row.projectId = id
            row.projectTitle = projectTitle(id)
        case .label, .item: break
        }
    }

    private func assign(_ row: inout WorkItemRow, _ owner: WorkOwner) {
        switch owner {
        case .myself:
            row.ownerIsSelf = true
            row.ownerPersonId = nil
            row.direction = .mine
        case let .person(id):
            row.ownerIsSelf = false
            row.ownerPersonId = id
            row.direction = .waitingOn
        case .nobody:
            row.ownerIsSelf = false
            row.ownerPersonId = nil
            row.direction = .unattributed
        }
        row.ownerName = personName(row.ownerPersonId)
    }

    private func projectTitle(_ id: String?) -> String? {
        id.flatMap { id in projects.first { $0.id == id }?.title }
    }

    private func personName(_ id: String?) -> String? {
        id.flatMap { id in people.first { $0.id == id }?.name }
    }

    /// The patch that puts back every field `patch` sets, one per distinct
    /// set of old values.
    private static func reversal(of patch: WorkPatch, on rows: [WorkItemRow]) -> [(ids: [String], patch: WorkPatch)] {
        if rows.count == 1, let row = rows.first {
            return [([row.id], inverse(of: patch, on: row))]
        }
        var indices: [WorkPatch: Int] = [:]
        var groups: [(ids: [String], patch: WorkPatch)] = []
        for row in rows {
            let inverse = inverse(of: patch, on: row)
            if let index = indices[inverse] {
                groups[index].ids.append(row.id)
            } else {
                indices[inverse] = groups.count
                groups.append((ids: [row.id], patch: inverse))
            }
        }
        return groups
    }

    private static func inverse(of patch: WorkPatch, on row: WorkItemRow) -> WorkPatch {
        var inverse = WorkPatch()
        if patch.title != nil { inverse.title = row.title }
        if patch.details != nil { inverse.details = clearable(row.details) }
        if patch.status != nil { inverse.status = row.status }
        if patch.priority != nil { inverse.priority = row.priority }
        if patch.projectId != nil { inverse.projectId = clearable(row.projectId) }
        if patch.milestoneId != nil { inverse.milestoneId = clearable(row.milestoneId) }
        if patch.owner != nil { inverse.owner = row.owner }
        if patch.dueAtMs != nil { inverse.dueAtMs = clearable(row.dueAtMs) }
        if patch.labelIds != nil { inverse.labelIds = row.labelIds }
        if patch.snoozedUntilMs != nil { inverse.snoozedUntilMs = clearable(row.snoozedUntilMs) }
        if patch.cycle != nil { inverse.cycle = clearable(row.cycle) }
        if patch.parentId != nil { inverse.parentId = clearable(row.parentId) }
        return inverse
    }

    private static func clearable<T: Equatable>(_ value: T?) -> WorkPatchValue<T> {
        value.map { .set($0) } ?? .clear
    }

    private static func counted(_ verb: String, _ count: Int) -> String {
        count == 1 ? "\(verb) 1 task" : "\(verb) \(count) tasks"
    }

    /// "Accepted Claude Code's change", or how many when there were more.
    private static func accepted(_ taken: [WorkProposal]) -> String {
        let changes = taken.count == 1 ? "change" : "\(taken.count) changes"
        let agents = Set(taken.map(\.agent))
        guard agents.count == 1, let agent = agents.first else { return "Accepted \(changes)" }
        return "Accepted \(agent)'s \(changes)"
    }

    /// What accepting a proposal sets, read from the text history keeps.
    private static func apply(_ proposal: WorkProposal, to patch: inout WorkPatch) {
        let to = proposal.to.flatMap { $0.isEmpty ? nil : $0 }
        switch proposal.field {
        case .title: patch.title = to
        case .details: patch.details = clearable(to)
        case .status: patch.status = to.flatMap(WorkStatus.init(rawValue:))
        case .priority: patch.priority = to.flatMap { Int($0) }
        case .owner:
            patch.owner = switch to {
            case "self"?: .myself
            case "nobody"?, nil: .nobody
            case let id?: .person(id)
            }
        case .due: patch.dueAtMs = clearable(to.flatMap { Int64($0) })
        case .project: patch.projectId = clearable(to)
        case .milestone: patch.milestoneId = clearable(to)
        case .labels: patch.labelIds = to?.split(separator: ",").map(String.init) ?? []
        case .snoozed: patch.snoozedUntilMs = clearable(to.flatMap { Int64($0) })
        case .recurrence: patch.recurrence = clearable(to)
        case .cycle: patch.cycle = clearable(to.flatMap { Int64($0) })
        case .parent: patch.parentId = clearable(to)
        case .estimate: patch.estimate = clearable(to.flatMap { Int($0) })
        case .forPerson: patch.forPersonId = clearable(to)
        case .unknown: break
        }
    }

    private static func oldestFirst(_ proposals: [WorkProposal]) -> [WorkProposal] {
        proposals.sorted { ($0.createdAtMs, $0.id) < ($1.createdAtMs, $1.id) }
    }

    private static func describe(_ patch: WorkPatch, count: Int) -> String {
        let noun = count == 1 ? "1 task" : "\(count) tasks"
        if let status = patch.status { return "Moved \(noun) to \(status.label)" }
        if patch.priority != nil { return "Changed priority of \(noun)" }
        if patch.owner != nil { return "Reassigned \(noun)" }
        if patch.dueAtMs != nil { return "Changed due date of \(noun)" }
        if patch.projectId != nil { return "Moved \(noun) to a project" }
        if patch.labelIds != nil { return "Changed labels of \(noun)" }
        if patch.snoozedUntilMs != nil { return "Snoozed \(noun)" }
        if let cycle = patch.cycle {
            return cycle.value.map { "Moved \(noun) to cycle \($0)" } ?? "Took \(noun) out of its cycle"
        }
        if let parent = patch.parentId {
            return parent.value == nil ? "Took \(noun) out of its parent" : "Moved \(noun) under a parent"
        }
        if patch.title != nil { return "Renamed \(noun)" }
        return "Changed \(noun)"
    }

    /// The core keeps ids in lowercase.
    private static func newId() -> String { UUID().uuidString.lowercased() }
}

private extension WorkPatchValue {
    var value: T? {
        if case let .set(inner) = self { return inner }
        return nil
    }
}

private struct QueryParams: Encodable { let query: WorkQuery }
private struct PersonRowsParams: Encodable { let personId: String }
private struct PersonTaskRow: Decodable {
    let owned: Bool
    let owed: Bool
    let item: WorkItemRow
}
private struct IdParams: Encodable { let id: String }
private struct CycleParams: Encodable { let number: Int64 }
private struct InsightsParams: Encodable { let query: WorkQuery; let days: Int }
private struct CycleSettingsParams: Encodable {
    let operationId: String
    let settings: WorkCycleSettings
}
private struct CycleSaveParams: Encodable, Sendable {
    let operationId: String
    let number: Int64
    let name: String
}
private struct CycleDescribeParams: Encodable, Sendable {
    let operationId: String
    let number: Int64
    let description: String
}
private struct CycleMoveParams: Encodable, Sendable {
    let operationId: String
    let number: Int64
    let startDay: String?
    let endDay: String
}
private struct CycleNumberParams: Encodable, Sendable {
    let operationId: String
    let number: Int64
}
private struct CreateParams: Encodable {
    let operationId: String
    let input: WorkItemInput
}
private struct UpdateParams: Encodable {
    let operationId: String
    let id: String
    let expectedRevision: Int64
    let patch: WorkPatch
}
private struct PatchParams: Encodable {
    let operationId: String
    let ids: [String]
    let patch: WorkPatch
}
private struct IdsParams: Encodable {
    let operationId: String
    let ids: [String]
}
private struct MoveParams: Encodable {
    let operationId: String
    let ids: [String]
    let place: WorkPlace
}
private struct DeclineParams: Encodable {
    let operationId: String
    let ids: [String]
    let reason: String?
}
private struct LabelGroupParams: Encodable {
    let operationId: String
    let id: String
    let group: String?
    let multi: Bool?
}
/// What a label move would leave holding two labels of a one-label group,
/// by id.
struct LabelCrowding: Decodable {
    let tasks: [String]
    let projects: [String]
    let initiatives: [String]
}
private struct LabelGroupRefusal: Decodable {
    let crowded: LabelCrowding
}
private struct LabelMergeParams: Encodable {
    let operationId: String
    let fromId: String
    let intoId: String
}
private struct CopyParams: Encodable {
    let operationId: String
    let id: String
    let withSubtasks: Bool
}
private struct ReactParams: Encodable {
    let operationId: String
    let subject: WorkReactionSubject
    let id: String
    let emoji: String
    let on: Bool
}
private struct LabelRetireParams: Encodable {
    let operationId: String
    let id: String
    let retired: Bool
}
private struct LabelScopeParams: Encodable {
    let operationId: String
    let id: String
    let scope: WorkLabelScope
}
private struct AcceptParams: Encodable {
    let operationId: String
    let ids: [String]
    let applySuggestions: Bool
}
private struct DuplicateParams: Encodable {
    let operationId: String
    let id: String
    let ofId: String
}
private struct SuggestionParams: Encodable {
    let operationId: String
    let id: String
    let suggestionId: String
}
private struct RelationParams: Encodable {
    let operationId: String
    let fromId: String
    let toId: String
    let kind: WorkRelationKind
}
private struct OperationIdParams: Encodable {
    let operationId: String
    let id: String
}
private struct SessionsParams: Encodable {
    let itemId: String?
    let open: Bool
}
private struct SessionReplyParams: Encodable {
    let operationId: String
    let id: String
    let body: String?
    let value: String?
}
private struct CommentAddParams: Encodable {
    let operationId: String
    let itemId: String
    let body: String
    let replyTo: String?
}
private struct CommentEditParams: Encodable {
    let operationId: String
    let id: String
    let body: String
}
private struct CommentResolveParams: Encodable {
    let operationId: String
    let id: String
    let resolved: Bool
}
private struct SubtaskParams: Encodable {
    let operationId: String
    let parentId: String
    let inputs: [WorkItemInput]
}
private struct LabelParams: Encodable {
    let operationId: String
    let id: String
    let name: String
    let hue: Double
    var description: String?
}
private struct ViewParams: Encodable {
    let operationId: String
    let id: String
    let view: ViewInput
}

private struct ViewInput: Encodable {
    let name: String
    let query: WorkQuery
    let display: WorkDisplay
    let icon: String?
    let projectId: String?
}
private struct CsvParams: Encodable {
    let ids: [String]
}
private struct DelegateParams: Encodable {
    let operationId: String
    let id: String
    let agent: String?
}
private struct ParseParams: Encodable {
    let text: String
    let plain: [String]
    let spoken: Bool
}
private struct CaptureParams: Encodable {
    let operationId: String
    let input: WorkItemInput
    let source: LinkSource
}
private struct LinkSource: Encodable {
    let kind = "link"
    let url: String
    let title: String?
}
private struct CommandParams: Encodable {
    let text: String
    let selection: [String]
}
private struct QuestionParams: Encodable { let question: String }
private struct TakeParams: Encodable {
    let operationId: String
    let lines: [WorkTakenLine]
}
private struct WatchParams: Encodable {
    let phrase: String
    let personId: String?
}
private struct HitParams: Encodable { let hitId: String }
private struct FavoriteParams: Encodable {
    let operationId: String
    let kind: WorkFavoriteKind
    let id: String
    let on: Bool
}
private struct FavoriteMoveParams: Encodable {
    let operationId: String
    let entry: WorkFavoriteEntry
    let into: String?
    let index: Int?
}
private struct FavoriteFolderParams: Encodable {
    let operationId: String
    let id: String?
    let name: String?
    let index: Int?
}
private struct FavoriteFolderDeleteParams: Encodable {
    let operationId: String
    let id: String
}
private struct SubscribeParams: Encodable {
    let operationId: String
    let ids: [String]
    let on: Bool
}
private struct FollowParams: Encodable {
    let operationId: String
    let kind: WorkSubjectKind
    let id: String
    let on: Bool
}
private struct InboxSettingsSaveParams: Encodable {
    let operationId: String
    let change: WorkInboxSettingsChange
}
private struct InboxParams: Encodable { let snoozed: Bool }
private struct InboxMarkParams: Encodable {
    let operationId: String
    let ids: [String]
    let mark: WorkInboxMark
    let untilMs: Int64?
}
private struct TaskReadParams: Encodable {
    let operationId: String
    let taskId: String
}
private struct DescriptionRestoreParams: Encodable {
    let operationId: String
    let id: String
    let expectedRevision: Int64
    let versionId: String
}
private struct AttachmentRenameParams: Encodable {
    let operationId: String
    let id: String
    let title: String
}
private struct AttachmentMetadataParams: Encodable {
    let operationId: String
    let id: String
    let metadata: [String: String]
}
private struct AttachParams: Encodable {
    let operationId: String
    let itemId: String
    var path: String?
    var data: String?
    var fileName: String?
    var url: String?
    var title: String?
    var subtitle: String?
    var commentId: String?
}

enum WorkAttachmentSource {
    case file(URL, title: String? = nil)
    case data(Data, fileName: String)
    case link(String, title: String? = nil, subtitle: String? = nil)

    static let linkSchemes: Set<String> = ["http", "https", "mailto", "sona"]

    fileprivate var method: String {
        switch self {
        case .file, .data: "work_attachment_attach_file"
        case .link: "work_attachment_attach_link"
        }
    }

    fileprivate func params(itemId: String, operationId: String) -> AttachParams {
        switch self {
        case let .file(url, title):
            AttachParams(operationId: operationId, itemId: itemId, path: url.path(percentEncoded: false), title: title)
        case let .data(data, fileName):
            AttachParams(operationId: operationId, itemId: itemId, data: data.base64EncodedString(), fileName: fileName)
        case let .link(url, title, subtitle):
            AttachParams(operationId: operationId, itemId: itemId, url: url, title: title, subtitle: subtitle)
        }
    }
}
