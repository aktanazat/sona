import AVFoundation
import AppKit
import Foundation
import Observation

/// Everything the Library reads or writes: the log and its paging, the search
/// over it, the totals and the trend above it, the receipts under a row, the
/// stored recording a row can play, and how much of any of it is kept.
///
/// The transcription pipeline owns every history write. This store asks for a
/// page, then mirrors the core's own events into the page on screen, so a
/// dictation made while the Library is open lands in it without a reload.
@MainActor
@Observable
final class LibraryStore {
    /// One page of the log. The feed asks for the next one by naming the last
    /// row it holds.
    static let pageSize = 30
    /// The most entries the core will keep, as the old number field allowed.
    static let limitCeiling = 1000
    private static let searchPause = Duration.milliseconds(200)
    private static let copiedPause = Duration.seconds(2)
    private static let tick = Duration.milliseconds(50)

    // MARK: The log

    /// The rows on screen, newest first.
    private(set) var rows: [HistoryRow] = []
    /// The same rows in local-day groups, which is how the feed draws them.
    var days: [HistoryDay] { groupedDays.entries }
    private var groupedDays = HistoryDays()
    @ObservationIgnored private var daysCalendar = Calendar.current
    @ObservationIgnored private var rowIDs: Set<Int64> = []
    private(set) var phase: LibraryPhase = .loading
    private(set) var hasMore = false
    /// The search the rows on screen answer to.
    private(set) var activeQuery = ""
    /// What is in the search field. Typing settles into `activeQuery`.
    var query = "" {
        didSet { scheduleSearch() }
    }
    /// Which field of a row the log is read in.
    var textView: LibraryTextView = .processed
    /// The one open row. The store owns it because a row cannot close its
    /// neighbour, and thirty open rows is not a log any more.
    private(set) var expanded: Int64?
    /// Ticks when `reveal` has the open row on screen.
    private(set) var revealed = 0
    /// The rows whose transcription is being run again, and the rows being
    /// deleted: both change what the row is allowed to say and do.
    private(set) var retrying: Set<Int64> = []
    private(set) var deleting: Set<Int64> = []
    /// The row that was copied in the last two seconds.
    private(set) var copied: Int64?

    // MARK: Kept recordings

    /// Recordings that never reached words, newest first: a cancel of ten
    /// seconds or more, or a recording that never finished. The feed
    /// leaves these out of its empty recordings so none shows twice.
    private(set) var kept: [KeptDictation] = []
    /// Called with the ids the core recovered at its start, the first time
    /// a read after that start answers.
    @ObservationIgnored var recovered: ([Int64]) -> Void = { _ in }

    // MARK: Totals and trend

    private(set) var stats: HistoryStats?
    private(set) var statsLoading = true
    private(set) var statsFailed = false
    private(set) var trend: TrendProjection?
    var trendRange: TrendRange = .week {
        didSet {
            guard trendRange != oldValue else { return }
            Task { await loadTrend() }
        }
    }

    // MARK: Receipts

    /// What is known about each visible row's receipts. A row asks for its own
    /// when it is drawn, and rows that leave the page drop theirs.
    private(set) var receipts: [Int64: ReceiptLoad] = [:]
    /// Rows that asked and are not answered yet, and the read answering them.
    @ObservationIgnored private var receiptsAsked: Set<Int64> = []
    @ObservationIgnored private var receiptsReading: Set<Int64> = []
    @ObservationIgnored private var receiptRead: Task<Void, Never>?

    // MARK: Playback

    /// The row whose recording is loaded, and the row whose bytes are still
    /// being read. One recording plays at a time.
    private(set) var playingId: Int64?
    private(set) var loadingAudio: Int64?
    private(set) var playing = false
    private(set) var position: TimeInterval = 0
    private(set) var duration: TimeInterval = 0

    // MARK: What is kept

    /// Unknown until the core answers, so nothing can save a stand-in.
    private(set) var limit: Int?
    private(set) var retention: LibraryRetention = .preserveLimit
    private(set) var savingRetention = false

    /// The last thing the core could not do, shown until the next success.
    private(set) var error: String?
    /// A meeting is capturing. Sound played now would land in its call track
    /// and its microphone, so nothing plays until the capture ends.
    private(set) var heldForRecording = false

