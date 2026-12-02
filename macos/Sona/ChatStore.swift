import AppKit
import Foundation
import Observation

/// The chat's state, which is the core's state read back.
///
/// The panel keeps one conversation, one live turn and at most one settings
/// proposal, and it is the only thing that may change them. So every command
/// here answers with the status it produced and that status is held whole:
/// nothing is patched locally, nothing is optimistic, and a status event only
/// ever means "read it again".
@MainActor
@Observable
final class ChatStore {
    private(set) var status: AgentPanelStatus?
    /// The titles the history menu lists, newest first, as the core orders them.
    private(set) var history: [AgentChatConversationSummary] = []
    private(set) var settings: ChatSettings?
    private(set) var modelCatalog: AgentModelCatalog?
    private(set) var loadingModels = false
    private(set) var savingModel = false
    private(set) var modelError: String?
    /// What the reader is typing. Held here so that opening another
    /// conversation can drop it.
    var draft = ""
    let planner: PlannerAgentStore
    private(set) var isPlanning = false
    private(set) var folderScope: MeetingFolder?
    /// Which brain the next turn goes to.
    var workspace: AgentPanelWorkspace = .sonaChat {
        didSet {
            if workspace != oldValue {
                stopVoice()
                cancelScreenshotSelection()
                screenshot = nil
                submittedScreenshot = nil
            }
        }
    }
    private(set) var voice: ChatVoiceSession?
    private(set) var screenshot: ChatScreenshotDraft?
    var canAttachScreenshot: Bool {
        !composerDisabled && !running && !voiceActive && !stoppingVoice && workspace == .sonaChat
    }
    private(set) var stoppingVoice = false
    var voiceActive: Bool { voice != nil }
    var canStartVoice: Bool {
        !isPlanning && !stoppingVoice && !busy && !running && !savingModel && screenshot == nil
            && phase == .ready && workspace == .sonaChat
    }
    /// A send, stop, apply, undo or history read is in flight. A count, not
    /// a flag: a stop overlaps the send it stops, and the first to finish
    /// must not open the composer under the other.
    var busy: Bool { inFlight > 0 }
    /// A question is on its way: the pack is being built or the turn is
    /// being sent. Stop is offered for this as it is for a running turn.
    private(set) var sending = false
    /// A stop is on its way. One is enough.
    private(set) var stopping = false
    private(set) var error: String?
    /// The pack the current Ask turn carried quoted at least one row, so the
    /// work line can say the corpus was read.
    private(set) var searchedCorpus = false
    /// The answer that arrived while the chat was on screen, which is the
    /// one row that types itself out.
    private(set) var landing: ChatLanding?

    @ObservationIgnored private let core: Core
    /// Which read is the newest. An event storm can start several, and only
    /// the last one's answer describes the present.
    @ObservationIgnored private var reads = 0
    private var inFlight = 0
    /// The send in flight, so a stop pressed while the pack is still being
    /// built can end it here, before there is a turn to cancel.
    @ObservationIgnored private var sendTask: Task<Bool, Never>?
    @ObservationIgnored private var voiceStartTask: Task<Void, Never>?
    @ObservationIgnored private var voiceStopTask: Task<Bool, Never>?
    @ObservationIgnored private var closingVoiceId: String?
    @ObservationIgnored private var screenshotPicker: ChatScreenshotPicker?
    @ObservationIgnored private var screenshotTask: Task<Void, Never>?
    @ObservationIgnored private var submittedScreenshot: (turnId: String, image: ChatScreenshotDraft)?

    init(core: Core) {
        self.core = core
        planner = PlannerAgentStore(core: core)
        for name in [
            CoreEvent.agentPanelStatusChanged,
            CoreEvent.agentPanelTurnChanged,
            CoreEvent.agentPanelProposalChanged,
        ] {
            core.observe(name) { [weak self] _ in
                guard let self, !self.isPlanning else { return }
                Task { await self.read() }
            }
        }
        core.observeSettings(ChatSettings.self) { [weak self] _ in
            self?.readSettings()
        }
        core.observe(CoreEvent.chatVoice) { [weak self] line in
            guard let self, self.voice != nil else { return }
            do { self.receiveVoice(try Core.payload(line)) }
            catch { self.stopVoice(); self.report(error) }
        }
    }

    func start() async {
        guard !isPlanning, !Task.isCancelled else { return }
        readSettings()
        guard !isPlanning, !Task.isCancelled else { return }
        await read()
        guard !isPlanning, !Task.isCancelled else { return }
        await loadHistory()
        guard !isPlanning, !Task.isCancelled else { return }
        await loadModels()
    }

    func openPlanner(goal: String? = nil) {
        isPlanning = true
        stopVoice()
        cancelScreenshotSelection()
        planner.activate(goal: goal)
    }

    func openAsk(draft seed: String? = nil) {
        stopVoice()
        leavePlanner(workspace: .sonaChat)
        if let seed { draft = seed }
    }

