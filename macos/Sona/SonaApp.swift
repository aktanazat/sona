import AppIntents
import AppKit
import SwiftUI

@main
struct SonaApp: App {
    @NSApplicationDelegateAdaptor(SonaAppDelegate.self) private var appDelegate
    @FocusedValue(\.markdownLink) private var markdownLink

    private var model: AppModel { appDelegate.model }

    var body: some Scene {
        Window("Sona", id: "main") {
            Shell().environment(model)
                // In the Dock and the app switcher only while one of its
                // windows is open; the rest of the time Sona is its menu bar mark.
                .onAppear {
                    model.windowOpened()
                    model.mainWindowOpen = true
                }
                .onDisappear {
                    model.windowClosed()
                    model.mainWindowOpen = false
                }
        }
        .windowStyle(.hiddenTitleBar)
        .windowToolbarStyle(.unified(showsTitle: false))
        .defaultSize(width: 1240, height: 820)
        // Sona lives in the menu bar: the window opens when something asks for
        // it, and at launch only when it was open at the last quit.
        .defaultLaunchBehavior(.suppressed)
        .restorationBehavior(.disabled)
        // A link or file opened from outside goes to the app delegate, which
        // opens the window when the link asks for it. Left to SwiftUI, every
        // one would open this window too, a link to Settings or to no page
        // included.
        .handlesExternalEvents(matching: [])
        .commands {
            CommandGroup(replacing: .newItem) { OpenInWindowMenuItem(model: model) }
            SendSelectionCommand(model: model)
            CommandGroup(replacing: .sidebar) { SidebarMenuItem(model: model) }
            CommandGroup(replacing: .appSettings) {
                Button("Settings…") { model.openSettings() }
                    .keyboardShortcut(",", modifiers: .command)
            }
            CommandGroup(replacing: .appTermination) {
                Button("Quit Sona") { model.quit() }
                    .keyboardShortcut("q", modifiers: .command)
            }
            CommandMenu("Capture") {
                CaptureMenuItem(model: model)
                Button("Record a Meeting") { model.recordMeeting() }
                ScreenRecordingMenuItem(model: model)
                Divider()
                Button("Search Sona…") {
                    if let markdownLink { markdownLink() } else { model.toggleSearch() }
                }
                    .keyboardShortcut("k", modifiers: .command)
            }
            CommandGroup(replacing: .help) {
                Button("Sona Help") { model.about.openRepository() }
                Divider()
                Button("Report Issue…") { model.reportProblem() }
                    .disabled(model.sheet != nil)
                Divider()
                Button("Keyboard Shortcuts") { model.openKeyboardShortcuts() }
                    .keyboardShortcut("/", modifiers: .command)
            }
        }

        WindowGroup("Sona", id: "item", for: ItemWindow.self) { $item in
            if let item { ItemWindowView(item: item).environment(model) }
        }
        .windowStyle(.hiddenTitleBar)
        .windowToolbarStyle(.unified(showsTitle: false))
        .defaultSize(width: 900, height: 760)
        .restorationBehavior(.disabled)
        .handlesExternalEvents(matching: [])
        .commandsRemoved()

        Settings {
            SettingsWindow().environment(model)
        }
        .windowStyle(.hiddenTitleBar)
        .windowToolbarStyle(.unified(showsTitle: false))
        .defaultSize(width: 1100, height: 760)
        .windowResizability(.contentMinSize)

        MenuBarExtra {
            MenuBarMenu().environment(model)
        } label: {
            MenuBarMark(model: model)
        }
    }
}

/// The app's single lifetime owner. Ordinary quit waits for a capture that
/// is starting or finishing, asks before it ends a dictation, a meeting or a
/// screen recording, waits for editable notes, and stops what the person
/// agreed to stop; the core keeps running until AppKit actually commits to
/// termination.
@MainActor
final class SonaAppDelegate: NSObject, NSApplicationDelegate {
    let model = AppModel()
    private var terminationPending = false

    /// AppKit answers a quit sent by AppleScript or the Dock by refusing it
    /// while a sheet is up, before Sona is asked. Sona takes that event and
    /// quits the way its own Quit does.
    func applicationWillFinishLaunching(_ notification: Notification) {
        NSAppleEventManager.shared().setEventHandler(
            self, andSelector: #selector(quitEvent(_:reply:)),
            forEventClass: AEEventClass(kCoreEventClass), andEventID: AEEventID(kAEQuitApplication))
        let model = model
        AppDependencyManager.shared.add(dependency: model)
        NSApp.servicesProvider = self
    }