    @ObservationIgnored private let core: Core
    @ObservationIgnored private var pageRequest = 0
    @ObservationIgnored private var statsRequest = 0
    @ObservationIgnored private var paging = false
    @ObservationIgnored private var searchTask: Task<Void, Never>?
    @ObservationIgnored private var copiedTask: Task<Void, Never>?
    @ObservationIgnored private var ticker: Task<Void, Never>?
    @ObservationIgnored private var player: AVAudioPlayer?
    @ObservationIgnored private var stopAt: TimeInterval?
    @ObservationIgnored private var keptRequest = 0
    @ObservationIgnored private var recoveryPending = false
    @ObservationIgnored private var displayed = false
    @ObservationIgnored private var loadedQuery: String?
    @ObservationIgnored private var historyRefresh: Task<Void, Never>?
    @ObservationIgnored private var historyPageDirty = false
    @ObservationIgnored private var historyStatsDirty = false

    init(core: Core) {
        self.core = core
        core.observe(CoreEvent.historyUpdate) { [weak self] line in
            self?.applyHistory(line)
            Task { await self?.loadKept() }
        }
        core.observe(CoreEvent.historyDeliveryObserved) { [weak self] line in
            guard let self,
                  let id: Int64 = try? Core.payload(line),
                  self.receipts[id] != nil || self.receiptsReading.contains(id) else { return }
            self.requestReceipts(for: id)
        }
        core.observe(CoreEvent.dictationKept) { [weak self] _ in
            Task { await self?.loadKept() }
        }
        // The startup unlock. A read the core refused while the database was
        // still locked is asked again here, once storage says what it is.
        core.observe(CoreEvent.historyStorage) { [weak self] _ in
            guard let self else { return }
            if self.phase == .error { self.reload() }
            Task { await self.refreshStats() }
            Task { await self.loadTrend() }
            Task { await self.loadKept() }
        }
        core.observeSettings(LibrarySettings.self) { [weak self] _ in self?.loadSettings() }
    }

    func displayed(_ visible: Bool) {
        displayed = visible
        if !visible { historyPageDirty = false; historyStatsDirty = false }
    }

    /// The first read: the page the reader sees, and the smaller answers
    /// around it, all in flight together.
    func start() async {
        async let page: Void = fetchPage(cursor: nil)
        async let totals: Void = refreshStats()
        loadSettings()
        async let activity: Void = loadTrend()
        async let keptRecordings: Void = loadKept()
        _ = await (page, totals, activity, keptRecordings)
    }

    // MARK: - Reading the log

    /// The first page again, under whichever search is on screen.
    func reload() {
        Task { await fetchPage(cursor: nil) }
    }

    /// The next page, from the last row held. Called by the foot of the feed
    /// when it comes into view, and by the button beside it.
    func loadMore() {
        guard hasMore, phase == .ready || phase == .pagingError, let last = rows.last else { return }
        Task { await fetchPage(cursor: last.id) }
    }

    func clearSearch() {
        query = ""
    }

    private func scheduleSearch() {
        searchTask?.cancel()
        let typed = query
        searchTask = Task { [weak self] in
            try? await Task.sleep(for: Self.searchPause)
            guard !Task.isCancelled, let self, self.query == typed, self.activeQuery != typed else { return }
            self.activeQuery = typed
            await self.fetchPage(cursor: nil)
        }
    }

    /// One page, under the active search. Only the newest request may write,
    /// so a slow page for an abandoned search never lands on the one being
    /// read. A failure carries no message: the core logs the cause, and the
    /// feed has one state for every one of them.
    private func fetchPage(cursor: Int64?) async {
        let append = cursor != nil
        if append, paging { return }
        pageRequest += 1
        let request = pageRequest
        paging = true
        if append {
            if phase == .ready || phase == .pagingError { phase = .paging }
        } else if loadedQuery != activeQuery || rows.isEmpty {
            rows = []
            rowIDs.removeAll()
            groupedDays = HistoryDays()
            hasMore = false
            phase = .loading
        }
        let trimmed = activeQuery.trimmingCharacters(in: .whitespacesAndNewlines)
        do {
            let page: HistoryPage = trimmed.isEmpty
                ? try await core.request("get_history_entries", HistoryPageParams(cursor: cursor, limit: Self.pageSize))
                : try await core.request(
                    "search_history_entries",
                    HistorySearchParams(query: trimmed, cursor: cursor, limit: Self.pageSize))
            guard request == pageRequest else { return }
            if append {
                let added = page.entries.filter { rowIDs.insert($0.id).inserted }
                rows += added
                let calendar = Calendar.current
                if calendar == daysCalendar {
                    groupedDays.append(added, kept: keptIds, calendar: calendar)
                } else {
                    rebuildDays()
                }
            } else {
                rows = page.entries
                rowIDs = Set(rows.lazy.map(\.id))
                loadedQuery = activeQuery
                rebuildDays()
                evictReceipts()
            }
            hasMore = page.hasMore
            phase = .ready
        } catch {
            guard request == pageRequest else { return }
            phase = append ? .pagingError : .error
        }
        if request == pageRequest { paging = false }
    }