    func leavePlanner(workspace: AgentPanelWorkspace) {
        planner.deactivate()
        isPlanning = false
        self.workspace = workspace
    }

    // MARK: - What the views read

    var phase: ChatPhase { ChatPhase(status) }
    var conversation: [AgentChatTurn] { status?.conversation ?? [] }
    var turn: AgentPanelTurnStatus? { status?.turn }
    var proposal: AgentPanelProposal? { status?.proposal }
    var conversationId: String? { status?.conversationId }
    /// The chat on screen is not on disk. Said once, in the foot, for as long
    /// as it stays true.
    var unsaved: Bool { status?.unsaved ?? false }
    var rows: [ChatRow] { ChatRow.rows(conversation) }

    /// A turn that has not reached a terminal state. Stop is offered for
    /// exactly this, and the composer is closed for exactly this.
    var running: Bool { turn?.isRunning ?? false }

    /// The field and the send button are shut while a command is in flight,
    /// before the first status has arrived, and while the agent is off.
    var composerDisabled: Bool { isPlanning || busy || savingModel || phase == .loading || phase == .disabled }

    var canSend: Bool {
        !composerDisabled && !draft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }

    /// An empty Ask chat with nothing on its way offers three questions to
    /// press. They go the moment the field has words in it, an image to
    /// share, or a voice conversation, because each of those is already the
    /// next question, and they wait while the corpus is closed to the agent,
    /// since every one of them is about the corpus.
    var offersSuggestions: Bool {
        workspace == .sonaChat && phase == .ready && !consentNeeded && conversation.isEmpty
            && turn == nil && proposal == nil && draft.isEmpty && screenshot == nil && !voiceActive
            && !composerDisabled && !sending && folderScope == nil
    }

    /// Where the turn's activity belongs in the scrollback: above the answer
    /// it produced, or at the end while there is no answer yet. `-1` when the
    /// turn has nothing to say about its work.
    var workRowIndex: Int {
        guard let turn else { return -1 }
        let hasWork = turn.isRunning
            || turn.completedAtUtcMs != nil
            || turn.failure != nil
            || searchedCorpus
        guard hasWork else { return -1 }
        let last = conversation.count - 1
        return last >= 0 && conversation[last].role == .assistant ? last : conversation.count
    }

    /// The row a settings answer is already showing, so the card replaces it
    /// instead of repeating it. `-1` when the card stands on its own.
    var proposalRowIndex: Int {
        guard let proposal else { return -1 }
        let last = conversation.count - 1
        guard last >= 0,
              conversation[last].role == .assistant,
              conversation[last].message == proposal.summary
        else { return -1 }
        return last
    }

    /// The question a live failure belongs to, which is the one a retry would
    /// ask again. Nil when the failure is not about the last thing said.
    var retryMessage: String? {
        guard turn?.failure != nil, let last = conversation.last, last.role == .user else {
            return nil
        }
        return last.message
    }

    /// Corpus evidence leaves this Mac only for an Ask turn, only when the
    /// panel is paired, and only under the switch that governs every other
    /// remote read of a recording.
    var packs: Bool {
        workspace == .sonaChat && isPaired && allowsRemoteIntelligence
    }

    /// The same three conditions with the switch off: the one case where the
    /// chat can ask for consent instead of answering badly.
    var consentNeeded: Bool {
        workspace == .sonaChat && isPaired && !allowsRemoteIntelligence
    }

    private var isPaired: Bool { settings?.isPaired ?? false }
    private var allowsRemoteIntelligence: Bool { settings?.allowsRemoteIntelligence ?? false }

    // MARK: - Reading

    /// Tries the relay again and re-reads the panel. The notice's Retry is
    /// this: the core publishes what the attempt found, so a relay that came
    /// back reads as ready and one still away keeps the notice. The receipt
    /// is the pairing screen's; here the status is the answer.
    func reread() {
        Task {
            inFlight += 1
            defer { inFlight -= 1 }
            _ = try? await core.request("agent_panel_test_connection") as AgentPairingReceipt
            await read()
        }
    }

    private struct TranscriptCursor: Encodable {
        let generation: String?
        let retained: Int
    }

    private func read() async {
        reads += 1
        let read = reads
        do {
            let cursor = TranscriptCursor(generation: status?.transcriptGeneration, retained: status?.stableTurns ?? 0)
            var next: AgentPanelStatus = try await core.request("agent_panel_status", cursor)
            guard read == reads else { return }
            if let retained = next.retainedTurns, retained > 0 {
                guard let held = status, held.transcriptGeneration == next.transcriptGeneration,
                      retained == cursor.retained, retained <= held.conversation.count else {
                    throw CocoaError(.coderReadCorrupt)
                }
                if retained == held.conversation.count && next.conversation.isEmpty {
                    next.conversation = held.conversation
                } else {
                    next.conversation = held.conversation.prefix(retained) + next.conversation
                }
            }
            hold(next)
            error = nil
        } catch {
            guard read == reads else { return }
            /* A failed read keeps the last status: a stale conversation is
             * worth more than an empty window, and the line below says the
             * screen is not current. */
            report(error)
        }
    }