    @objc private func quitEvent(_ event: NSAppleEventDescriptor, reply: NSAppleEventDescriptor) {
        model.quit()
    }

    /// Services > Create Sona Task from Selection: the first line is the
    /// title and the rest its details. The new task opens so it can be edited.
    @objc func createTask(
        _ pasteboard: NSPasteboard, userData: String?, error: AutoreleasingUnsafeMutablePointer<NSString>
    ) {
        guard let task = Self.task(from: pasteboard.string(forType: .string) ?? "") else {
            error.pointee = "Select some text to make a task from."
            return
        }
        let model = model
        Task {
            do {
                let item = try await model.addTask(task.title, details: task.details, projectId: nil)
                model.openTask(item.id)
            } catch {
                model.reveal()
                model.go(.tasks)
            }
        }
    }

    private static func task(from selection: String) -> (title: String, details: String?)? {
        let text = selection.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let firstLine = text.split(whereSeparator: \.isNewline).first else { return nil }
        let title = firstLine.trimmingCharacters(in: .whitespaces)
        let rest = text.dropFirst(firstLine.count).trimmingCharacters(in: .whitespacesAndNewlines)
        return (title, rest.isEmpty ? nil : rest)
    }

    func application(_ application: NSApplication, open urls: [URL]) {
        for url in urls { model.open(url: url) }
    }

    func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
        guard !terminationPending else { return .terminateLater }
        terminationPending = true
        model.pauseQuietReview()
        Task {
            await model.waitForCapturesToSettle()
            let meeting = await stoppableMeeting() != nil
            let screen = model.recorder.phase.activity == .running
            let dictation = if case .recording = model.capture { true } else { false }
            if meeting || screen || dictation,
               !confirmStopping(meeting: meeting, screen: screen, dictation: dictation) {
                terminationPending = false
                model.resumeQuietReview()
                sender.reply(toApplicationShouldTerminate: false)
                model.restoreSheetAfterCancelledQuit()
                return
            }
            if dictation {
                model.stopCapture()
                await model.waitForDictationToFinish()
            }
            repeat {
                guard await model.live.flushLiveNotes() else {
                    cancelTermination(
                        sender, place: .meetings,
                        message: "Your meeting notes could not be saved. Your words are still in the editor.",
                        detail: model.live.notesError, button: "Keep editing")
                    return
                }
                guard await model.scratchpad.flush() else {
                    cancelTermination(
                        sender, place: .scratchpad,
                        message: "Your scratchpad note could not be saved. Your words are still in the editor.",
                        detail: model.scratchpad.error, button: "Keep editing")
                    return
                }
                for note in model.windowNotes {
                    guard await note.flush() else {
                        cancelTermination(
                            sender, place: .scratchpad,
                            message: "A note in its own window could not be saved. Your words are still in that window.",
                            detail: note.error, button: "Keep editing")
                        return
                    }
                }
                // A person may type in any editor while another's request
                // is out. All must be settled in this same turn.
            } while model.live.hasPendingLiveNotes || model.scratchpad.hasPendingSave
                || model.windowNotes.contains(where: \.hasPendingSave)
            if meeting {
                guard await stopMeeting(sender) else { return }
            }
            if screen {
                await model.recorder.stopAndSave().value
            }
            sender.reply(toApplicationShouldTerminate: true)
        }
        return .terminateLater
    }

    /// True when the person chose to stop the capture and quit.
    private func confirmStopping(meeting: Bool, screen: Bool, dictation: Bool) -> Bool {
        let alert = NSAlert()
        alert.alertStyle = .warning
        let recording = [meeting ? "a meeting" : nil, screen ? "the screen" : nil, dictation ? "a dictation" : nil]
            .compactMap(\.self)
        let subject = ListFormatter.localizedString(byJoining: recording)
        alert.messageText = subject.prefix(1).uppercased() + subject.dropFirst()
            + (recording.count == 1 ? " is recording" : " are recording")
        var lines: [String] = []
        if meeting { lines.append("The meeting stops now and its audio is kept.") }
        if screen { lines.append("The screen recording stops and is saved.") }
        if dictation { lines.append("The dictation stops, and Sona quits once its words are saved.") }
        alert.informativeText = lines.joined(separator: "\n")
        alert.addButton(withTitle: "Stop and Quit")
        alert.addButton(withTitle: "Keep Recording").keyEquivalent = "\u{1b}"
        NSApp.activate()
        return alert.runModal() == .alertFirstButtonReturn
    }

    /// Quit goes on only once the meeting is no longer capturing: a refused
    /// stop keeps Sona open, since quitting would cut the capture off.
    private func stopMeeting(_ sender: NSApplication) async -> Bool {
        guard let session = await stoppableMeeting() else { return true }
        var detail: String?
        do {
            let result: MeetingMutationResult = try await model.core.request(
                "meeting_stop",
                MeetingLiveRequest.stop(session.sessionId, revision: session.revision, surface: .quit))
            if result.receipt.result == .committed { return true }
            detail = result.receipt.refusal
        } catch {
            detail = error.localizedDescription
        }
        guard await stoppableMeeting() != nil else { return true }
        cancelTermination(
            sender, place: .meetings,
            message: "The meeting could not be stopped, so it is still recording.",
            detail: detail, button: "Keep Recording")
        return false
    }

    /// The capture a quit would cut off. A meeting's start or stop holds the
    /// lock this read takes, so a meeting starting is reported once it
    /// records, and one stopping is not reported once it is sealed.
    private func stoppableMeeting() async -> MeetingSessionSnapshot? {
        do {
            let active: MeetingConsentPanelSessionState? =
                try await model.core.request("meeting_consent_panel_active_state")
            return active?.snapshot
        } catch {
            return nil
        }
    }

    private func cancelTermination(
        _ sender: NSApplication, place: Place, message: String, detail: String?, button: String
    ) {
        terminationPending = false
        model.resumeQuietReview()
        sender.reply(toApplicationShouldTerminate: false)
        model.sheet = nil
        model.paletteShown = false
        model.go(place)
        if place == .scratchpad { model.scratchpad.focusDraft() }
        model.reveal()

        let alert = NSAlert()
        alert.alertStyle = .warning
        alert.messageText = "Sona stayed open"
        alert.informativeText = detail.map { "\(message)\n\n\($0)" } ?? message
        alert.addButton(withTitle: button)
        alert.runModal()
    }

    func applicationWillTerminate(_ notification: Notification) {
        model.pauseQuietReview()
        model.rememberMainWindow()
        model.core.shutdown()
    }
}

