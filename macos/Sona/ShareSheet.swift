import SwiftUI
import WebKit

/// One transcript turn under edit. Each is its own object so a keystroke
/// redraws its row and nothing else, however long the transcript is.
@Observable
final class ShareTurn: Identifiable {
    let id: Int
    let s: Int
    let t: Double
    var text: String

    init(id: Int, turn: SharedTurn) {
        self.id = id
        s = turn.s
        t = turn.t
        text = turn.text
    }
}

/// The page the preview draws: the file the core wrote, and the page JSON
/// that redraws it in place.
struct SharePreviewFrame: Equatable {
    let html: URL
    let audio: String?
    let page: Data
    let generation: Int
    let momentDigest: String?
}

/// One meeting's draft while the share sheet is open. Every edit is held
/// here, previewed and saved a quarter second after the last keystroke, so
/// closing the sheet keeps it.
@MainActor
@Observable
final class ShareSheetModel {
    enum Phase: Equatable {
        case loading
        case unreadable(String)
        case editing
        case publishing
        case published
        case failed(String)
    }

    let meetingId: String
    private(set) var phase: Phase = .loading
    private(set) var preparedBy: String?
    private(set) var audioAvailable = false
    private(set) var durationS: Double?

    var include = SharedInclude(
        title: true, summary: true, actionItems: true, decisions: true, notes: false, transcript: false, audio: false
    ) { didSet { edited() } }
    var speakers = SharedSpeakers.names { didSet { edited() } }
    var expiry = SharedExpiry.never { didSet { edited() } }
    /// Who the page is written for; `nil` shares the whole meeting.
    var forPerson: String? { didSet { edited() } }
    var title = "" { didSet { edited() } }
    var summary: [String] = [] { didSet { edited() } }
    var decisions: [String] = [] { didSet { edited() } }
    var actionItems: [SharedActionItem] = [] { didSet { edited() } }
    var notes: [String] = [] { didSet { edited() } }
    var speakerNames: [String] = [] { didSet { edited() } }
    private(set) var turns: [ShareTurn] = []
    private(set) var momentDraft: SharedDraft?
    private(set) var momentLoading = false
    private(set) var momentFailure: String?
    private(set) var reviewPending = false
    private(set) var frame: SharePreviewFrame?
    private(set) var previewFailure: String?
    private(set) var saveFailure: String?
    /// What the last preview's check found on the page.
    private(set) var checks: [ShareCheck] = []
    private(set) var record: SharedRecord?
    private(set) var stopFailure: String?
    private(set) var stopping = false
    private(set) var recapping = false
    private(set) var recapFailure: String?
    /// The summary the last rewrite replaced, and whether it was on the page; one Undo.
    private(set) var recapUndo: (summary: [String], included: Bool)?

    @ObservationIgnored private let core: Core
    @ObservationIgnored private let shared: SharedPagesStore
    @ObservationIgnored private var base: SharedDraft?
    @ObservationIgnored private var speakerOrder: [Int: Int] = [:]
    @ObservationIgnored private var adopting = false
    @ObservationIgnored private var dirty = false
    @ObservationIgnored private var revision = 0
    @ObservationIgnored private var pending: Task<Void, Never>?
    @ObservationIgnored private let previewOwner = UUID()
    @ObservationIgnored private var momentIO: Task<Void, Never>?
    @ObservationIgnored private var ownsMomentPreview = false
    @ObservationIgnored private var closed = false

    init(meetingId: String, core: Core, shared: SharedPagesStore) {
        self.meetingId = meetingId
        self.core = core
        self.shared = shared
    }

    var editable: Bool {
        switch phase {
        case .editing, .failed: true
        default: false
        }
    }

    func load() async {
        guard !closed else { return }
        phase = .loading
        do {
            let draft: SharedDraft = try await core.request(
                "shared_draft", CloudSyncRequest(request: ["meeting_id": meetingId]))
            guard !closed else { return }
            adopt(draft)
            phase = .editing
            if draft.moment != nil {
                await loadMoment(keeping: draft)
            } else {
                await sync()
            }
        } catch {
            phase = .unreadable(SharedFailure.words(error))
        }
    }

    var canPublish: Bool {
        editable && !momentLoading && !reviewPending && previewFailure == nil && frame != nil
            && (momentDraft == nil || frame?.momentDigest != nil)
    }

    func loadMoment(keeping previous: SharedDraft? = nil) async {
        guard !closed, editable, !momentLoading else { return }
        momentLoading = true
        defer { momentLoading = false }
        momentFailure = nil
        if momentDraft == nil { await flush() }
        do {
            let request = SharedFreshDraft(meeting_id: meetingId)
            var fresh: SharedDraft = try await core.request(
                "shared_draft", CloudSyncRequest(request: request))
            guard !closed else { return }
            let count = fresh.content.transcript.count
            guard count > 0 else {
                momentFailure = "This meeting has no transcript turns."
                if momentDraft != nil { exitMoment() } else if frame == nil { await sync() }
                return
            }
            if let previous, previous.content.transcript == fresh.content.transcript,
               let bounds = previous.moment, bounds.first >= 0,
               bounds.first <= bounds.last, bounds.last < count {
                fresh.moment = bounds
            } else {
                fresh.moment = SharedMoment(first: 0, last: 0)
            }
            fresh.include.audio = fresh.audioAvailable && (previous?.include.audio ?? true)
            momentDraft = fresh
            frame = nil
            await sync()
        } catch {
            momentFailure = SharedFailure.words(error)
            if momentDraft == nil, frame == nil { await sync() }
        }
    }