    func loadHistory() async {
        do {
            history = try await core.request("agent_chat_history_list")
            error = nil
        } catch {
            report(error)
        }
    }

    private func readSettings() {
        do {
            let pairing = modelPairing
            settings = try core.settings()
            if pairing != modelPairing {
                modelCatalog = nil
                modelError = nil
            }
        } catch {
            report(error)
        }
    }

    // MARK: - Model selection

    var modelSelection: AgentModelSelection? { settings?.agentPanelModelSelection }
    var effectiveModelSelection: AgentModelSelection? {
        modelSelection ?? modelCatalog?.defaultSelection
    }
    var selectedModel: AgentModel? {
        modelCatalog?.models.first { $0.id == effectiveModelSelection?.model }
    }
    var modelPickerDisabled: Bool { busy || running || sending || savingModel }

    private var modelPairing: [String] {
        [settings?.relayUrl ?? "", settings?.relayKeyId ?? "", settings?.relayPublicKey ?? ""]
    }

    func loadModels(force: Bool = false) async {
        guard !loadingModels, force || modelCatalog == nil else { return }
        guard isPaired else {
            modelError = "Connect your server in Settings to choose a model."
            return
        }
        let pairing = modelPairing
        loadingModels = true
        defer { loadingModels = false }
        do {
            let catalog: AgentModelCatalog = try await core.request("agent_panel_models")
            guard pairing == modelPairing else { return }
            modelCatalog = catalog
            modelError = nil
        } catch {
            guard pairing == modelPairing else { return }
            modelError = "Couldn't load your models. Try refreshing."
        }
    }

    func selectModel(_ selection: AgentModelSelection?) {
        guard !modelPickerDisabled else { return }
        savingModel = true
        modelError = nil
        Task {
            defer { savingModel = false }
            do {
                try await core.request("agent_panel_select_model", ["selection": selection])
            } catch {
                modelError = "Couldn't save that model choice. Try again."
            }
        }
    }

    func selectModel(_ model: AgentModel) {
        let previous = effectiveModelSelection?.thinkingEffort
        let effort = previous.flatMap { model.thinking.contains($0) ? $0 : nil }
            ?? model.thinking.first
        selectModel(AgentModelSelection(model: model.id, thinkingEffort: effort))
    }

    func selectEffort(_ effort: String) {
        guard let model = selectedModel, model.thinking.contains(effort) else { return }
        selectModel(AgentModelSelection(model: model.id, thinkingEffort: effort))
    }

    // MARK: - Asking

    /// The most a question may be, as the core measures it. Named here so
    /// the composer can say so before the turn goes anywhere.
    static let maxMessageBytes = 8 * 1024

    /// Sends what is in the field.
    func send() {
        ask(draft)
    }

    /// Asks `text`: what is in the field, or a suggestion pressed while the
    /// field is empty. The field is cleared only if it still holds what was
    /// asked, so a suggestion leaves the field as it was.
    func ask(_ text: String) {
        let message = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !message.isEmpty, !composerDisabled, !running else { return }
        guard message.utf8.count <= Self.maxMessageBytes else {
            error = "That question is too long. Keep it under 8,000 characters."
            return
        }
        let image = screenshot
        sendTask = Task {
            let sent = await submit(message, screenshot: image)
            if sent {
                if draft == text { draft = "" }
                if screenshot?.id == image?.id { screenshot = nil }
            }
            return sent
        }
    }

    /// Asks the same question again after a failure. The field is untouched:
    /// the question is the row above, not what the reader was typing next.
    func retry(_ message: String) {
        guard !composerDisabled, !running else { return }
        let image = submittedScreenshot.flatMap { $0.turnId == turn?.turnId ? $0.image : nil }
        sendTask = Task { await submit(message, screenshot: image) }
    }

    private func submit(
        _ message: String, turnId: String = UUID().uuidString, screenshot: ChatScreenshotDraft? = nil
    ) async -> Bool {
        submittedScreenshot = screenshot.map { (turnId, $0) }
        /* The panel assembles no packs, by design: whoever asks decides what
         * evidence the question carries. Ask turns get the reader's own rows
         * quoted with `sona://` links; Configure turns get none, because a
         * settings change is not a question about a meeting. */
        let allowed = packs
        let folderId = workspace == .sonaChat ? folderScope?.folderId : nil
        searchedCorpus = false
        sending = true
        defer {
            sending = false
            sendPendingVoice()
        }
        /* Building the pack and sending the turn are one act, so they share
         * one closed composer: a second Return while the pack is still being
         * assembled would ask the same question twice. A stop pressed while
         * the pack is being built ends the act here, and the field keeps
         * the question. */
        let sent = await run {
            let pack = allowed ? await self.buildPack(message, folderId: folderId) : nil
            try Task.checkCancellation()
            return try await self.core.request(
                "agent_panel_send_turn",
                Envelope(
                    request: SendTurnRequest(
                        turnId: turnId,
                        message: message,
                        locale: self.settings?.language ?? "en",
                        workspace: self.workspace.rawValue,
                        contextPack: pack,
                        toolsAllowed: allowed,
                        folderId: folderId,
                        screenshot: screenshot?.png)))
        }
        if sent {
            // A first question gives the conversation its title.
            await loadHistory()
        }
        return sent
    }

