import AppKit
import Foundation

/// Tails the core's log file.
///
/// The React panel listened to a webview log stream that the core emits only
/// while debug mode is on. A native shell has no webview, so the same lines
/// are read from the file the core writes: `sona.log` in the directory
/// `get_log_dir_path` names. Reading starts at the end of the file, so only
/// lines written while the panel is open appear, which is what the old panel
/// promised too. Directory and file events follow rotation without polling an idle log.
final class LogTailReader: @unchecked Sendable {
    static let logFileName = "sona.log"

    /// The cadence the old panel flushed at, so a burst of logging can never
    /// cost a render per line.
    private static let interval: DispatchTimeInterval = .milliseconds(250)
    /// The most one tick will take in, so a long-running app that logged
    /// megabytes while the panel was closed cannot arrive at once.
    private static let maxChunk = 256 * 1024

    private let url: URL
    private let queue = DispatchQueue(label: "sona.log-tail", qos: .utility)
    private let deliver: @MainActor @Sendable ([LogLine]) -> Void
    private var directoryEvents: DispatchSourceFileSystemObject?
    private var fileEvents: DispatchSourceFileSystemObject?
    private var file: FileHandle?
    private var scheduled: DispatchWorkItem?
    private var offset: UInt64 = 0
    private var carried = Data()
    private var nextID = 0

    init(directory: String, fileName: String = LogTailReader.logFileName, deliver: @escaping @MainActor @Sendable ([LogLine]) -> Void) {
        url = URL(fileURLWithPath: directory).appending(path: fileName)
        self.deliver = deliver
    }

    /// The directory watcher also sees a file first created after the panel opens.
    func start() async {
        await withCheckedContinuation { (ready: CheckedContinuation<Void, Never>) in
            queue.async { [self] in
                startOnQueue()
                ready.resume()
            }
        }
    }

    private func startOnQueue() {
        guard directoryEvents == nil else { return }
        let descriptor = Darwin.open(url.deletingLastPathComponent().path, O_EVTONLY)
        guard descriptor >= 0 else { return }
        let watch = DispatchSource.makeFileSystemObjectSource(fileDescriptor: descriptor, eventMask: [.write, .rename], queue: queue)
        watch.setEventHandler { [weak self] in self?.bindFile(startAtEnd: false) }
        watch.setCancelHandler { _ = Darwin.close(descriptor) }
        directoryEvents = watch
        watch.resume()
        bindFile(startAtEnd: true)
    }

    func stop() {
        queue.async { [self] in
            directoryEvents?.cancel()
            directoryEvents = nil
            fileEvents?.cancel()
            fileEvents = nil
            file = nil
            scheduled?.cancel()
            scheduled = nil
        }
    }

    private func bindFile(startAtEnd: Bool) {
        guard directoryEvents != nil else { return }
        if let file {
            var current = stat(), target = stat()
            if fstat(file.fileDescriptor, &current) == 0, stat(url.path, &target) == 0,
               current.st_ino == target.st_ino, current.st_dev == target.st_dev { return }
        }
        fileEvents?.cancel()
        fileEvents = nil
        file = nil
        carried.removeAll(keepingCapacity: true)
        guard let handle = try? FileHandle(forReadingFrom: url) else { return }
        file = handle
        let watch = DispatchSource.makeFileSystemObjectSource(fileDescriptor: handle.fileDescriptor,
            eventMask: [.write, .extend, .delete, .rename], queue: queue)
        watch.setEventHandler { [weak self] in
            guard let self, self.file === handle else { return }
            self.bindFile(startAtEnd: false)
            self.scheduleRead()
        }
        watch.setCancelHandler { try? handle.close() }
        fileEvents = watch
        offset = startAtEnd ? ((try? handle.seekToEnd()) ?? 0) : 0
        watch.resume()
        if !startAtEnd { scheduleRead() }
    }