    /// The rows in local-day groups, with the runs that produced no words held
    /// apart: a day of those is one line to open, not one full row each.
    private func rebuildDays() {
        daysCalendar = .current
        groupedDays = HistoryDays()
        groupedDays.append(rows, kept: keptIds, calendar: daysCalendar)
    }

    // MARK: - Kept recordings

    /// A new core. Its recovery runs once storage unlocks, so a read may
    /// answer before it; the first read that names recovered ids is told to
    /// the shell, once. The limit is read again too: a Library first opened
    /// while the core was down never had it.
    func coreStarted() async {
        recoveryPending = true
        async let settings: Void = loadSettings()
        await loadKept()
        await settings
    }

    /// The kept recordings, read again. Only the newest read writes; a read
    /// that fails keeps the list on screen, and the core logs the cause.
    func loadKept() async {
        keptRequest += 1
        let request = keptRequest
        guard let answer: KeptDictations = try? await core.request("get_kept_dictations"),
              request == keptRequest else { return }
        kept = answer.entries
        rebuildDays()
        if recoveryPending, !answer.recoveredThisLaunch.isEmpty {
            recoveryPending = false
            recovered(answer.recoveredThisLaunch)
        }
    }

    // MARK: - The core's own writes

    /// A history write the pipeline announced, mirrored into the page on
    /// screen. The action comes from the shared `HistoryUpdate` and the entry
    /// from `HistoryRow`, which keeps the three fields the shared mirror
    /// leaves out, both from one read of the frame. A frame that will not
    /// decode as a row is still a frame that says something changed, so the
    /// page reloads.
    private func applyHistory(_ line: Data) {
        guard let carried: HistoryRowUpdate = try? Core.payload(line) else { return }
        let row = carried.entry
        switch carried.update {
        case .added:
            // A new entry has not been matched against an active search, so it
            // joins the unfiltered list only. The next search asks the core.
            if activeQuery.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                if let row {
                    rows.removeAll { $0.id == row.id }
                    rowIDs.remove(row.id)
                    let index = rows.firstIndex { held in
                        held.item.date < row.item.date || (held.item.date == row.item.date && held.id < row.id)
                    } ?? rows.endIndex
                    // A row older than every loaded one arrives with its own page.
                    if index < rows.endIndex || !hasMore {
                        rows.insert(row, at: index)
                        rowIDs.insert(row.id)
                    }
                    rebuildDays()
                } else {
                    historyPageDirty = true
                }
            } else {
                historyPageDirty = true
            }
        case .updated:
            if let row {
                guard let index = rows.firstIndex(where: { $0.id == row.id }) else { break }
                rows[index] = row
                rebuildDays()
                // A retry or a reprocess writes a new receipt for this row.
                receipts[row.id] = nil
                requestReceipts(for: row.id)
            } else {
                historyPageDirty = true
            }
        case let .deleted(id):
            rows.removeAll { $0.id == id }
            rowIDs.remove(id)
            deleting.remove(id)
            receipts[id] = nil
            if expanded == id { expanded = nil }
            if playingId == id || loadingAudio == id { stopPlayback() }
            rebuildDays()
        case let .toggled(id):
            guard let index = rows.firstIndex(where: { $0.id == id }) else { break }
            rows[index].item.saved.toggle()
            rebuildDays()
        }
        scheduleHistoryRefresh()
    }

    /// Audio imports save through the ordinary history writer, so its event
    /// updates the visible row without an import-specific reload.
    private func scheduleHistoryRefresh() {
        guard displayed else { return }
        historyStatsDirty = true
        guard historyRefresh == nil else { return }
        historyRefresh = Task {
            defer { historyRefresh = nil }
            repeat {
                try? await Task.sleep(for: Self.searchPause)
                guard displayed else { return }
                let reloadPage = historyPageDirty
                historyPageDirty = false
                historyStatsDirty = false
                async let totals: Void = refreshStats()
                async let trend: Void = loadTrend()
                if reloadPage { await fetchPage(cursor: nil) }
                _ = await (totals, trend)
            } while historyStatsDirty
        }
    }

    // MARK: - Totals and trend

    /// All-time totals. Only the newest read may write, a failure clears what
    /// was there, and a late answer never overwrites a fresh one.
    func refreshStats() async {
        statsRequest += 1
        let request = statsRequest
        statsLoading = true
        statsFailed = false
        do {
            let totals: HistoryStats = try await core.request("get_history_stats")
            if request == statsRequest { stats = totals }
        } catch {
            if request == statsRequest {
                stats = nil
                statsFailed = true
            }
        }
        statsLoading = false
    }

    /// The activity band: one bar per local day in the chosen window. A window
    /// the core cannot project simply leaves the section out.
    func loadTrend() async {
        trend = try? await core.request("get_history_trend", TrendParams(request: TrendRequest(range: trendRange)))
    }

    // MARK: - Receipts

    /// The receipts for one row, read once per row per page. The row asks when
    /// it is drawn, which is what keeps the read to the rows in front of the
    /// reader. The rows drawn together are answered together in one change,
    /// so the page redraws once rather than twice for every row.
    func loadReceipts(for id: Int64) {
        guard receipts[id] == nil, !receiptsReading.contains(id) else { return }
        requestReceipts(for: id)
    }

    private func requestReceipts(for id: Int64) {
        receiptsAsked.insert(id)
        guard receiptRead == nil else { return }
        receiptRead = Task { await readAskedReceipts() }
    }

    private func readAskedReceipts() async {
        let ids = receiptsAsked
        receiptsAsked.removeAll()
        receiptsReading = ids
        let reply: [String: [HistoryRunReceipt]?]? = try? await core.request(
            "library_run_receipts", ["historyIds": ids.sorted()])
        let read = Dictionary(uniqueKeysWithValues: ids.map { id in
            let load: ReceiptLoad
            if let receipts = reply?[String(id)] ?? nil {
                load = .ready(receipts.sorted { $0.completedAtMs > $1.completedAtMs })
            } else {
                load = .failed
            }
            return (id, load)
        })
        receipts.merge(read) { _, new in new }
        receiptsReading.removeAll()
        receiptRead = receiptsAsked.isEmpty ? nil : Task { await readAskedReceipts() }
    }

    /// The run that finished last, which is the one that describes the row.
    func latestReceipt(for id: Int64) -> HistoryRunReceipt? {
        guard case let .ready(list) = receipts[id] else { return nil }
        return list.first
    }

    /// Rows that left the page drop their receipts; the rows that arrived ask
    /// for their own.
    private func evictReceipts() {
        receipts = receipts.filter { rowIDs.contains($0.key) }
    }

    // MARK: - What a row can do

    func toggleExpanded(_ id: Int64) {
        if expanded == id {
            expanded = nil
            // The player belongs to the open row; closing it stops the sound.
            if playingId == id || loadingAudio == id { stopPlayback() }
        } else {
            expanded = id
        }
    }

    /// One row open, wherever it is in the log: the search goes, the log is
    /// read from the top, and read on until the page holding the row lands.
    /// A dictation just kept is on the first page; one reached from a search
    /// result or a notice may be pages down, so the read goes on until a page
    /// holds it or the log ends. A dictation that is gone is not read for at
    /// all. A kept recording is in its own list, which is read instead.
    /// `revealed` ticks when the row is on screen, so the feed can scroll to it.
    func reveal(_ id: Int64) {
        searchTask?.cancel()
        query = ""
        activeQuery = ""
        expanded = id
        Task {
            await fetchPage(cursor: nil)
            if !keptIds.contains(id) { await loadKept() }
            if keptIds.contains(id) {
                if expanded == id { revealed += 1 }
                return
            }
            guard await inHistory(id) else { return }
            while phase == .ready, hasMore, !rows.contains(where: { $0.id == id }), let last = rows.last, expanded == id {
                await fetchPage(cursor: last.id)
            }
            if expanded == id, rows.contains(where: { $0.id == id }) {
                revealed += 1
            }
        }
    }

    /// Whether the dictation is still in the log: a page read from it fails
    /// once it is gone.
    private func inHistory(_ id: Int64) async -> Bool {
        let page: HistoryPage? = try? await core.request(
            "get_history_entries", HistoryPageParams(cursor: id, limit: 1))
        return page != nil
    }

    private var keptIds: Set<Int64> { Set(kept.map(\.id)) }

    func toggleSaved(_ id: Int64) {
        call { [self] in
            try await core.request("toggle_history_entry_saved", HistoryIdParam(id: id))
        }
    }

    /// The words on screen, on the clipboard. The row says "Copied" for two
    /// seconds afterwards.
    func copy(_ id: Int64, text: String) {
        guard !text.isEmpty else { return }
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(text, forType: .string)
        copied = id
        copiedTask?.cancel()
        copiedTask = Task { [weak self] in
            try? await Task.sleep(for: Self.copiedPause)
            guard !Task.isCancelled else { return }
            self?.copied = nil
        }
    }

    /// Deletes the entry and its recording. The row leaves on the core's own
    /// deleted event; a refused delete puts it back rather than leaving a
    /// ghost.
    func delete(_ id: Int64) {
        deleting.insert(id)
        Task { [self] in
            do {
                try await core.request("delete_history_entry", HistoryIdParam(id: id))
                error = nil
            } catch {
                deleting.remove(id)
                self.error = error.localizedDescription
            }
        }
    }

    /// Runs the stored recording through the active mode again. The row reads
    /// "Transcribing…" while the call is out.
    func retryTranscription(_ id: Int64) {
        guard !retrying.contains(id) else { return }
        retrying.insert(id)
        Task { [self] in
            do {
                try await core.request("retry_history_entry_transcription", HistoryIdParam(id: id))
                error = nil
            } catch {
                self.error = error.localizedDescription
            }
            retrying.remove(id)
        }
    }

    /// The modes the Process again dialog offers. Read when the dialog opens,
    /// because no row needs the list until it is asked for.
    func reprocessModes() async throws -> ReprocessModeList {
        try await core.request("get_modes")
    }

    /// The result arrives as a new row pointing back at the original.
    func reprocess(_ id: Int64, modeId: String, input: ReprocessInput) async throws {
        try await core.request("reprocess_history_entry", ReprocessParams(input: input, id: id, modeId: modeId))
    }

    func openRecordingsFolder() {
        call { [self] in
            try await core.request("open_recordings_folder")
        }
    }

    // MARK: - Playback

    /// Whether a receipt says the row is worth a player. A receipt is the only
    /// thing that can prove a recording holds audio, and rows written before
    /// receipts existed keep the player: taking it away on a guess is the
    /// larger error.
    func playable(_ id: Int64) -> Bool {
        guard let receipt = latestReceipt(for: id) else { return true }
        return receipt.hasAudio && (receipt.durationMs ?? 0) > 0
    }

    /// The length the row already knows, before any audio is read.
    func statedLength(_ id: Int64) -> TimeInterval? {
        guard let milliseconds = latestReceipt(for: id)?.durationMs else { return nil }
        return TimeInterval(milliseconds) / 1000
    }

    /// Play, pause, or read the recording first. The bytes arrive from the
    /// core in bounded chunks and are handed to one player; a second row
    /// takes the player from the first.
    func togglePlayback(for id: Int64) {
        guard !heldForRecording else { return }
        if playingId == id, let player {
            if player.isPlaying {
                player.pause()
                playing = false
                ticker?.cancel()
            } else {
                stopAt = nil
                resume()
            }
            return
        }
        stopPlayback()
        load(id)
    }

    /// Plays one span of a recording and stops at its end; with no end, it
    /// plays on to the end of the recording.
    func playSpan(_ id: Int64, fromMs: Int64, toMs: Int64?) {
        guard !heldForRecording else { return }
        let start = TimeInterval(max(0, fromMs)) / 1000
        let end = toMs.map { TimeInterval($0) / 1000 }
        if playingId == id, let player {
            player.currentTime = start
            position = start
            stopAt = end
            resume()
            return
        }
        stopPlayback()
        load(id, from: start, until: end)
    }

    private func load(_ id: Int64, from start: TimeInterval = 0, until end: TimeInterval? = nil) {
        loadingAudio = id
        Task { [self] in
            do {
                let data = try await audio(for: id)
                guard loadingAudio == id else { return }
                let made: AVAudioPlayer
                do {
                    made = try AVAudioPlayer(data: data)
                } catch {
                    throw LibraryFault.audioUnplayable(error.localizedDescription)
                }
                made.prepareToPlay()
                made.currentTime = start
                player = made
                playingId = id
                duration = made.duration
                position = start
                stopAt = end
                loadingAudio = nil
                error = nil
                resume()
            } catch {
                if loadingAudio == id { loadingAudio = nil }
                self.error = error.localizedDescription
            }
        }
    }

    /// Moves the head. `fraction` is where along the recording it lands.
    func seek(_ fraction: Double) {
        guard let player, duration > 0 else { return }
        let time = min(max(fraction, 0), 1) * duration
        player.currentTime = time
        position = time
        stopAt = nil
    }

    /// Holds playback while a meeting captures, stopping what is playing.
    func hold(_ capturing: Bool) {
        guard capturing != heldForRecording else { return }
        heldForRecording = capturing
        if capturing { stopPlayback() }
    }

    func stopPlayback() {
        ticker?.cancel()
        ticker = nil
        player?.stop()
        player = nil
        playingId = nil
        loadingAudio = nil
        playing = false
        position = 0
        duration = 0
        stopAt = nil
    }

    private func resume() {
        guard let player else { return }
        guard player.play() else {
            error = LibraryFault.audioUnplayable("the audio device refused it").localizedDescription
            return
        }
        playing = true
        ticker?.cancel()
        ticker = Task { [weak self] in
            while !Task.isCancelled {
                try? await Task.sleep(for: Self.tick)
                guard !Task.isCancelled, let self, let player = self.player else { return }
                guard player.isPlaying else {
                    // The recording ran out. The head stays at the end until
                    // it is moved, which is what the readout then states.
                    self.playing = false
                    self.position = self.duration
                    return
                }
                if let stop = self.stopAt, player.currentTime >= stop {
                    player.pause()
                    self.stopAt = nil
                    self.playing = false
                    self.position = player.currentTime
                    return
                }
                self.position = player.currentTime
            }
        }
    }

    /// One stored recording, read chunk by chunk. The core never hands out a
    /// path, so the bytes come through the history row itself. A run that ends
    /// without a byte is a row with no recording, not an empty one to play.
    private func audio(for id: Int64) async throws -> Data {
        var data = Data()
        var offset = 0
        while true {
            let chunk: HistoryAudioChunk = try await core.request(
                "read_history_audio_chunk", HistoryAudioParams(historyId: id, offset: offset))
            if !chunk.bytes.isEmpty {
                data.append(contentsOf: chunk.bytes)
                offset += chunk.bytes.count
            }
            if chunk.eof { break }
            if chunk.bytes.isEmpty { throw LibraryFault.audioTruncated }
        }
        guard !data.isEmpty else { throw LibraryFault.audioMissing }
        return data
    }

    // MARK: - What is kept

    func loadSettings() {
        do {
            let settings: LibrarySettings = try core.settings()
            limit = settings.historyLimit ?? 100
            retention = settings.recordingRetentionPeriod ?? .preserveLimit
        } catch {
            self.error = error.localizedDescription
        }
    }

    /// Why a recording cannot be transcribed again, when it cannot: with saved
    /// history off, the new version has nowhere to go.
    var replayRefusal: String? {
        limit == 0 ? "Saved history is off. Set Dictations to keep above 0 in Privacy settings." : nil
    }

    /// How many entries the core keeps. Zero keeps none, which is how the log
    /// is turned off.
    func updateLimit(_ value: Int) {
        let next = min(max(value, 0), Self.limitCeiling)
        guard next != limit else { return }
        savingRetention = true
        Task { [self] in
            do {
                try await core.request("update_history_limit", LibraryLimitParam(limit: next))
                limit = next
                error = nil
            } catch {
                self.error = error.localizedDescription
            }
            savingRetention = false
        }
    }

    /// How long a recording survives after its words were written.
    func updateRetention(_ period: LibraryRetention) {
        guard period != retention else { return }
        savingRetention = true
        Task { [self] in
            do {
                try await core.request(
                    "update_recording_retention_period", LibraryRetentionParam(period: period.rawValue))
                retention = period
                error = nil
            } catch {
                self.error = error.localizedDescription
            }
            savingRetention = false
        }
    }

    /// Runs one call, clears the last complaint when it works, and states the
    /// core's own words when it does not.
    private func call(_ work: @escaping @MainActor () async throws -> Void) {
        Task {
            do {
                try await work()
                error = nil
            } catch {
                self.error = error.localizedDescription
            }
        }
    }
}