    /// The evidence this question carries, and whether it quoted anything.
    private func buildPack(_ message: String, folderId: MeetingFolderId?) async -> String? {
        do {
            let built: ChatContextPack = try await core.request(
                "sona_query_pack", [
                    "question": JSONValue.string(message),
                    "folderId": folderId.map { JSONValue.string($0) } ?? .null,
                ])
            searchedCorpus = !built.sources.isEmpty
            return built.pack
        } catch {
            /* A pack that could not be built is a poorer answer, not a
             * refusal: the turn still goes, with the tools the relay can call
             * for itself. */
            return nil
        }
    }

    /// Stops the live turn, or the send that has not become one yet. What
    /// it had already done stays on screen, because it happened.
    ///
    /// Not held off by a send in flight: the send is the thing being
    /// stopped, and a relay that is rate limiting the submission would
    /// otherwise keep this button dead for the whole of its wait.
    func stop() {
        endVoice()
        stopTurn()
    }

    private func stopTurn() {
        sendTask?.cancel()
        guard !stopping else { return }
        guard let turnId = turn?.turnId, running else { return }
        stopping = true
        Task {
            defer { stopping = false; sendPendingVoice() }
            _ = await run {
                try await self.core.request(
                    "agent_panel_cancel_turn", Envelope(request: TurnRequest(turnId: turnId)))
            }
        }
    }
    // MARK: - Explicit image sharing

    func chooseScreenshot(window: Bool) {
        guard canAttachScreenshot else { return }
        let picker = ChatScreenshotPicker()
        screenshotPicker = picker
        // The picker outlives the state it was opened in. An image belongs to
        // the conversation and the brain that asked for it, and to nothing
        // else: what comes back after either changed is dropped.
        let asking = status?.conversationId
        let askedOf = workspace
        inFlight += 1
        error = nil
        screenshotTask = Task {
            defer { inFlight -= 1; screenshotTask = nil; screenshotPicker = nil }
            do {
                try Task.checkCancellation()
                let selected = try await (window ? picker.window() : picker.file())
                try Task.checkCancellation()
                guard status?.conversationId == asking, workspace == askedOf else { return }
                if let selected { screenshot = selected }
            } catch is CancellationError {
                return
            } catch {
                report(error)
            }
        }
    }

    func cancelScreenshotSelection() {
        screenshotTask?.cancel()
        screenshotPicker?.cancel()
    }

    func removeScreenshot() {
        guard !busy else { return }
        screenshot = nil
    }


    // MARK: - Spoken conversation

    func startVoice() {
        guard canStartVoice, !voiceActive else { return }
        let id = UUID().uuidString
        voice = ChatVoiceSession(id: id, conversationId: conversationId)
        error = nil
        voiceStartTask = Task {
            do { try await core.request("chat_voice_start", ["sessionId": id]) }
            catch {
                guard voice?.id == id else { return }
                voice = nil
                report(error)
            }
        }
    }

    func stopVoice() {
        guard voiceActive else { return }
        stop()
    }

    private func endVoice() {
        guard !stoppingVoice, let id = voice?.id ?? closingVoiceId else { return }
        voice = nil
        closingVoiceId = id
        sendTask?.cancel()
        stoppingVoice = true
        let start = voiceStartTask
        voiceStopTask = Task {
            // A close during microphone setup must also close a late start.
            await start?.value
            defer { stoppingVoice = false }
            do {
                try await core.request("chat_voice_stop", ["sessionId": id])
                closingVoiceId = nil
                return true
            } catch {
                report(error)
                return false
            }
        }
    }

    func stopVoiceAndWait() async -> Bool {
        if voiceActive { stopVoice() }
        else { endVoice() }
        return await voiceStopTask?.value ?? true
    }

    func editDraft(_ text: String) {
        if isPlanning { leavePlanner(workspace: .sonaChat) }
        if voiceActive { stopVoice() }
        draft = text
    }