    func exitMoment() {
        releaseMomentPreview()
        momentDraft = nil
        frame = nil
        edited()
    }

    func chooseMomentTurn(_ index: Int, asStart: Bool) {
        guard var draft = momentDraft, var bounds = draft.moment else { return }
        if asStart {
            bounds.first = index
            bounds.last = max(index, bounds.last)
        } else {
            bounds.last = index
            bounds.first = min(index, bounds.first)
        }
        guard bounds != draft.moment else { return }
        draft.moment = bounds
        momentDraft = draft
        edited()
    }

    var momentAudio: Bool {
        get { momentDraft?.include.audio == true }
        set {
            momentDraft?.include.audio = newValue
            edited()
        }
    }

    /// "Speaker 2" counts people in the order they first speak, the way
    /// the page numbers them.
    func speakerLabel(_ index: Int) -> String {
        let number = "Speaker \(speakerOrder[index] ?? index + 1)"
        guard speakers == .names, speakerNames.indices.contains(index) else { return number }
        let name = speakerNames[index].trimmingCharacters(in: .whitespaces)
        return name.isEmpty ? number : name
    }

    func edited() {
        guard !closed, !adopting, editable else { return }
        dirty = true
        revision += 1
        reviewPending = true
        previewFailure = nil
        if momentDraft != nil {
            frame = nil
            releaseMomentPreview()
        }
        pending?.cancel()
        pending = Task { [weak self] in
            try? await Task.sleep(for: .milliseconds(250))
            guard !Task.isCancelled else { return }
            await self?.sync()
        }
    }

    /// Redraws the preview from the current edits, then saves them.
    func sync() async {
        guard !closed, let draft = current() else { return }
        dirty = false
        revision += 1
        let mine = revision
        reviewPending = true
        do {
            let preview: SharedPreview
            if draft.moment != nil {
                preview = try await renderMomentPreview(draft)
            } else {
                preview = try await core.request(
                    "shared_preview", CloudSyncRequest(request: SharedDraftBody(draft: draft)))
            }
            if mine == revision {
                frame = SharePreviewFrame(
                    html: URL(fileURLWithPath: preview.htmlPath),
                    audio: preview.audioPath,
                    page: try JSONEncoder().encode(preview.page),
                    generation: mine,
                    momentDigest: preview.momentDigest)
                checks = preview.checks
                previewFailure = nil
            }
        } catch {
            if mine == revision {
                checks = []
                previewFailure = SharedFailure.words(error)
            }
        }
        if mine == revision {
            reviewPending = false
            if draft.moment == nil { await save(draft) }
        }
    }

    private func renderMomentPreview(_ draft: SharedDraft) async throws -> SharedPreview {
        let previous = momentIO
        let work = Task { [core, previewOwner] in
            await previous?.value
            let request = SharedMomentPreviewBody(draft: draft, preview_owner: previewOwner)
            let preview: SharedPreview = try await core.request("shared_preview", CloudSyncRequest(request: request))
            return preview
        }
        ownsMomentPreview = true
        momentIO = Task { _ = try? await work.value }
        return try await work.value
    }

    private func releaseMomentPreview() {
        guard ownsMomentPreview else { return }
        ownsMomentPreview = false
        let previous = momentIO
        // Unstructured work finishes even if the view task was cancelled. A
        // pending render cannot recreate its preview after the release.
        momentIO = Task { [core, previewOwner] in
            await previous?.value
            let _: JSONValue? = try? await core.request(
                "shared_preview", CloudSyncRequest(request: SharedMomentPreviewRelease(release: previewOwner)))
        }
    }

    func close() async {
        closed = true
        revision += 1
        frame = nil
        releaseMomentPreview()
        await flush()
        await momentIO?.value
    }

    /// Saves what the sheet holds before it closes, when the last edit has
    /// not been saved yet.
    func flush() async {
        pending?.cancel()
        guard dirty, let draft = current(), draft.moment == nil else { return }
        dirty = false
        await save(draft)
    }

    func publish() async {
        guard canPublish, let draft = current() else { return }
        let request = SharedPublishBody(draft: draft, moment_digest: frame?.momentDigest)
        pending?.cancel()
        phase = .publishing
        do {
            let record: SharedRecord = try await core.request(
                "shared_publish", CloudSyncRequest(request: request))
            shared.replace(record)
            if record.phase == .failed {
                phase = .failed(record.error ?? "The page did not go live. Nothing was shared.")
            } else {
                self.record = record
                phase = .published
            }
            if draft.moment != nil, phase == .published {
                frame = nil
                releaseMomentPreview()
            }
        } catch {
            if draft.moment != nil,
               ["moment_changed", "audio_unavailable", "moment_overlap"].contains(SharedFailure.code(error) ?? "") {
                phase = .editing
                frame = nil
                previewFailure = SharedFailure.words(error)
                releaseMomentPreview()
            } else {
                phase = .failed(SharedFailure.words(error))
            }
            await shared.readSite()
        }
    }