    private func scheduleRead() {
        guard scheduled == nil, file != nil else { return }
        let work = DispatchWorkItem { [weak self] in
            self?.scheduled = nil
            self?.poll()
        }
        scheduled = work
        queue.asyncAfter(deadline: .now() + Self.interval, execute: work)
    }

    private func poll() {
        guard let handle = file, let end = try? handle.seekToEnd() else { return }
        if end < offset {
            // Rotated or truncated: the bytes behind the old offset are gone.
            offset = 0
            carried.removeAll(keepingCapacity: true)
        }
        guard end > offset else { return }
        let wanted = min(Int(end - offset), Self.maxChunk)
        guard (try? handle.seek(toOffset: offset)) != nil,
              let data = try? handle.read(upToCount: wanted), !data.isEmpty
        else { return }
        offset += UInt64(data.count)
        if offset < end { scheduleRead() }
        carried.append(data)
        guard let last = carried.lastIndex(of: 10) else { return }
        let text = String(decoding: carried[...last], as: UTF8.self)
        carried.removeSubrange(...last)
        var parsed: [LogLine] = []
        for line in text.components(separatedBy: "\n") where !line.isEmpty {
            parsed.append(Self.parse(line, id: nextID))
            nextID += 1
        }
        guard !parsed.isEmpty else { return }
        let delivery = deliver
        DispatchQueue.main.async { [parsed] in
            MainActor.assumeIsolated { delivery(parsed) }
        }
    }

    private static let clock: DateFormatter = {
        let formatter = DateFormatter()
        formatter.dateFormat = "HH:mm:ss"
        return formatter
    }()

    /// `[2026-09-12][21:35:10][sona_app_lib::actions][DEBUG] message`, as
    /// tauri-plugin-log writes it. A line that does not carry those brackets
    /// (the second line of a multi-line message) keeps its whole text.
    static func parse(_ line: String, id: Int) -> LogLine {
        var fields: [String] = []
        var rest = Substring(line)
        while rest.first == "[", let close = rest.firstIndex(of: "]") {
            fields.append(String(rest[rest.index(after: rest.startIndex)..<close]))
            rest = rest[rest.index(after: close)...]
        }
        let level = fields.compactMap { LogLevel(logTag: $0) }.first
        let time = fields.first { $0.count == 8 && $0.filter { $0 == ":" }.count == 2 }
        let target = fields.count >= 3 ? fields[fields.count - 2] : nil
        let message = fields.isEmpty
            ? line
            : String(rest).trimmingCharacters(in: .whitespaces)
        return LogLine(
            id: id,
            time: time ?? clock.string(from: Date()),
            level: level,
            target: level == nil ? nil : target,
            message: message
        )
    }
}

/// Instrumentation: the density is the point.
///
/// What this store does not hold is the capture group's microphone and sound
/// rows, which belong to the settings slice; this one owns the recording
/// buffer, the word-correction threshold, the keyboard diagnostic, the release
/// note preview, the log level and the live log.
@MainActor
@Observable
final class DebugStore {
    /// The most lines kept in memory and rendered at once.
    static let lineCap = 1000
    /// The core's own default (`settings.rs`), used until the defaults arrive.
    static let defaultWordCorrectionThreshold = 0.18

    private(set) var settings: DebugSettingsSnapshot?
    /// The core's defaults, which is what a row resets to.
    private(set) var defaults: DebugSettingsSnapshot?
    private(set) var logDirectory: String?
    private(set) var lines: [LogLine] = []
    private(set) var paused = false
    /// The least severe level the viewer shows. Lines the format does not
    /// explain have no level and are always shown.
    private(set) var filter: LogLevel = .trace
    private(set) var diagnosticRunning = false
    private(set) var diagnosticReport: KeyboardDiagnosticReport?
    /// The core's own reason, not a sentence of ours.
    private(set) var diagnosticError: String?
    private(set) var copied = false
    /// True when the selected model is handed the vocabulary as its decode
    /// prompt, which is what makes the correction threshold unread.
    private(set) var promptedModel = false
    private(set) var error: String?