    private func receiveVoice(_ event: ChatVoiceEvent) {
        guard voice?.receive(event) == true else { return }
        switch event.phase {
        case .speechStarted:
            voice?.pendingTranscript = nil
            voice?.turnId = nil
            stopTurn()
        case .transcript:
            guard let message = event.text, !message.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return }
            voice?.pendingTranscript = message
            voice?.phase = .thinking
            sendPendingVoice()
        case .failed, .stopped:
            stopVoice()
            if let failure = event.error { error = failure }
        case .starting, .listening, .transcribing, .thinking, .speaking:
            break
        }
    }

    private func sendPendingVoice() {
        guard !isPlanning, !composerDisabled, !running, !sending, !stopping,
              let current = voice, let message = current.pendingTranscript else { return }
        guard message.utf8.count <= Self.maxMessageBytes else {
            endVoice()
            draft = message
            error = "That spoken question is too long. Shorten it before sending."
            return
        }
        let turnId = UUID().uuidString
        voice?.pendingTranscript = nil
        voice?.turnId = turnId
        sendTask = Task {
            let sent = await submit(message, turnId: turnId)
            guard voice?.id == current.id, voice?.utteranceId == current.utteranceId else {
                // A send already accepted by the core needs an explicit cancel,
                // even when the local task was interrupted before its reply.
                if sent {
                    _ = await run {
                        try await self.core.request(
                            "agent_panel_cancel_turn", Envelope(request: TurnRequest(turnId: turnId)))
                    }
                }
                sendPendingVoice()
                return false
            }
            if !sent {
                if draft.isEmpty { draft = message }
                endVoice()
            }
            return sent
        }
    }

    private func speakAnswer() {
        guard let current = voice, let turn, current.turnId == turn.turnId else { return }
        if turn.failure != nil || turn.state == .canceled {
            endVoice()
            return
        }
        guard turn.state == .succeeded, let answer = conversation.last, answer.role == .assistant else { return }
        voice?.turnId = nil
        let text = ChatSegment.scan(answer.message).compactMap { segment -> String? in
            if case let .text(text) = segment { return text }
            return nil
        }.joined()
        guard !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return }
        Task {
            guard voice?.id == current.id, voice?.utteranceId == current.utteranceId else { return }
            do {
                try await core.request("chat_voice_speak", VoiceSpeechRequest(
                    sessionId: current.id, utteranceId: current.utteranceId, text: text))
            } catch {
                guard voice?.id == current.id, voice?.utteranceId == current.utteranceId else { return }
                endVoice()
                report(error)
            }
        }
    }

    private struct VoiceSpeechRequest: Encodable {
        let sessionId: String
        let utteranceId: UInt64
        let text: String
    }

    // MARK: - Settings proposals

    /// Applies the card. The revision it was built against rides along, so a
    /// proposal that describes settings which have since moved is refused by
    /// the core rather than applied over the top of them.
    func applyProposal() {
        guard let proposal, !busy else { return }
        Task {
            _ = await run {
                try await self.core.request(
                    "agent_panel_apply_change",
                    Envelope(
                        request: ApplyChangeRequest(
                            proposalId: proposal.proposalId,
                            expectedRevision: proposal.sourceSettingsRevision,
                            confirmed: true)))
            }
        }
    }

    /// Puts back what the apply changed, named by the receipt the apply
    /// produced.
    func undoProposal() {
        guard let proposal, let receiptId = proposal.receiptId, !busy else { return }
        let revision = proposal.undoRevision
        Task {
            _ = await run {
                try await self.core.request(
                    "agent_panel_undo_change",
                    Envelope(
                        request: UndoChangeRequest(
                            receiptId: receiptId, expectedRevision: revision)))
            }
        }
    }

    // MARK: - Corpus actions

    func applyAction(_ index: UInt32) {
        settle("agent_panel_apply_action", index)
    }

    func dismissAction(_ index: UInt32) {
        settle("agent_panel_dismiss_action", index)
    }

    /// An action's command answers with the turn alone, so the held status
    /// keeps everything else it already had.
    private func settle(_ method: String, _ index: UInt32) {
        guard let turnId = turn?.turnId, !busy else { return }
        inFlight += 1
        error = nil
        Task {
            defer { inFlight -= 1 }
            do {
                let next: AgentPanelTurnStatus = try await core.request(
                    method, Envelope(request: ActionRequest(turnId: turnId, actionIndex: index)))
                status?.turn = next
            } catch {
                report(error)
            }
        }
    }

    func approveReviewedAction(_ index: UInt32, action: JSONValue) async -> Bool {
        guard let turnId = turn?.turnId, !busy else { return false }
        inFlight += 1
        defer { inFlight -= 1 }
        error = nil
        do {
            let request: JSONValue = ["turn_id": .string(turnId), "action_index": .number(Double(index))]
            let edited: AgentPanelTurnStatus = try await core.request(
                "connections_edit_chat_action", ["request": request, "action": action])
            status?.turn = edited
            let next: AgentPanelTurnStatus = try await core.request(
                "agent_panel_apply_action", ["request": request])
            status?.turn = next
            return true
        } catch { report(error); return false }
    }

    // MARK: - Conversations

    /// Start fresh so an earlier, unrestricted conversation cannot supply
    /// evidence from outside this folder.
    func scope(to folder: MeetingFolder) {
        guard !busy, !running else {
            error = "Finish or stop the current answer before asking about a folder."
            return
        }
        stopVoice()
        cancelScreenshotSelection()
        Task {
            if await run({ try await self.core.request("agent_chat_new") }) {
                workspace = .sonaChat
                folderScope = folder
                draft = ""
                screenshot = nil
                submittedScreenshot = nil
                searchedCorpus = false
            }
        }
    }

    func clearFolderScope() {
        guard !busy, !running else { return }
        folderScope = nil
    }

    func newChat() {
        guard !busy, !running else { return }
        stopVoice()
        draft = ""
        screenshot = nil
        submittedScreenshot = nil
        Task {
            if await run({ try await self.core.request("agent_chat_new") }) {
                /* The work line belonged to the turn that was on screen, and
                 * leaving the conversation refreshes the menu by itself. */
                searchedCorpus = false
            }
        }
    }

    var searchJump: String?
    private(set) var searchPassage: (conversation: String, row: String, words: String, position: Double)?

    func highlight(for row: String) -> String? {
        guard let match = searchPassage, match.conversation == conversationId, match.row == row else { return nil }
        return match.words
    }

    func searchableHistory() async throws -> [AgentChatConversationSummary] {
        try await core.request("agent_chat_history_list", ["withTurns": true])
    }

    func open(_ conversationId: String, at index: Int? = nil, matching text: String? = nil, words: String? = nil) {
        guard !busy, !running else { return }
        searchPassage = nil
        func reveal() {
            guard let index, let text else { return }
            guard self.conversationId == conversationId, conversation.indices.contains(index),
                  conversation[index].message == text else {
                error = "That message changed. Search again."
                return
            }
            if let words, let range = text.localizedStandardRange(of: words) {
                let position = Double(text.distance(from: text.startIndex, to: range.lowerBound)) / Double(max(text.count, 1))
                searchPassage = (conversationId, rows[index].id, words, position)
            }
            searchJump = rows[index].id
        }
        if conversationId == self.conversationId { reveal(); return }
        stopVoice()
        draft = ""
        screenshot = nil
        submittedScreenshot = nil
        Task {
            if await run({
                try await self.core.request("agent_chat_open", ["conversationId": conversationId])
            }) {
                // The work line belongs to the turn that was on screen, not
                // to whatever this conversation last did.
                searchedCorpus = false
                folderScope = nil
                reveal()
            }
        }
    }

    // MARK: - Links

    /// Follows a `sona://` address out of the answer and into the thing it
    /// names. The core resolves it and focuses the window; a link to a row
    /// that has since been deleted resolves to nothing, and says so.
    func openLink(_ link: String) {
        Task {
            do {
                let opened: Bool = try await core.request("sona_open_link", ["link": link])
                error = opened ? nil : "That link doesn't point at anything any more."
            } catch {
                report(error)
            }
        }
    }

    /// Turns on the one switch that lets an Ask turn carry quotes.
    func allowRemoteIntelligence() {
        guard !busy else { return }
        inFlight += 1
        error = nil
        Task {
            defer { inFlight -= 1 }
            do {
                try await core.request(
                    "change_meeting_remote_intelligence_enabled_setting", ["enabled": true])
            } catch {
                report(error)
            }
        }
    }

    // MARK: - Plumbing

    /// One shape for every command that answers with a status. A send that
    /// was stopped before it left is not a failure to report: the field
    /// still holds the question, and that is the whole of what happened.
    private func run(_ work: () async throws -> AgentPanelStatus) async -> Bool {
        inFlight += 1
        error = nil
        defer { inFlight -= 1 }
        do {
            hold(try await work())
            return true
        } catch is CancellationError {
            return false
        } catch {
            report(error)
            return false
        }
    }

    private func hold(_ next: AgentPanelStatus) {
        reads += 1
        let switched = next.conversationId != status?.conversationId
        if switched, voiceActive {
            if voice?.conversationId == nil, voice?.turnId == next.turn?.turnId {
                voice?.conversationId = next.conversationId
            } else {
                endVoice()
            }
        }
        // A conversation change takes the image with it, pending selection
        // included. The one exception is the image the incoming turn was sent
        // with: a first question is what gives a conversation its id, so that
        // switch is the same act.
        let carriedByTurn = submittedScreenshot.map { $0.turnId == next.turn?.turnId } ?? false
        if switched, !carriedByTurn {
            cancelScreenshotSelection()
            screenshot = nil
            submittedScreenshot = nil
        }
        if next.turn?.turnId == submittedScreenshot?.turnId,
           next.turn?.isRunning == false, next.turn?.failure == nil {
            submittedScreenshot = nil
        }
        if let landed = ChatLanding.between(status, next, at: .now) {
            landing = landed
        } else if switched {
            landing = nil
        }
        status = next
        if switched {
            // Another window can start a conversation; the menu follows it.
            Task { await loadHistory() }
        }
        name(next.turn?.actions ?? [])
        speakAnswer()
        sendPendingVoice()
    }

    /// Display names for the people an answer's cards hand commitments to.
    /// The wire carries ids, and a card that says "an owner" where it could
    /// say "Steven" has not told the reader what Apply does.
    private(set) var people: [String: String] = [:]

    private func name(_ actions: [AgentPanelAction]) {
        let wanted = actions.compactMap(\.action.personId).filter { people[$0] == nil }
        guard !wanted.isEmpty else { return }
        Task {
            guard let list: PeopleListResult = try? await core.request("people_list") else { return }
            for entry in list.entries {
                people[entry.person.id] = entry.person.displayName
            }
        }
    }

    private func report(_ failure: Error) {
        if let refusal = (failure as? CoreError)?.remote(as: AgentPanelCommandError.self) {
            error = refusal.message
        } else if let message = (failure as? CoreError)?.remote(as: String.self) {
            error = message
        } else {
            error = failure.localizedDescription
        }
    }

    // MARK: - Request bodies

    /// Every panel command takes its arguments under one `request` key, and
    /// the fields inside it keep the wire's own names.
    private struct Envelope<Request: Encodable & Sendable>: Encodable, Sendable {
        let request: Request
    }

    private struct SendTurnRequest: Encodable {
        let turnId: String
        let message: String
        let locale: String
        let workspace: String
        let contextPack: String?
        let toolsAllowed: Bool
        let folderId: MeetingFolderId?
        let screenshot: Data?

        enum CodingKeys: String, CodingKey {
            case turnId = "turn_id"
            case message
            case locale
            case workspace
            case contextPack = "context_pack"
            case toolsAllowed = "tools_allowed"
            case folderId = "folder_id"
            case screenshot
        }
    }

    private struct TurnRequest: Encodable {
        let turnId: String

        enum CodingKeys: String, CodingKey {
            case turnId = "turn_id"
        }
    }

    private struct ActionRequest: Encodable {
        let turnId: String
        let actionIndex: UInt32

        enum CodingKeys: String, CodingKey {
            case turnId = "turn_id"
            case actionIndex = "action_index"
        }
    }

    private struct ApplyChangeRequest: Encodable {
        let proposalId: String
        let expectedRevision: UInt64
        /// The card was on screen and the press was the confirmation.
        let confirmed: Bool

        enum CodingKeys: String, CodingKey {
            case proposalId = "proposal_id"
            case expectedRevision = "expected_revision"
            case confirmed
        }
    }

    private struct UndoChangeRequest: Encodable {
        let receiptId: String
        let expectedRevision: UInt64

        enum CodingKeys: String, CodingKey {
            case receiptId = "receipt_id"
            case expectedRevision = "expected_revision"
        }
    }
}