    /// After a version for one person: back to the same draft, his edits
    /// kept, for the next person. The core cleared for_person when it kept
    /// the draft.
    func anotherVersion() async {
        record = nil
        forPerson = nil
        base?.forPerson = nil
        phase = .editing
        await sync()
    }

    /// Rewrites the summary for someone who wasn't there. The draft is
    /// sent as-is; the result is dropped if it changed while the core
    /// worked.
    func recap() async {
        guard let draft = current() else { return }
        pending?.cancel()
        recapping = true
        defer { recapping = false }
        do {
            let answer: ShareRecap = try await core.request(
                "shared_draft_recap", CloudSyncRequest(request: SharedDraftBody(draft: draft)))
            guard !dirty, editable else { return }
            recapUndo = (summary, include.summary)
            summary = answer.paragraphs
            include.summary = true
            recapFailure = nil
        } catch {
            recapFailure = SharedFailure.words(error)
        }
    }

    /// Puts back the summary the last rewrite replaced, on or off as it was.
    func undoRecap() {
        guard let before = recapUndo else { return }
        recapUndo = nil
        summary = before.summary
        include.summary = before.included
    }

    /// Replaces every occurrence of the flagged text across the draft,
    /// then saves it through the normal edit path.
    func removeCheck(_ check: ShareCheck) {
        let needle = check.text
        guard !needle.isEmpty else { return }
        title = title.replacingOccurrences(of: needle, with: "[removed]")
        forPerson = forPerson?.replacingOccurrences(of: needle, with: "[removed]")
        summary = summary.map { $0.replacingOccurrences(of: needle, with: "[removed]") }
        decisions = decisions.map { $0.replacingOccurrences(of: needle, with: "[removed]") }
        actionItems = actionItems.map { item in
            var item = item
            item.text = item.text.replacingOccurrences(of: needle, with: "[removed]")
            item.owner = item.owner?.replacingOccurrences(of: needle, with: "[removed]")
            item.due = item.due?.replacingOccurrences(of: needle, with: "[removed]")
            return item
        }
        notes = notes.map { $0.replacingOccurrences(of: needle, with: "[removed]") }
        speakerNames = speakerNames.map { $0.replacingOccurrences(of: needle, with: "[removed]") }
        for turn in turns {
            turn.text = turn.text.replacingOccurrences(of: needle, with: "[removed]")
        }
        edited()
    }

    /// "Everyone" plus each action-item owner that still has an item,
    /// folded and deduplicated like the core compares them, plus the
    /// chosen person even when they no longer own one, so he can switch away.
    var forChoices: [ShareForChoice] {
        var seen: Set<String> = []
        var choices: [ShareForChoice] = [.everyone]
        for item in actionItems {
            guard let owner = item.owner else { continue }
            let folded = owner.split(separator: " ").joined(separator: " ")
            guard !folded.isEmpty, seen.insert(folded.lowercased()).inserted else { continue }
            choices.append(.person(folded))
        }
        if let forPerson, !seen.contains(forPerson.lowercased()) {
            choices.append(.person(forPerson))
        }
        return choices
    }

    /// The picker's view of `forPerson`.
    var forChoice: ShareForChoice {
        get { forPerson.map { .person($0) } ?? .everyone }
        set {
            switch newValue {
            case .everyone: forPerson = nil
            case let .person(name): forPerson = name
            }
        }
    }

    func stopSharing() async {
        guard let slug = record?.slug else { return }
        stopping = true
        defer { stopping = false }
        do {
            let record: SharedRecord = try await core.request(
                "shared_revoke", CloudSyncRequest(request: ["slug": slug]))
            shared.replace(record)
            self.record = record
            stopFailure = nil
        } catch {
            stopFailure = SharedFailure.words(error)
        }
    }

    private func save(_ draft: SharedDraft) async {
        do {
            let _: JSONValue = try await core.request(
                "shared_draft_save", CloudSyncRequest(request: SharedDraftBody(draft: draft)))
            saveFailure = nil
        } catch {
            saveFailure = "Edits are not saved: \(SharedFailure.words(error))"
        }
    }

    private func adopt(_ draft: SharedDraft) {
        adopting = true
        defer { adopting = false }
        base = draft
        preparedBy = draft.preparedBy.flatMap { $0.isEmpty ? nil : $0 }
        audioAvailable = draft.audioAvailable
        durationS = draft.content.durationS
        include = draft.include
        speakers = draft.speakers
        expiry = SharedExpiry(days: draft.expiresInDays)
        forPerson = draft.forPerson
        title = draft.content.title ?? ""
        summary = draft.content.summary
        decisions = draft.content.decisions
        actionItems = draft.content.actionItems
        notes = draft.content.notes
        speakerNames = draft.content.speakers
        turns = draft.content.transcript.enumerated().map { ShareTurn(id: $0.offset, turn: $0.element) }
        var order: [Int: Int] = [:]
        for turn in draft.content.transcript where order[turn.s] == nil {
            order[turn.s] = order.count + 1
        }
        speakerOrder = order
    }