    /// The release-note sheet the Debug page previews. Its own instance, so a
    /// preview never touches the version the launch gate would record.
    let whatsNew: WhatsNewStore

    /// Lines that arrived while the stream was paused, shown on resume.
    @ObservationIgnored private var pending: [LogLine] = []
    @ObservationIgnored private var copyReset: Task<Void, Never>?
    @ObservationIgnored private let core: Core
    @ObservationIgnored private var readers = 0

    init(core: Core) {
        self.core = core
        whatsNew = WhatsNewStore(core: core)
        core.observeSettings(DebugSettingsSnapshot.self) { [weak self] _ in
            guard let self, readers > 0 else { return }
            loadSettings()
        }
        for event in [CoreEvent.modelsUpdated, CoreEvent.modelStateChanged] {
            core.observe(event) { [weak self] _ in
                guard let self, readers > 0 else { return }
                reloadModel()
            }
        }
    }

    func appeared() {
        readers += 1
        if readers == 1 { Task { await start() } }
    }
    func disappeared() { readers -= 1 }

    /// The first load: settings, the core's defaults, and the selected model.
    /// The log is not tailed here; `followLogs` reads it while the page is up.
    func start() async {
        guard readers > 0 else { return }
        loadSettings()
        await loadDefaults()
        await loadModel()
    }

    // MARK: - Settings

    var debugMode: Bool { settings?.debugMode ?? false }
    var logLevel: LogLevel { settings?.logLevel ?? .debug }
    var recordingBufferMs: Int { settings?.extraRecordingBufferMs ?? 0 }
    var wordCorrectionThreshold: Double {
        settings?.wordCorrectionThreshold ?? Self.defaultWordCorrectionThreshold
    }

    var defaultRecordingBufferMs: Int { defaults?.extraRecordingBufferMs ?? 0 }
    var defaultThreshold: Double {
        defaults?.wordCorrectionThreshold ?? Self.defaultWordCorrectionThreshold
    }

    private func loadSettings() {
        do {
            settings = try core.settings()
            error = nil
        } catch {
            self.error = error.localizedDescription
        }
    }

    private func loadDefaults() async {
        do {
            defaults = try await core.request("get_default_settings")
        } catch {
            self.error = error.localizedDescription
        }
    }

    func setLogLevel(_ level: LogLevel) {
        guard level != logLevel else { return }
        call { try await self.core.request("set_log_level", ["level": level.rawValue]) }
    }

    func setRecordingBuffer(_ ms: Int) {
        guard ms != recordingBufferMs else { return }
        call { try await self.core.request("change_extra_recording_buffer_setting", ["ms": ms]) }
    }

    func resetRecordingBuffer() {
        setRecordingBuffer(defaultRecordingBufferMs)
    }

    func setWordCorrectionThreshold(_ threshold: Double) {
        guard threshold != wordCorrectionThreshold else { return }
        call {
            try await self.core.request(
                "change_word_correction_threshold_setting", ["threshold": threshold]
            )
        }
    }

    func resetWordCorrectionThreshold() {
        setWordCorrectionThreshold(defaultThreshold)
    }

    /// Turning this off is what closes the Debug page: the same setting the
    /// ⌘⇧D chord flipped in the old app.
    func setDebugMode(_ enabled: Bool) {
        call { try await self.core.request("change_debug_mode_setting", ["enabled": enabled]) }
    }

    func toggleDebugMode() {
        setDebugMode(!debugMode)
    }

    // MARK: - The selected model

    private func loadModel() async {
        do {
            let selected: String = try await core.request("get_current_model")
            let id = selected.isEmpty ? (settings?.selectedModel ?? "") : selected
            guard !id.isEmpty else {
                promptedModel = false
                return
            }
            let models: [WordCorrectionModel] = try await core.request("get_available_models")
            let name = models.first { $0.id == id }?.name ?? ""
            promptedModel = WordCorrectionFamily.takesVocabularyAsPrompt(id: id, name: name)
        } catch {
            // A model the shell could not read leaves the row live rather than
            // dimming it on a guess.
            promptedModel = false
        }
    }