/// The pairing section's state: the switch, this Mac's public identity, and
/// the relay the panel is allowed to talk to.
///
/// The saved pairing lives in settings; the three fields here are a draft of
/// it, and they are re-seeded whenever the saved one changes underneath.
@MainActor
@Observable
final class AgentPairingStore {
    private(set) var settings: ChatSettings?
    /// This Mac's public half. The private half never leaves the keychain.
    private(set) var identity: AgentPanelPublicIdentity?
    /// Why the key could not be read, when the panel is on and it should
    /// have been. Off is not a failure: the key is minted at switch-on.
    private(set) var identityError: String?
    var relayUrl = ""
    var relayKeyId = ""
    var relayPublicKey = ""
    private(set) var busy = false
    private(set) var error: String?
    /// The last test reached the relay and it answered. Cleared by the next
    /// thing the reader does, because it is a fact about one moment.
    private(set) var reached = false
    /// The identity is on the clipboard.
    private(set) var copied = false

    @ObservationIgnored private let core: Core
    /// The saved pairing as last seen, so an edit in progress is not thrown
    /// away by a settings event that changed something else.
    @ObservationIgnored private var saved: [String] = []
    @ObservationIgnored private var copyReset: Task<Void, Never>?

    init(core: Core) {
        self.core = core
        core.observeSettings(ChatSettings.relayKeys.union(["agent_panel_last_successful_connection_at"])) { [weak self] _ in
            self?.readSettings()
        }
    }

