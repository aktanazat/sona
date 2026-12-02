import SwiftUI
import UniformTypeIdentifiers
import UIKit

struct PhoneLibraryScreen: View {
    @ObservedObject var model: AppModel
    @ObservedObject var library: PhoneLibrary
    @State private var filter: PhoneNote.Kind?
    @State private var newNote = false
    @State private var draft = ""
    @State private var importing = false
    @State private var importBusy = false
    @State private var search = ""
    @State private var savingDraft = false
    @State private var projection = SearchProjection()
    @Environment(\.horizontalSizeClass) private var sizeClass

    var body: some View {
        let (days, remoteMeetings) = projection.results(
            revision: library.revision, board: model.board, search: search, filter: filter,
            calendar: .current, local: { self.days(using: $0) }, remote: { self.remoteMeetings })
        LibraryNavigation(split: sizeClass == .regular) {
            List {
                Section {
                    Picker("library.filter", selection: $filter) {
                        Text("library.all").tag(PhoneNote.Kind?.none)
                        Text("library.notes").tag(PhoneNote.Kind?.some(.note))
                        Text("library.dictations").tag(PhoneNote.Kind?.some(.dictation))
                        Text("library.meetings").tag(PhoneNote.Kind?.some(.meeting))
                    }
                    .pickerStyle(.segmented)
                    .listRowBackground(Color.clear)
                    .listRowInsets(EdgeInsets())
                    .listRowSeparator(.hidden)
                    if let error = library.error {
                        Text(error)
                            .font(.footnote)
                            .foregroundStyle(Theme.recording)
                            .listRowBackground(Color.clear)
                            .listRowInsets(EdgeInsets(top: 8, leading: 4, bottom: 0, trailing: 4))
                            .listRowSeparator(.hidden)
                    }
                }
                if model.isPaired || model.board?.memoryIndex != nil {
                    Section {
                        ForEach(PhoneMemorySection.allCases) { section in
                            NavigationLink {
                                PhoneMemoryScreen(model: model, selection: section, search: search)
                            } label: {
                                Label(section.title, systemImage: section.symbol)
                                    .foregroundStyle(Theme.textPrimary)
                                    .frame(minHeight: 44, alignment: .leading)
                            }
                        }
                    } header: {
                        Text(String(localized: "memory.fromMac", defaultValue: "Memory from your Mac"))
                            .font(.subheadline.weight(.semibold))
                            .foregroundStyle(Theme.textSecondary)
                            .textCase(nil)
                    }
                    .listRowBackground(Theme.surface)
                }
                if importBusy {
                    Section {
                        ProgressView("library.importing")
                    }
                    .listRowBackground(Theme.surface)
                }
                if library.notes == nil && library.error == nil {
                    Section { ProgressView() }
                } else if library.notes != nil && days.isEmpty && remoteMeetings.isEmpty {
                    Section {
                        VStack(spacing: 4) {
                            Text("library.empty")
                                .font(.body.weight(.semibold))
                                .foregroundStyle(Theme.textPrimary)
                            Text("library.emptyHint")
                                .font(.subheadline)
                                .foregroundStyle(Theme.textSecondary)
                        }
                        .multilineTextAlignment(.center)
                        .frame(maxWidth: .infinity, minHeight: 120)
                        .listRowBackground(Color.clear)
                    }
                }
                ForEach(days) { day in
                    Section {
                        row(day.first)
                    } header: {
                        Text(Self.dayTitle.string(from: day.first.date))
                            .font(.subheadline.weight(.semibold))
                            .foregroundStyle(Theme.textSecondary)
                            .textCase(nil)
                    }
                    ForEach(day.rest) { note in
                        Section { row(note) }
                    }
                }
                if filter == nil || filter == .meeting {
                    Section {
                        if model.boardState == .syncing { ProgressView("board.syncing") }
                        if model.boardState == .offline {
                            Text("board.offline").font(.footnote).foregroundStyle(Theme.textSecondary)
                        }
                        if !model.isPaired {
                            Text("library.pairToRead").font(.footnote).foregroundStyle(Theme.textSecondary)
                        } else if remoteMeetings.isEmpty && model.boardState != .syncing {
                            Text("library.noMacMeetings").font(.footnote).foregroundStyle(Theme.textSecondary)
                        }
                        ForEach(remoteMeetings) { meeting in
                            NavigationLink {
                                PhoneConversationScreen(meeting: meeting)
                            } label: {
                                VStack(alignment: .leading, spacing: 4) {
                                    Text(meeting.session.title)
                                        .font(.body.weight(.semibold))
                                        .foregroundStyle(Theme.textPrimary)
                                    Text(meeting.date, style: .date)
                                        .font(.footnote)
                                        .foregroundStyle(Theme.textTertiary)
                                }
                                .padding(.vertical, 4)
                            }
                        }
                    } header: {
                        Text("library.fromMac")
                            .font(.subheadline.weight(.semibold))
                            .foregroundStyle(Theme.textSecondary)
                            .textCase(nil)
                    }
                    .listRowBackground(Theme.surface)
                }
                Section {
                    NavigationLink("calls.title") { PhoneCallsScreen(model: model, calls: model.calls) }
                        .foregroundStyle(Theme.textPrimary)
                    Button("library.importCall") { importing = true }
                        .disabled(importBusy || model.recorder.isRecording)
                } header: {
                    Text("library.calls")
                        .font(.subheadline.weight(.semibold))
                        .foregroundStyle(Theme.textSecondary)
                        .textCase(nil)
                } footer: {
                    Text("library.callExplanation")
                        .foregroundStyle(Theme.textSecondary)
                }
                .listRowBackground(Theme.surface)
            }
            .listStyle(.insetGrouped)
            .listSectionSpacing(.custom(12))
            .scrollContentBackground(.hidden)
            .readableColumn()
            .background(Theme.background)
            .navigationTitle("library.title")
            .navigationBarTitleDisplayMode(.inline)
            .searchable(text: $search)
            .onChange(of: model.librarySearchRequest, initial: true) { _, term in
                guard let term else { return }
                search = term
                model.librarySearchRequest = nil
            }
            .navigationDestination(item: $model.openedNote) { id in
                if let notes = library.notes {
                    if let note = notes.first(where: { $0.id == id }) {
                        PhoneNoteScreen(model: model, library: library, note: note)
                    } else {
                        ContentUnavailableView("library.noteGone", systemImage: "note.text")
                    }
                } else if let error = library.error {
                    Text(error).foregroundStyle(Theme.recording)
                } else {
                    ProgressView()
                }
            }
            .task { _ = try? await library.loadedNotes() }
            .task { await model.refreshBoard() }
            .refreshable { await model.refreshBoard() }
            .toolbar {
                Button { newNote = true } label: { Label("library.new", systemImage: "square.and.pencil") }
            }
            .sheet(isPresented: $newNote.yielding(to: model)) {
                NavigationStack {
                    TextEditor(text: $draft)
                        .font(.body)
                        .foregroundStyle(Theme.textPrimary)
                        .scrollContentBackground(.hidden)
                        .overlay(alignment: .topLeading) {
                            if draft.isEmpty {
                                Text("library.noteText")
                                    .foregroundStyle(Theme.textTertiary)
                                    .padding(.top, 8)
                                    .padding(.leading, 5)
                                    .allowsHitTesting(false)
                                    .accessibilityHidden(true)
                            }
                        }
                        .padding(.horizontal, Theme.pageInset)
                        .background(Theme.background)
                        .accessibilityLabel("library.noteText")
                        .navigationTitle("library.new")
                        .navigationBarTitleDisplayMode(.inline)
                        .toolbar {
                            ToolbarItem(placement: .cancellationAction) { Button("dictation.cancel") { newNote = false } }
                            ToolbarItem(placement: .confirmationAction) {
                                Button("capture.save") {
                                    guard !savingDraft else { return }
                                    savingDraft = true
                                    let text = draft
                                    Task {
                                        defer { savingDraft = false }
                                        if await model.captureTyped(text, images: []), draft == text { draft = ""; newNote = false }
                                    }
                                }.disabled(savingDraft || draft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                            }
                        }
                }
                .tint(Theme.accent)
            }
            .fileImporter(isPresented: $importing, allowedContentTypes: [.audio]) { result in
                switch result {
                case .failure(let error): library.error = error.localizedDescription
                case .success(let url):
                    importBusy = true
                    Task { await model.importRecording(url); importBusy = false }
                }
            }
        }
        .tint(Theme.accent)
    }

    /// A stack on a phone; on a wide screen such as an iPad's, the list beside the note or
    /// meeting it opens.
    private struct LibraryNavigation<Content: View>: View {
        let split: Bool
        @ViewBuilder let content: Content

        var body: some View {
            if split {
                NavigationSplitView {
                    content
                } detail: {
                    ContentUnavailableView("library.choose", systemImage: "note.text")
                        .background(Theme.background)
                }
            } else {
                NavigationStack { content }
            }
        }
    }

    private func row(_ note: PhoneNote) -> some View {
        NavigationLink {
            PhoneNoteScreen(model: model, library: library, note: note)
        } label: {
            VStack(alignment: .leading, spacing: 6) {
                if note.text.isEmpty || !note.text.hasPrefix(note.title) {
                    Text(note.title.isEmpty ? NSLocalizedString("library.untitled", comment: "") : note.title)
                        .font(.body.weight(.semibold))
                        .foregroundStyle(Theme.textPrimary)
                        .lineLimit(2)
                }
                if !note.text.isEmpty {
                    Text(note.text)
                        .font(.body)
                        .foregroundStyle(Theme.textPrimary)
                        .lineLimit(3)
                }
                HStack(spacing: 6) {
                    Image(systemName: Self.symbol(note.kind))
                        .accessibilityHidden(true)
                    Text(note.date, style: .time)
                    if let duration = note.duration {
                        Text(Duration.seconds(duration).formatted(.time(pattern: .minuteSecond)))
                    }
                }
                .font(.footnote)
                .foregroundStyle(Theme.textTertiary)
            }
            .padding(.vertical, 6)
        }
        .navigationLinkIndicatorVisibility(.hidden)
        .swipeActions {
            Button("library.delete", role: .destructive) {
                model.deleteLocalNote(note)
            }
        }
        .contextMenu {
            Button { UIPasteboard.general.string = note.text } label: {
                Label("library.copy", systemImage: "doc.on.doc")
            }
            .disabled(note.text.isEmpty)
            ShareLink(item: note.text) { Label("library.share", systemImage: "square.and.arrow.up") }
                .disabled(note.text.isEmpty)
            Button(role: .destructive) {
                model.deleteLocalNote(note)
            } label: {
                Label("library.delete", systemImage: "trash")
            }
        }
        .listRowBackground(Theme.surface)
    }

    private static func symbol(_ kind: PhoneNote.Kind) -> String {
        switch kind {
        case .note: return "text.alignleft"
        case .dictation: return "mic"
        case .meeting: return "waveform"
        }
    }

    private static let dayTitle: DateFormatter = {
        let formatter = DateFormatter()
        formatter.dateStyle = .medium
        formatter.timeStyle = .none
        formatter.doesRelativeDateFormatting = true
        return formatter
    }()

    private struct DayRun: Identifiable {
        let first: PhoneNote
        var rest: [PhoneNote] = []
        var id: UUID { first.id }
    }

    private final class SearchProjection {
        private struct Query: Equatable {
            let text: String
            let kind: PhoneNote.Kind?
            let calendar: Calendar
        }
        private var query: Query?
        private var libraryRevision: UInt64?
        private var board: BoardIndex?
        private var days: [DayRun] = []
        private var meetings: [PhoneMeeting] = []

        func results(
            revision: UInt64?, board: BoardIndex?, search: String, filter: PhoneNote.Kind?, calendar: Calendar,
            local: (Calendar) -> [DayRun], remote: () -> [PhoneMeeting]
        ) -> ([DayRun], [PhoneMeeting]) {
            let next = Query(text: search, kind: filter, calendar: calendar)
            if next != query || revision != libraryRevision { days = local(calendar) }
            if next != query || self.board?.heads != board?.heads { meetings = remote() }
            query = next
            libraryRevision = revision
            self.board = board
            return (days, meetings)
        }
    }

    /// Runs of notes from the same day, in library order. A day that recurs later in the
    /// list starts a new run rather than pulling its notes out of order.
    private func days(using calendar: Calendar) -> [DayRun] {
        var runs: [DayRun] = []
        for note in library.notes ?? [] where (filter == nil || note.kind == filter) &&
            (search.isEmpty || note.title.localizedStandardContains(search) || note.text.localizedStandardContains(search)) {
            if let last = runs.last?.first.date, calendar.isDate(last, inSameDayAs: note.date) {
                runs[runs.count - 1].rest.append(note)
            } else {
                runs.append(DayRun(first: note))
            }
        }
        return runs
    }

    private var remoteMeetings: [PhoneMeeting] {
        guard filter == nil || filter == .meeting else { return [] }
        let meetings = model.board?.meetings ?? []
        guard !search.isEmpty else { return meetings }
        return meetings.filter {
            $0.session.title.localizedStandardContains(search) ||
                $0.savedNotes.localizedStandardContains(search) || $0.transcript.localizedStandardContains(search) ||
                $0.originalTranscript.localizedStandardContains(search) ||
                ($0.user_notes?.body.localizedStandardContains(search) ?? false) ||
                ($0.manual_notes ?? []).contains { $0.body.localizedStandardContains(search) } ||
                ($0.conversation_context?.location?.name.localizedStandardContains(search) ?? false)
        }
    }
}

extension View {
    /// Hides the tab bar under a screen pushed on a phone. Beside the list on a wide screen,
    /// such as an iPad's, the tabs stay.
    func tabBarHiddenWhenPushed() -> some View {
        modifier(PushedTabBar())
    }
}

private struct PushedTabBar: ViewModifier {
    @Environment(\.horizontalSizeClass) private var sizeClass