    private func reloadModel() {
        Task { await loadModel() }
    }

    // MARK: - Keyboard diagnostic

    var diagnosticVerdict: KeyboardDiagnosticVerdict? {
        diagnosticReport.map(KeyboardDiagnosticVerdict.init)
    }

    /// Opens a short-lived listener and tallies how many key-down, key-up,
    /// modifier and mouse events reach Sona — never which keys.
    func runDiagnostic() {
        guard !diagnosticRunning else { return }
        diagnosticRunning = true
        diagnosticReport = nil
        diagnosticError = nil
        Task {
            do {
                let report: KeyboardDiagnosticReport = try await core.request(
                    "run_keyboard_diagnostic", ["durationSecs": 10]
                )
                diagnosticReport = report
                error = nil
            } catch {
                diagnosticError = error.localizedDescription
            }
            diagnosticRunning = false
        }
    }

    /// The message the diagnostic row prints for a failure.
    var diagnosticMessage: String? {
        guard let diagnosticError else { return nil }
        if diagnosticError == "permission_denied" {
            return "Sona cannot read keyboard events. Allow Input Monitoring, then try again."
        }
        return "The diagnostic could not run: \(diagnosticError)"
    }

    // MARK: - Live logs

    /// The file the viewer reads, named so a reader knows what they are seeing.
    var logFilePath: String? {
        logDirectory.map { "\($0)/\(LogTailReader.logFileName)" }
    }

    var visibleLines: [LogLine] {
        guard filter != .trace else { return lines }
        return lines.filter { line in
            guard let level = line.level else { return true }
            return level.severity >= filter.severity
        }
    }

    /// Tails the log for as long as the calling task runs. The Debug page's
    /// `.task` owns the call, so leaving the page cancels it and the reader
    /// stops: with the page closed the shell never touches the file. A
    /// polling timer that ran from launch cost four wakeups a second for a
    /// view that is almost never open.
    func followLogs() async {
        let directory: String
        do {
            directory = try await core.request("get_log_dir_path")
            logDirectory = directory
            error = nil
        } catch {
            self.error = error.localizedDescription
            return
        }
        let tail = LogTailReader(directory: directory) { [weak self] lines in
            self?.append(lines)
        }
        await tail.start()
        while !Task.isCancelled {
            try? await Task.sleep(for: .seconds(3600))
        }
        tail.stop()
    }

    private func append(_ incoming: [LogLine]) {
        if paused {
            pending.append(contentsOf: incoming)
            if pending.count > Self.lineCap {
                pending.removeFirst(pending.count - Self.lineCap)
            }
            return
        }
        lines.append(contentsOf: incoming)
        if lines.count > Self.lineCap {
            lines.removeFirst(lines.count - Self.lineCap)
        }
    }

    /// Whether the stream is running is printed once, by the control that
    /// changes it: "Pause" can only mean it is live.
    func togglePaused() {
        paused.toggle()
        guard !paused, !pending.isEmpty else { return }
        let resumed = pending
        pending = []
        append(resumed)
    }

    func setFilter(_ level: LogLevel) {
        filter = level
    }

    func clearLines() {
        lines = []
        pending = []
    }

    func copyLines() {
        let text = visibleLines.map(\.transcript).joined(separator: "\n")
        guard !text.isEmpty else { return }
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(text, forType: .string)
        copied = true
        copyReset?.cancel()
        copyReset = Task { [weak self] in
            try? await Task.sleep(for: .milliseconds(1500))
            guard !Task.isCancelled else { return }
            self?.copied = false
        }
    }

    // MARK: - Release note preview

    /// Opens the newest bundled release note without marking it as seen.
    func previewReleaseNote() {
        whatsNew.previewLatest()
    }

    // MARK: - Plumbing

    private func call(_ work: @escaping () async throws -> Void) {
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