    private func current() -> SharedDraft? {
        if var momentDraft {
            momentDraft.speakers = speakers
            momentDraft.expiresInDays = expiry.days
            return momentDraft
        }
        guard var draft = base else { return nil }
        draft.include = include
        draft.moment = nil
        draft.speakers = speakers
        draft.expiresInDays = expiry.days
        draft.forPerson = forPerson
        draft.content.title = title
        draft.content.summary = summary
        draft.content.decisions = decisions
        draft.content.actionItems = actionItems
        draft.content.notes = notes
        draft.content.speakers = speakerNames
        draft.content.transcript = turns.map { SharedTurn(s: $0.s, t: $0.t, text: $0.text) }
        return draft
    }
}

private struct SharedDraftBody: Encodable {
    let draft: SharedDraft
}

private struct SharedMomentPreviewBody: Encodable {
    let draft: SharedDraft
    let preview_owner: UUID
}

private struct SharedMomentPreviewRelease: Encodable {
    let release: UUID
}

private struct SharedFreshDraft: Encodable {
    let meeting_id: String
    let fresh = true
}

private struct SharedPublishBody: Encodable {
    let draft: SharedDraft
    let moment_digest: String?
}

/// The share sheet: what goes on the page and its text on the left, the
/// page itself on the right, and one Share press that sends it.
struct ShareSheet: View {
    let meetingId: String
    @Environment(AppModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    @State private var share: ShareSheetModel?

    var body: some View {
        VStack(spacing: 0) {
            header
            Hairline()
            if let share {
                HStack(spacing: 0) {
                    ShareSheetLeft(share: share)
                        .frame(width: 420)
                    Hairline(axis: .vertical)
                    SharePreviewPane(share: share)
                        .frame(maxWidth: .infinity, maxHeight: .infinity)
                }
            } else {
                Spacer()
            }
            Hairline()
            if let share {
                ShareSheetFooter(share: share) { dismiss() }
            }
        }
        .frame(minWidth: 860, idealWidth: 1120, minHeight: 560, idealHeight: 760)
        .background(Theme.page)
        .task {
            let share = ShareSheetModel(meetingId: meetingId, core: model.core, shared: model.shared)
            self.share = share
            if !model.shared.siteRead {
                await model.shared.readSite()
            }
            await share.load()
        }
        .onDisappear {
            guard let share else { return }
            let shared = model.shared
            Task {
                await share.close()
                await shared.refresh()
            }
        }
    }

    private var header: some View {
        HStack(alignment: .center, spacing: 12) {
            VStack(alignment: .leading, spacing: 4) {
                Text("Share this meeting")
                    .titleText()
                    .accessibilityAddTraits(.isHeader)
                if let title = share?.title, !title.isEmpty {
                    Text(title).metaText(Theme.inkSecondary).lineLimit(1)
                }
            }
            Spacer()
            Button { dismiss() } label: {
                Image(systemName: "xmark")
            }
            .buttonStyle(.icon)
            .keyboardShortcut(.cancelAction)
            .help("Close")
            .accessibilityLabel("Close")
        }
        .padding(.horizontal, 24)
        .padding(.vertical, 18)
    }
}

private struct ShareSheetLeft: View {
    let share: ShareSheetModel

    var body: some View {
        switch share.phase {
        case .loading:
            VStack(spacing: 10) {
                ProgressView().controlSize(.small)
                Text("Reading the meeting…").metaText()
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
        case let .unreadable(message):
            VStack(alignment: .leading, spacing: 12) {
                Text(message).bodyText(14, Theme.live).textSelection(.enabled)
                Button("Try again") { Task { await share.load() } }
                    .buttonStyle(.secondary)
            }
            .padding(24)
            .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
        case .published:
            SharePublishedPanel(share: share)
        case .editing, .publishing, .failed:
            ShareEditor(share: share)
                .disabled(!share.editable)
        }
    }
}

/// The left column: what goes on the page, then the text of each part that
/// does. The transcript's turns sit directly in the lazy stack, so only the
/// rows on screen exist.
private struct ShareEditor: View {
    @Bindable var share: ShareSheetModel
    @Environment(AppModel.self) private var model