    func body(content: Content) -> some View {
        content.toolbar(sizeClass == .regular ? .automatic : .hidden, for: .tabBar)
    }
}

private struct PhoneNoteScreen: View {
    @ObservedObject var model: AppModel
    @ObservedObject var library: PhoneLibrary
    @State var note: PhoneNote
    @StateObject private var playback = NotePlayback()
    @State private var saved = false
    @State private var saving = false

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            TextField("library.noteTitle", text: $note.title)
                .font(.title3.weight(.semibold))
                .foregroundStyle(Theme.textPrimary)
                .frame(minHeight: 44)
            HStack(spacing: 6) {
                Text(note.date.formatted(date: .abbreviated, time: .shortened))
                if saved {
                    Text("library.saved")
                }
            }
            .font(.footnote)
            .foregroundStyle(Theme.textTertiary)
            TextEditor(text: $note.text)
                .font(.body)
                .foregroundStyle(Theme.textPrimary)
                .scrollContentBackground(.hidden)
                .frame(maxHeight: .infinity)
                .padding(.horizontal, -5)
                .accessibilityLabel("library.noteText")
            if let error = library.error {
                Text(error)
                    .font(.footnote)
                    .foregroundStyle(Theme.recording)
            }
            if library.audioURL(note) != nil {
                audio
            }
        }
        .frame(maxWidth: Theme.readableWidth)
        .padding(.horizontal, Theme.pageInset)
        .padding(.bottom, 8)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .top)
        .background(Theme.background)
        .navigationTitle("library.note")
        .navigationBarTitleDisplayMode(.inline)
        .tabBarHiddenWhenPushed()
        .toolbar {
            ToolbarItem(placement: .bottomBar) {
                Button("library.saveChanges") {
                    guard !saving else { return }
                    saving = true
                    let changes = note
                    Task {
                        defer { saving = false }
                        do {
                            try await library.update(changes)
                            saved = note == changes
                        } catch { library.error = error.localizedDescription }
                    }
                }
                .disabled(saved || saving)
            }
            ToolbarSpacer(.flexible, placement: .bottomBar)
            ToolbarItemGroup(placement: .bottomBar) {
                Button { UIPasteboard.general.string = note.text } label: {
                    Label("library.copy", systemImage: "doc.on.doc")
                }
                ShareLink(item: note.text) { Label("library.share", systemImage: "square.and.arrow.up") }
            }
        }
        .onChange(of: note) { _, _ in saved = false }
        .task { if let url = library.audioURL(note) { playback.load(url) } }
        .onDisappear { playback.stop() }
    }

    private var audio: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 12) {
                Button {
                    model.dictation.endWarmSession()
                    playback.toggle()
                } label: {
                    Image(systemName: playback.playing ? "pause.fill" : "play.fill")
                        .font(.body.weight(.semibold))
                        .frame(width: 44, height: 44)
                        .background(Theme.inset, in: Circle())
                }
                .buttonStyle(.plain)
                .foregroundStyle(Theme.textPrimary)
                .disabled(model.recorder.isRecording || model.dictation.isBusy)
                .accessibilityLabel(Text(playback.playing ? "library.pause" : "library.play"))
                Slider(value: Binding(get: { playback.position }, set: { playback.seek($0) }),
                       in: 0...max(playback.duration, 0.001))
                    .accessibilityLabel("library.position")
                Picker("library.speed", selection: $playback.rate) {
                    Text("1×").tag(Float(1)); Text("1.5×").tag(Float(1.5)); Text("2×").tag(Float(2))
                }
                .pickerStyle(.menu)
                .labelsHidden()
                .accessibilityLabel(Text("library.speed"))
            }
            if let error = playback.error {
                Text(error)
                    .font(.footnote)
                    .foregroundStyle(Theme.recording)
            }
        }
        .padding(12)
        .background(Theme.surface, in: RoundedRectangle(cornerRadius: Theme.cardRadius, style: .continuous))
        .accessibilityElement(children: .contain)
        .accessibilityLabel(Text("library.audio"))
    }
}