    func start() async {
        readSettings()
        await readIdentity()
    }

    var isEnabled: Bool { settings?.isEnabled ?? true }
    var isPaired: Bool { settings?.isPaired ?? false }
    var lastTested: Date? { settings?.lastTested }

    /// Nothing can be asked of the panel before its settings have been read.
    var isBusy: Bool { busy || settings == nil }

    /// A pairing needs all three parts: an address, the key that signs its
    /// answers, and the id that names the key.
    var isComplete: Bool {
        ![relayUrl, relayKeyId, relayPublicKey].contains {
            $0.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        }
    }

    var hasEdits: Bool { [relayUrl, relayKeyId, relayPublicKey] != saved }
    var canSave: Bool { !isBusy && isComplete && hasEdits }
    /* Saving and testing stay separate: a relay that is asleep is still the
     * relay you paired with, so Test asks about the saved pairing and says
     * nothing about an edit that has not been saved yet. */
    var canTest: Bool { !isBusy && isPaired }
    var canClear: Bool { !isBusy && isPaired }

    // MARK: - Commands

    /// The switch. Turning the panel on is also what creates this Mac's key,
    /// so the identity is read again after it moves.
    func setEnabled(_ enabled: Bool) {
        guard !isBusy else { return }
        busy = true
        error = nil
        reached = false
        Task {
            defer { busy = false }
            do {
                try await core.request("change_agent_panel_enabled_setting", ["enabled": enabled])
                await readIdentity()
            } catch {
                report(error)
            }
        }
    }