    var body: some View {
        ScrollView {
            LazyVStack(alignment: .leading, spacing: 0) {
                if let preparedBy = share.preparedBy {
                    HStack(alignment: .firstTextBaseline, spacing: 8) {
                        Image(systemName: "info.circle")
                            .foregroundStyle(Theme.accent)
                            .accessibilityHidden(true)
                        Text("Prepared by \(preparedBy). Check it before sharing.")
                            .bodyText(13)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                    .padding(12)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(Theme.wash, in: RoundedRectangle(cornerRadius: Theme.radiusControl))
                    .padding(.bottom, 24)
                }
                if model.shared.siteRead, model.shared.site == nil {
                    PageSection("Where pages go") {
                        SharedSiteSetup()
                    }
                }
                Card {
                    ToggleRow(
                        title: "Share just this moment",
                        isOn: Binding(
                            get: { share.momentDraft != nil },
                            set: { enabled in
                                if enabled {
                                    Task { await share.loadMoment() }
                                } else {
                                    share.exitMoment()
                                }
                            }))
                }
                .padding(.bottom, 24)
                if let failure = share.momentFailure {
                    Text(failure).metaText(Theme.live).padding(.bottom, 16)
                }
                if let moment = share.momentDraft {
                    momentOptions(moment)
                } else {
                    PageSection("On the page") {
                        ShareParts(share: share)
                    }
                    if !share.checks.isEmpty {
                        PageSection("Check before sharing") {
                            ShareChecks(share: share)
                        }
                    }
                }
                PageSection("Link") {
                    Card {
                        ChoiceRow(
                            title: "Expires",
                            choices: SharedExpiry.allCases,
                            label: \.label,
                            selection: $share.expiry)
                        if share.momentDraft == nil, share.forChoices.count > 1 {
                            ChoiceRow(
                                title: "For",
                                detail: share.forPerson.map { "Keeps only \($0)'s action items on the page." },
                                choices: share.forChoices,
                                label: \.label,
                                selection: $share.forChoice)
                        }
                    }
                }
                if let moment = share.momentDraft, let bounds = moment.moment {
                    momentTurns(moment, bounds: bounds)
                } else {
                    if share.include.title {
                        ShareEditorBlock("Title") {
                            ShareField(prompt: "Meeting title", text: $share.title)
                        }
                    }
                    if share.include.summary, !share.summary.isEmpty {
                        ShareEditorBlock("Summary") {
                            ShareParagraphs(prompt: "Empty paragraph", paragraphs: $share.summary)
                        }
                    }
                    ShareRecapBlock(share: share)
                    if share.include.actionItems, !share.actionItems.isEmpty {
                        ShareEditorBlock("Action items") {
                            ShareActionItems(items: $share.actionItems)
                        }
                    }
                    if share.include.decisions, !share.decisions.isEmpty {
                        ShareEditorBlock("Decisions") {
                            ShareParagraphs(prompt: "Empty decision", paragraphs: $share.decisions)
                        }
                    }
                    if share.include.notes, !share.notes.isEmpty {
                        ShareEditorBlock("My notes") {
                            ShareParagraphs(prompt: "Empty note", paragraphs: $share.notes)
                        }
                    }
                    if share.include.transcript, !share.turns.isEmpty {
                        if share.speakers == .names, !share.speakerNames.isEmpty {
                            ShareEditorBlock("Speakers") {
                                ShareParagraphs(prompt: "Unnamed speaker", paragraphs: $share.speakerNames)
                            }
                        }
                        Text("Transcript")
                            .sectionLabel()
                            .accessibilityAddTraits(.isHeader)
                            .padding(.bottom, 10)
                        ShareTranscriptRows(share: share)
                    }
                }
            }
            .padding(24)
            .disabled(share.momentLoading)
        }
    }

    private func momentOptions(_ draft: SharedDraft) -> some View {
        PageSection("On the page") {
            Card {
                ChoiceRow(
                    title: "Speakers",
                    choices: SharedSpeakers.allCases,
                    label: \.label,
                    selection: $share.speakers)
                ToggleRow(
                    title: "Include audio clip",
                    detail: draft.audioAvailable
                        ? "Includes everything audible in the selected time."
                        : "The recording is not on this Mac",
                    isOn: $share.momentAudio)
                    .disabled(!draft.audioAvailable)
            }
        }
    }

    @ViewBuilder
    private func momentTurns(_ draft: SharedDraft, bounds: SharedMoment) -> some View {
        Text(bounds.first == bounds.last
            ? "Turn \(bounds.first + 1) selected"
            : "Turns \(bounds.first + 1)–\(bounds.last + 1) selected")
            .sectionLabel()
            .accessibilityAddTraits(.isHeader)
            .padding(.bottom, 10)
        if !share.checks.isEmpty {
            PageSection("Check before sharing") {
                ForEach(share.checks.indices, id: \.self) { index in
                    Text(share.checks[index].words).metaText(Theme.inkSecondary)
                }
            }
        }
        ForEach(draft.content.transcript.indices, id: \.self) { index in
            let turn = draft.content.transcript[index]
            let selected = (bounds.first...bounds.last).contains(index)
            VStack(alignment: .leading, spacing: 5) {
                HStack(spacing: 6) {
                    Text("Turn \(index + 1), \(turn.t.clock)").metaText(Theme.inkSecondary)
                    Spacer()
                    Button(index == bounds.first ? "Start" : "Start here") {
                        share.chooseMomentTurn(index, asStart: true)
                    }
                    .buttonStyle(.compact)
                    .disabled(index == bounds.first)
                    .accessibilityLabel("Start at turn \(index + 1)")
                    Button(index == bounds.last ? "End" : "End here") {
                        share.chooseMomentTurn(index, asStart: false)
                    }
                    .buttonStyle(.compact)
                    .disabled(index == bounds.last)
                    .accessibilityLabel("End at turn \(index + 1)")
                }
                if draft.content.speakers.indices.contains(turn.s) {
                    Text(draft.content.speakers[turn.s]).metaText(Theme.inkSecondary)
                }
                Text(turn.text).bodyText(13).fixedSize(horizontal: false, vertical: true)
            }
            .padding(8)
            .background(selected ? Theme.wash : Color.clear, in: RoundedRectangle(cornerRadius: Theme.radiusControl))
        }
    }
}

/// The switches for each part of the page, with what each part holds.
private struct ShareParts: View {
    @Bindable var share: ShareSheetModel