extension CaptureState {
    /// The menu bar mark: the Sona mark, badged with what the core is doing.
    var mark: String {
        switch self {
        case .idle: "Mark"
        case .recording: "MarkRecording"
        case .working: "MarkWorking"
        }
    }
}

/// The menu bar mark. It is on screen from launch while the window is not,
/// so it is the view that hands the window's opener to the model.
struct MenuBarMark: View {
    let model: AppModel
    @Environment(\.openWindow) private var openWindow
    @Environment(\.openSettings) private var openSettings

    var body: some View {
        HStack(spacing: 6) {
            Image(model.recorder.phase.activity == .running ? "MarkRecording" : model.capture.mark)
            if model.prep.preferences?.menuBarEnabled == true && model.prep.upcoming?.access == .authorized {
                Text(model.prep.menuSummary.label)
                    .lineLimit(1)
            }
        }
        .onAppear {
            model.presentMainWindow = { openWindow(id: "main") }
            model.presentItemWindow = { openWindow(value: $0) }
            model.presentSettings = { openSettings() }
            model.reopenMainWindow()
        }
        .task(id: model.ready) {
            if model.ready { await model.prep.watchMenu() }
        }
    }
}

/// The start/stop item of a menu, with ⌘R. While the words are being worked
/// on it names the stage and is disabled, since there is nothing to stop.
struct CaptureMenuItem: View {
    let model: AppModel

    var body: some View {
        Button(title) { model.toggleCapture() }
            .keyboardShortcut("r", modifiers: .command)
            .disabled(model.captureActionTitle == nil)
    }

    private var title: String {
        switch model.capture {
        case .idle: "Start Recording"
        case .recording: "Stop Recording"
        case let .working(kind): "\(kind.capitalized)…"
        }
    }
}

struct SidebarMenuItem: View {
    let model: AppModel