    /// Saves the three fields as the pairing. The relay is not contacted:
    /// that is what Test is for.
    func save() {
        guard canSave else { return }
        let pairing = PairingRequest(
            relayUrl: relayUrl.trimmingCharacters(in: .whitespacesAndNewlines),
            relayKeyId: relayKeyId.trimmingCharacters(in: .whitespacesAndNewlines),
            relayPublicKey: relayPublicKey.trimmingCharacters(in: .whitespacesAndNewlines))
        Task {
            _ = await run {
                try await self.core.request(
                    "set_agent_panel_pairing", PairingEnvelope(request: pairing))
            }
        }
    }

    /// Forgets the relay. Turns already sent are not recalled; nothing new
    /// can leave until something is paired again.
    func clear() {
        guard canClear else { return }
        Task {
            _ = await run { try await self.core.request("clear_agent_panel_pairing") }
        }
    }

    /// One signed round trip to the relay, which is the only thing that
    /// stamps the last-tested time.
    func test() {
        guard canTest else { return }
        Task {
            let receipt = await run {
                try await self.core.request("agent_panel_test_connection")
            }
            /* A receipt is the answer: the relay signed something and this
             * Mac believed it. */
            reached = receipt != nil
        }
    }

    /// Puts the public half on the clipboard, because it belongs in the
    /// relay's own allowlist and nobody should retype a key by hand.
    func copyIdentity() {
        guard let identity else { return }
        let board = NSPasteboard.general
        board.clearContents()
        board.setString(identity.publicKey, forType: .string)
        copied = true
        copyReset?.cancel()
        copyReset = Task { [weak self] in
            try? await Task.sleep(for: .seconds(2))
            guard !Task.isCancelled else { return }
            self?.copied = false
        }
    }

    // MARK: - Plumbing

    private func readSettings() {
        do {
            hold(try core.settings())
        } catch {
            report(error)
        }
    }

    private func readIdentity() async {
        do {
            identity = try await core.request("agent_panel_public_identity")
            identityError = nil
        } catch {
            identity = nil
            /* The panel mints the key when it is switched on, so a missing
             * identity is the expected state while it is off rather than a
             * failure worth a red line. Anything else — the keychain
             * refusing, the core gone — is one. */
            let refusal = (error as? CoreError)?.remote(as: AgentPanelCommandError.self)
            if refusal == .disabled {
                identityError = nil
            } else {
                identityError = refusal?.message
                    ?? (error as? CoreError)?.remote(as: String.self)
                    ?? error.localizedDescription
            }
        }
    }

    /// Reads the key again after a failure.
    func retryIdentity() {
        Task { await readIdentity() }
    }

    private func hold(_ next: ChatSettings) {
        let pairing = [next.relayUrl, next.relayKeyId, next.relayPublicKey]
        if pairing != saved {
            saved = pairing
            relayUrl = next.relayUrl
            relayKeyId = next.relayKeyId
            relayPublicKey = next.relayPublicKey
        }
        settings = next
    }

    /// One shape for the three commands that answer with a receipt.
    private func run(_ work: () async throws -> AgentPairingReceipt) async -> AgentPairingReceipt? {
        busy = true
        error = nil
        reached = false
        defer { busy = false }
        do {
            let receipt = try await work()
            return receipt
        } catch {
            report(error)
            return nil
        }
    }

    private func report(_ failure: Error) {
        if let refusal = (failure as? CoreError)?.remote(as: AgentPanelCommandError.self) {
            error = refusal.message
        } else if let message = (failure as? CoreError)?.remote(as: String.self) {
            error = message
        } else {
            error = failure.localizedDescription
        }
    }

    private struct PairingEnvelope: Encodable {
        let request: PairingRequest
    }

    private struct PairingRequest: Encodable {
        let relayUrl: String
        let relayKeyId: String
        let relayPublicKey: String

        enum CodingKeys: String, CodingKey {
            case relayUrl = "relay_url"
            case relayKeyId = "relay_key_id"
            case relayPublicKey = "relay_public_key"
        }
    }
}