    var body: some View {
        Card {
            ToggleRow(title: "Title and date", isOn: $share.include.title)
            ToggleRow(title: "Summary", detail: count(share.summary.count, "paragraph"), isOn: $share.include.summary)
            ToggleRow(
                title: "Action items and owners", detail: count(share.actionItems.count, "item"),
                isOn: $share.include.actionItems)
            ToggleRow(title: "Decisions", detail: count(share.decisions.count, "decision"), isOn: $share.include.decisions)
            ToggleRow(title: "My notes", detail: count(share.notes.count, "paragraph"), isOn: $share.include.notes)
            ToggleRow(title: "Transcript", detail: count(share.turns.count, "turn"), isOn: $share.include.transcript)
            if share.include.transcript {
                ChoiceRow(
                    title: "Speakers",
                    detail: "Names written in the summary, notes and action item owners stay as they are.",
                    choices: SharedSpeakers.allCases,
                    label: \.label,
                    selection: $share.speakers)
            }
            ToggleRow(title: "Audio", detail: audioDetail, isOn: $share.include.audio)
                .disabled(!share.audioAvailable)
        }
    }

    private var audioDetail: String {
        guard share.audioAvailable else { return "The recording is not on this Mac" }
        guard let duration = share.durationS else { return "The meeting's recording" }
        return "\(((duration / 60).rounded() * 60).spoken) recording"
    }

    private func count(_ number: Int, _ noun: String) -> String {
        switch number {
        case 0: "None in this meeting"
        case 1: "1 \(noun)"
        default: "\(number.formatted()) \(noun)s"
        }
    }
}

private struct ShareEditorBlock<Content: View>: View {
    let label: String
    let content: Content

    init(_ label: String, @ViewBuilder content: () -> Content) {
        self.label = label
        self.content = content()
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Text(label).sectionLabel().accessibilityAddTraits(.isHeader)
            content
        }
        .padding(.bottom, 24)
    }
}

/// A text box that grows with what it holds.
private struct ShareField: View {
    let prompt: String
    @Binding var text: String
    @FocusState private var focused: Bool

    var body: some View {
        TextField(prompt, text: $text, prompt: Text(prompt).foregroundStyle(Theme.inkTertiary), axis: .vertical)
            .textFieldStyle(.plain)
            .font(TypeScale.body(13))
            .foregroundStyle(Theme.ink)
            .focused($focused)
            .padding(.horizontal, 10)
            .padding(.vertical, 6)
            .background(Theme.surface, in: RoundedRectangle(cornerRadius: Theme.radiusControl))
            .overlay(
                RoundedRectangle(cornerRadius: Theme.radiusControl)
                    .strokeBorder(focused ? Theme.accent : Theme.border, lineWidth: 1))
    }
}

private struct ShareParagraphs: View {
    let prompt: String
    @Binding var paragraphs: [String]

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            ForEach(paragraphs.indices, id: \.self) { index in
                ShareField(prompt: prompt, text: $paragraphs[index])
            }
        }
    }
}

private struct ShareActionItems: View {
    @Binding var items: [SharedActionItem]

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            ForEach(items.indices, id: \.self) { index in
                VStack(alignment: .leading, spacing: 4) {
                    ShareField(prompt: "Empty action item", text: $items[index].text)
                    HStack(spacing: 8) {
                        Text("Owner").metaText()
                        ShareField(prompt: "No owner", text: owner(index))
                    }
                }
            }
        }
    }

    private func owner(_ index: Int) -> Binding<String> {
        Binding(
            get: { items[index].owner ?? "" },
            set: { items[index].owner = $0.isEmpty ? nil : $0 })
    }
}

/// The preview check's flags: each is the exact text found on the page,
/// with a Remove that blanks it everywhere before saving.
private struct ShareChecks: View {
    let share: ShareSheetModel

    var body: some View {
        Card {
            ForEach(Array(share.checks.enumerated()), id: \.offset) { _, check in
                CardRow {
                    Text(check.words)
                        .bodyText(13)
                        .fixedSize(horizontal: false, vertical: true)
                } trailing: {
                    Button("Remove") { share.removeCheck(check) }
                        .buttonStyle(.quiet)
                }
            }
        }
    }
}

/// Rewrites the summary for someone who wasn't there, keeping one Undo.
private struct ShareRecapBlock: View {
    let share: ShareSheetModel

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 8) {
                if share.recapping {
                    ProgressView().controlSize(.small)
                }
                Button(share.recapping ? "Rewriting…" : "Rewrite for someone who wasn't there") {
                    Task { await share.recap() }
                }
                .buttonStyle(.secondary)
                .disabled(share.recapping)
                if share.recapUndo != nil {
                    Button("Undo") { share.undoRecap() }
                        .buttonStyle(.quiet)
                }
            }
            if let failure = share.recapFailure {
                Text(failure).metaText(Theme.live).textSelection(.enabled)
            }
        }
        .padding(.bottom, 24)
    }
}

private struct ShareTranscriptRows: View {
    let share: ShareSheetModel

    var body: some View {
        ForEach(share.turns) { turn in
            ShareTurnRow(share: share, turn: turn)
        }
    }
}