    var body: some View {
        Button(model.sidebarHidden ? "Show Sidebar" : "Hide Sidebar") { model.setSidebarHidden(!model.sidebarHidden) }
            .keyboardShortcut("s", modifiers: [.control, .command])
    }
}

/// The screen recorder's item of a menu: a way in while the screen is not
/// recording, a stop that saves while it is.
struct ScreenRecordingMenuItem: View {
    let model: AppModel

    var body: some View {
        switch model.recorder.phase.activity {
        case .none: Button("Record the Screen") { model.recordScreen() }
        case .running: Button("Stop Screen Recording") { model.stopScreenRecording() }
        case .settling: Button("Stop Screen Recording") {}.disabled(true)
        }
    }
}

/// The screen recording's line of the menu bar menu, while there is one.
struct ScreenRecordingStatus: View {
    let store: RecorderStore

    var body: some View {
        switch store.phase {
        case .recording: Text("Recording the screen")
        case .paused: Text("Screen recording paused")
        case .starting: Text("Starting the screen recording…")
        case .finalizing: Text("Saving the screen recording…")
        case .checking, .permission, .idle, .selectingSource, .previewing, .saved, .failed: EmptyView()
        }
    }
}

/// The menu bar item: the state, the actions, the way in.
struct MenuBarMenu: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        if model.coreStopped {
            Text(model.coreRestarting ? "Restarting the engine…" : "Sona's engine stopped")
            Divider()
            Button("Restart the Engine") { model.restartCore() }
                .disabled(model.coreRestarting)
        } else {
            let screen = model.recorder.phase.activity != .none
            if screen {
                ScreenRecordingStatus(store: model.recorder)
            }
            if !screen || model.capture != .idle {
                CaptureClock(state: model.capture, idleText: "Ready · \(model.pillMode ?? "Dictate")")
            }
            if model.prep.preferences?.menuBarEnabled == true {
                let summary = model.prep.menuSummary
                Divider()
                if let event = summary.event {
                    Button(summary.label) { model.openBrief(event.eventKey) }
                    if let join = summary.join {
                        Button("Join \(join.title)") {
                            Task {
                                if let url = await model.prep.joinURL(for: join), !model.coreStopped {
                                    NSWorkspace.shared.open(url)
                                }
                            }
                        }
                        .disabled(model.prep.joiningFromMenu)
                    }
                } else {
                    Text(summary.label)
                    if model.prep.upcoming?.access != .authorized {
                        Button("Meeting settings…") {
                            model.reveal()
                            model.showSettings(.meetings)
                        }
                    }
                }
            }
            Divider()
            CaptureMenuItem(model: model)
            Button("Record a Meeting") { model.recordMeeting() }
            ScreenRecordingMenuItem(model: model)
        }
        Divider()
        Button("Open Sona") { model.reveal() }
        Button("Dictation History") { model.openDictationHistory() }
            .disabled(model.sheet != nil)
        Button("Settings…") { model.openSettings() }
            .keyboardShortcut(",", modifiers: .command)
        Divider()
        Button("Quit Sona") { model.quit() }
            .keyboardShortcut("q", modifiers: .command)
    }
}

/// The text an editor has selected, and the `sona://` link to what it is in.
/// The focused editor publishes it; ⌘J sends it to Talk to Sona as a quote.
struct QuotedSelection: Equatable {
    let text: String
    let link: String

    var draft: String {
        let quoted = text.split(separator: "\n", omittingEmptySubsequences: false)
            .map { "> \($0)" }
            .joined(separator: "\n")
        return "\(quoted)\n\n\(link)\n\n"
    }
}

private struct QuotedSelectionKey: FocusedValueKey {
    typealias Value = QuotedSelection
}

extension FocusedValues {
    var quotedSelection: QuotedSelection? {
        get { self[QuotedSelectionKey.self] }
        set { self[QuotedSelectionKey.self] = newValue }
    }
}

struct SendSelectionCommand: Commands {
    let model: AppModel
    @FocusedValue(\.quotedSelection) private var quoted: QuotedSelection?

    var body: some Commands {
        CommandGroup(after: .pasteboard) {
            Button("Send Selection to Talk to Sona") {
                if let quoted { model.discussSelection(quoted) }
            }
            .keyboardShortcut("j", modifiers: .command)
            .disabled(quoted == nil)
        }
    }
}