private struct ShareTurnRow: View {
    let share: ShareSheetModel
    let turn: ShareTurn

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: 10) {
            Text(turn.t.clock)
                .font(TypeScale.mono(11))
                .foregroundStyle(Theme.inkTertiary)
                .frame(width: 44, alignment: .leading)
            VStack(alignment: .leading, spacing: 4) {
                Text(share.speakerLabel(turn.s)).metaText(Theme.inkSecondary)
                ShareField(prompt: "Nothing said", text: text)
            }
        }
        .padding(.bottom, 10)
    }

    private var text: Binding<String> {
        Binding(
            get: { turn.text },
            set: { value in
                turn.text = value
                share.edited()
            })
    }
}

/// After Share: the link and what can be done with it.
private struct SharePublishedPanel: View {
    let share: ShareSheetModel
    @State private var copied = false
    @State private var confirming = false
    @State private var qr = false
    @State private var copyingSummary = false

    var body: some View {
        VStack(alignment: .leading, spacing: 16) {
            if let record = share.record {
                let phase = record.phase
                VStack(alignment: .leading, spacing: 6) {
                    Text(headline(phase)).headlineText()
                    Text(explanation(record, phase))
                        .bodyText(14, Theme.inkSecondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
                if let url = record.url, phase.stoppable {
                    HStack(spacing: 8) {
                        Text(url)
                            .font(TypeScale.mono(12))
                            .foregroundStyle(Theme.ink)
                            .lineLimit(1)
                            .truncationMode(.middle)
                            .textSelection(.enabled)
                        Spacer(minLength: 8)
                    }
                    .padding(.horizontal, 14)
                    .frame(height: 38)
                    .background(Theme.inset, in: RoundedRectangle(cornerRadius: Theme.radiusControl))
                    HStack(spacing: 8) {
                        Button(copied ? "Link copied" : "Copy link") {
                            CloudSyncClipboard.copy(url)
                            copied = true
                        }
                        .buttonStyle(.secondary)
                        Button("Copy with summary") {
                            if let blurb = record.blurb, !blurb.isEmpty {
                                copyingSummary = true
                            } else {
                                CloudSyncClipboard.copy(url)
                            }
                        }
                        .buttonStyle(.secondary)
                        Button { qr = true } label: {
                            Image(systemName: "qrcode")
                        }
                        .buttonStyle(.icon)
                        .help("Show QR code")
                        .accessibilityLabel("Show QR code")
                        .popover(isPresented: $qr) {
                            ShareQRView(url: url)
                        }
                    }
                    HStack(spacing: 8) {
                        if let link = URL(string: url) {
                            Button("Open in browser") { NSWorkspace.shared.open(link) }
                                .buttonStyle(.secondary)
                        }
                        Spacer()
                        Button(share.stopping ? "Stopping…" : "Stop sharing") { confirming = true }
                            .buttonStyle(QuietButton(color: Theme.live))
                            .disabled(share.stopping)
                    }
                }
                if let failure = share.stopFailure {
                    Text(failure).metaText(Theme.live).textSelection(.enabled)
                }
            }
        }
        .padding(24)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
        .alert("Stop sharing this page?", isPresented: $confirming) {
            Button("Cancel", role: .cancel) {}
            Button("Stop sharing", role: .destructive) {
                Task { await share.stopSharing() }
            }
        } message: {
            Text("The page goes offline within about a minute. People who already opened it may have kept a copy.")
        }
        .alert("Copy the link with its first line?", isPresented: $copyingSummary) {
            Button("Cancel", role: .cancel) {}
            Button("Copy") {
                if let record = share.record, let url = record.url {
                    CloudSyncClipboard.copy("\(record.blurb ?? "")\n\(url)")
                }
            }
        } message: {
            Text("\"\(share.record?.blurb ?? "")\" and the link go into the chat. This line stays in the chat even after the page is taken down.")
        }
    }

    private func headline(_ phase: SharedState) -> String {
        switch phase {
        case .live: "The page is live"
        case .goingLive: "The page is on its way"
        case .removing: "Taking the page down"
        case .removed: "The page is offline"
        case .expired: "The link has expired"
        case .failed, .other: "The page did not go live"
        }
    }

    private func explanation(_ record: SharedRecord, _ phase: SharedState) -> String {
        switch phase {
        case .live:
            if let expiry = record.expiry {
                return "Anyone with the link can read it until \(expiry.short). Stop sharing takes it down sooner."
            }
            return "Anyone with the link can read it until you stop sharing."
        case .goingLive:
            return "GitHub is still putting it online. That usually takes under a minute, sometimes a few. The Shared list says when it is live."
        case .removing:
            return "It goes offline within about a minute."
        case .removed:
            return "The link no longer opens anything."
        case .expired:
            return "The link no longer opens anything."
        case .failed, .other:
            return record.error ?? "Nothing was shared."
        }
    }
}

private struct SharePreviewPane: View {
    let share: ShareSheetModel

    var body: some View {
        ZStack {
            Theme.inset
            if let frame = share.frame {
                SharePreviewWeb(frame: frame)
            } else if let failure = share.previewFailure {
                failed(failure)
            } else {
                ProgressView().controlSize(.small)
            }
        }
        .overlay(alignment: .bottom) {
            if share.frame != nil, let failure = share.previewFailure {
                failed(failure)
                    .padding(12)
                    .frame(maxWidth: .infinity)
                    .background(Theme.surface)
            }
        }
    }

    private func failed(_ message: String) -> some View {
        HStack(spacing: 12) {
            Text("The preview could not be drawn. \(message)")
                .metaText(Theme.live)
                .fixedSize(horizontal: false, vertical: true)
            if let moment = share.momentDraft {
                Button("Reload transcript") { Task { await share.loadMoment(keeping: moment) } }
                    .buttonStyle(.compact)
            } else {
                Button("Try again") { Task { await share.sync() } }
                    .buttonStyle(.compact)
            }
        }
        .padding(16)
    }
}

private struct ShareSheetFooter: View {
    let share: ShareSheetModel
    let close: () -> Void
    @Environment(AppModel.self) private var model

    private var siteMissing: Bool { model.shared.siteRead && model.shared.site == nil }

    var body: some View {
        HStack(spacing: 12) {
            status
            Spacer(minLength: 12)
            switch share.phase {
            case .published:
                if share.record?.forPerson != nil {
                    Button("Make a version for someone else") { Task { await share.anotherVersion() } }
                        .buttonStyle(.secondary)
                }
                Button("Done", action: close)
                    .buttonStyle(.primary)
                    .keyboardShortcut(.defaultAction)
            case .failed:
                Button("Try again") { Task { await share.publish() } }
                    .buttonStyle(.primary)
                    .disabled(siteMissing || !share.canPublish)
            default:
                Button(share.phase == .publishing ? "Sharing…" : (share.momentDraft == nil ? "Share" : "Share moment")) {
                    Task { await share.publish() }
                }
                .buttonStyle(.primary)
                .disabled(siteMissing || !share.canPublish)
            }
        }
        .padding(.horizontal, 24)
        .padding(.vertical, 16)
    }

    @ViewBuilder
    private var status: some View {
        switch share.phase {
        case .publishing:
            HStack(spacing: 8) {
                ProgressView().controlSize(.small)
                Text("Putting the page online. This usually takes under a minute.").metaText(Theme.inkSecondary)
            }
        case let .failed(message):
            Text(message)
                .metaText(Theme.live)
                .lineLimit(3)
                .textSelection(.enabled)
        case .published:
            EmptyView()
        default:
            if siteMissing {
                Text("Add where pages go before sharing. Nothing leaves this Mac until you press Share.")
                    .metaText(Theme.inkSecondary)
            } else if let failure = share.saveFailure {
                Text(failure).metaText(Theme.live).lineLimit(2)
            } else {
                Text("Nothing leaves this Mac until you press Share.").metaText(Theme.inkSecondary)
            }
        }
    }
}

/// The preview: the core's page file, redrawn in place with each new page
/// so the reader's scroll stays put. A change to the audio reloads it,
/// since the file names the recording only when it is written.
private struct SharePreviewWeb: NSViewRepresentable {
    let frame: SharePreviewFrame

    func makeCoordinator() -> Coordinator { Coordinator() }

    func makeNSView(context: Context) -> WKWebView {
        let view = WKWebView(frame: .zero, configuration: WKWebViewConfiguration())
        view.navigationDelegate = context.coordinator
        view.allowsBackForwardNavigationGestures = false
        return view
    }

    func updateNSView(_ view: WKWebView, context: Context) {
        context.coordinator.show(frame, in: view)
    }

    static func dismantleNSView(_ view: WKWebView, coordinator: Coordinator) {
        view.stopLoading()
        view.navigationDelegate = nil
    }

    /// Loads the page file once and redraws it after; nothing else may
    /// load, since the page's own links point at the site.
    @MainActor
    final class Coordinator: NSObject, WKNavigationDelegate {
        private var document: String?
        private var file: URL?
        private var shown = -1
        private var loading = false
        private var waiting: SharePreviewFrame?

        func show(_ frame: SharePreviewFrame, in view: WKWebView) {
            guard frame.generation != shown else { return }
            shown = frame.generation
            let document = frame.html.path + "\n" + (frame.audio ?? "")
            if document != self.document {
                self.document = document
                file = frame.html
                loading = true
                waiting = nil
                view.loadFileURL(frame.html, allowingReadAccessTo: frame.html.deletingLastPathComponent())
            } else if loading {
                waiting = frame
            } else {
                render(frame, in: view)
            }
        }

        func webView(_ webView: WKWebView, didFinish navigation: WKNavigation!) {
            loading = false
            if let waiting {
                self.waiting = nil
                render(waiting, in: webView)
            }
        }

        func webView(_ webView: WKWebView, didFail navigation: WKNavigation!, withError error: Error) {
            loading = false
        }

        func webView(
            _ webView: WKWebView, decidePolicyFor navigationAction: WKNavigationAction
        ) async -> WKNavigationActionPolicy {
            guard navigationAction.navigationType != .linkActivated,
                let url = navigationAction.request.url, url.isFileURL, url.path == file?.path
            else { return .cancel }
            return .allow
        }

        private func render(_ frame: SharePreviewFrame, in view: WKWebView) {
            guard let page = try? JSONSerialization.jsonObject(with: frame.page) else { return }
            view.callAsyncJavaScript(
                "window.sonaRender(page)", arguments: ["page": page], in: nil, in: .page, completionHandler: nil)
        }
    }
}
