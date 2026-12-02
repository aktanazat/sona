import Foundation

enum ChatVoicePhase: String, Decodable {
    case starting, listening, transcribing, transcript, thinking, speaking, stopped, failed
    case speechStarted = "speech_started"

    var label: String {
        switch self {
        case .starting: "Starting microphone…"
        case .listening: "Listening. Speak or type to continue."
        case .speechStarted: "Listening…"
        case .transcribing: "Transcribing on this Mac…"
        case .transcript, .thinking: "Thinking. Speak to interrupt."
        case .speaking: "Speaking. Talk to interrupt."
        case .stopped: "Microphone off."
        case .failed: "Voice chat stopped."
        }
    }
}

struct ChatVoiceEvent: Decodable {
    let sessionId: String
    let utteranceId: UInt64
    let phase: ChatVoicePhase
    let text: String?
    let error: String?
}

struct ChatVoiceSession {
    let id: String
    var conversationId: String?
    var utteranceId: UInt64 = 0
    var phase: ChatVoicePhase = .starting
    var pendingTranscript: String?
    var turnId: String?

    mutating func receive(_ event: ChatVoiceEvent) -> Bool {
        guard event.sessionId == id, event.utteranceId >= utteranceId else { return false }
        utteranceId = event.utteranceId
        phase = event.phase
        return true
    }
}

struct AgentModelSelection: Codable, Equatable, Sendable {
    let model: String
    let thinkingEffort: String?

    private enum WireKey: String, CodingKey {
        case model
        case thinkingEffort = "thinking_effort"
    }

    func encode(to encoder: Encoder) throws {
        var values = encoder.container(keyedBy: WireKey.self)
        try values.encode(model, forKey: .model)
        try values.encode(thinkingEffort, forKey: .thinkingEffort)
    }
}

struct AgentModelCatalog: Decodable, Sendable {
    let models: [AgentModel]
    let defaultSelection: AgentModelSelection?
}

struct AgentModel: Decodable, Identifiable, Sendable {
    let id: String
    let name: String
    let provider: String
    let thinking: [String]

    var providerName: String {
        switch provider {
        case "openai-codex": "ChatGPT"
        case "anthropic": "Claude"
        default: provider
        }
    }

    static func effortName(_ effort: String) -> String {
        switch effort {
        case "off": "Off"
        case "minimal": "Minimal"
        case "low": "Low"
        case "medium": "Medium"
        case "high": "High"
        case "xhigh": "Extra high"
        case "max": "Max"
        default: effort.capitalized
        }
    }
}

/// The shapes the agent panel sends, mirroring `src-tauri/src/agent_panel/wire.rs`
/// and `protocol.rs` with snake_case turned into camelCase by `Core.decoder`.
/// Enum values are the wire strings verbatim.

extension CoreEvent {
    /// The relay's own state moved: paired, offline, rate limited, ready.
    static let agentPanelStatusChanged = "agent-panel://status-changed"
    /// A turn was accepted, stepped, answered, failed or stopped.
    static let agentPanelTurnChanged = "agent-panel://turn-changed"
    /// A settings proposal appeared, applied, was undone or was refused.
    static let agentPanelProposalChanged = "agent-panel://proposal-changed"
    static let chatVoice = "chat-voice-event"
}

/// Which capability-scoped brain a turn is addressed to. The reader chooses:
/// one answers questions from their own corpus, the other proposes settings
/// changes and can change nothing without a card and a press.
enum AgentPanelWorkspace: String, Codable, CaseIterable, Identifiable {
    case sonaChat = "sona_chat"
    case sonaConfig = "sona_config"

    var id: String { rawValue }

    /// Which sandbox is listening, said by the field rather than by a label
    /// for a control that is inside the menu.
    var prompt: String {
        switch self {
        case .sonaChat: "Ask anything"
        case .sonaConfig: "Change a setting"
        }
    }

    /// What an empty chat asks, as Halcyon's opens on its one question.
    var greeting: String {
        switch self {
        case .sonaChat: "What would you like to know?"
        case .sonaConfig: "What would you like to change?"
        }
    }
}

/// Three questions to press while a chat is empty, from what Sona already
/// holds: the next meeting on the calendar, the newest one recorded, and the
/// newest meeting with a promise still open. A slot with nothing to go on
/// asks its plain version, so there are always three, and no two name the
/// same meeting.
enum ChatSuggestions {
    static func pick(next: String?, latest: String?, open: String?) -> [String] {
        var named: Set<String> = []
        func fresh(_ title: String?) -> String? {
            guard let title = quoted(title), named.insert(title).inserted else { return nil }
            return title
        }
        return [
            fresh(next).map { "What should I know before \($0)?" } ?? "Who did I meet with this week?",
            fresh(latest).map { "What was decided in \($0)?" } ?? "What was said in my last meeting?",
            fresh(open).map { "What's still open from \($0)?" } ?? "What do I still owe people?",
        ]
    }

    /// A meeting's title as a question names it, or nil when it has none.
    private static func quoted(_ title: String?) -> String? {
        guard let title = title?.trimmingCharacters(in: .whitespacesAndNewlines), !title.isEmpty else {
            return nil
        }
        return "“\(title)”"
    }
}

enum AgentPanelRelayStatus: String, Decodable {
    case disabled, unpaired, ready
    case rateLimited = "rate_limited"
    case offline
    case invalidConfiguration = "invalid_configuration"
    case secretUnavailable = "secret_unavailable"
    case untrustedResponse = "untrusted_response"
    case workspaceMismatch = "workspace_mismatch"
    case remoteRejected = "remote_rejected"
    case ownershipRejected = "ownership_rejected"
}

/// What the relay is doing, as the chat needs to know it.
///
/// Eleven relay statuses collapse onto seven, because the chat acts on
/// exactly seven things: it has not asked yet, the agent is off, it is
/// unpaired, the relay is away, the relay is asking it to slow down,
/// something else went wrong, or it works.
enum ChatPhase {
    case loading, disabled, unpaired, offline, rateLimited, error, ready

    init(_ status: AgentPanelStatus?) {
        guard let status else {
            self = .loading
            return
        }
        switch status.relayStatus {
        case .disabled: self = .disabled
        case .unpaired: self = .unpaired
        case .offline: self = .offline
        case .rateLimited: self = .rateLimited
        case .ready: self = .ready
        /* Invalid pairing, a missing secret, an answer that failed
         * verification or came back for the workspace that did not ask, a
         * rejection from the far side: all of them mean the same thing to
         * someone looking at a chat window — it is not going to answer, and
         * Settings is where the pairing lives. */
        case .invalidConfiguration, .secretUnavailable, .untrustedResponse,
             .workspaceMismatch, .remoteRejected, .ownershipRejected:
            self = .error
        }
    }

    /// The sentence a phase owes the reader instead of a conversation.
    var notice: String? {
        switch self {
        case .disabled: "Chat is turned off."
        case .unpaired: "Chat isn't set up yet."
        case .offline: "Chat couldn't connect."
        case .rateLimited: "Too many questions at once. Retrying…"
        case .error: "Chat isn't working right now."
        case .loading, .ready: nil
        }
    }

    /// A rate limit is temporary and the turn is already retrying, so it
    /// offers no second action.
    var offersRetry: Bool { self == .offline || self == .error }

    /// Configuration failures still point at the one screen that owns the
    /// switch, the pairing, the address and the pinned key.
    var offersSettings: Bool { notice != nil && self != .rateLimited }
}

enum AgentPanelTurnState: String, Decodable {
    case submitting, queued, leased, running
    case waitingUser = "waiting_user"
    case waitingApproval = "waiting_approval"
    case canceling, succeeded, failed, canceled
    case unverifiedExternal = "unverified_external"

    /// A live turn can be stopped; a finished one is a record, and offering
    /// to stop it is offering to undo the past.
    var isTerminal: Bool {
        switch self {
        case .succeeded, .failed, .canceled, .unverifiedExternal: true
        case .submitting, .queued, .leased, .running, .waitingUser, .waitingApproval, .canceling: false
        }
    }

    var label: String {
        switch self {
        case .submitting: "Sending"
        case .queued: "Queued"
        case .leased: "Picked up"
        case .running: "Thinking"
        case .waitingUser: "Waiting for you"
        case .waitingApproval: "Waiting for approval"
        case .canceling: "Stopping"
        case .succeeded: "Answered"
        case .failed: "Failed"
        case .canceled: "Stopped"
        case .unverifiedExternal: "Unverified reply"
        }
    }
}

/// Why a turn ended with nothing to read.
enum AgentPanelTurnFailure: String, Decodable {
    case unreachable, refused, failed
    case tooManyLookups = "too_many_lookups"
    case rateLimited = "rate_limited"

    var message: String {
        switch self {
        case .unreachable: "Sona couldn't connect."
        case .refused: "Sona couldn't take that question."
        case .failed: "Sona couldn't finish that answer."
        case .tooManyLookups: "Sona needed more than three lookups for this question."
        case .rateLimited: "Sona was rate limited."
        }
    }
}

enum AgentPanelStepState: String, Decodable {
    case running, done, failed
}

/// One row of the chat's "Worked for Ns" disclosure. Both offsets are what
/// the core observed, measured from the turn's start.
struct AgentPanelStep: Decodable, Identifiable {
    let id: String
    let label: String
    let state: AgentPanelStepState
    let startedAfterMs: Int64
    /// Absent while the step is still running.
    let endedAfterMs: Int64?
    /// The Sona tool this step ran, for a lookup this Mac made itself. Absent
    /// on a step the relay reported.
    let tool: String?

    /// A tool's own name in the reader's words; a relay step keeps its label.
    var title: String {
        guard let tool else { return label }
        switch tool {
        case "search": return "Searching your recordings"
        case "recent": return "Listing recent recordings"
        case "meeting": return "Reading a meeting"
        case "transcript": return "Reading the transcript"
        case "person": return "Looking up a person"
        case "loops": return "Checking open loops"
        case "upcoming": return "Checking the calendar"
        case "dictation": return "Reading a dictation"
        case "word_stats": return "Counting words"
        case "activity": return "Counting activity"
        case "tasks": return "Reading your tasks"
        case "task": return "Reading a task"
        case "projects": return "Reading your projects"
        case "cycles": return "Checking cycles"
        case "initiatives": return "Reading initiatives"
        case "notes": return "Searching your notes"
        case "note": return "Reading a note"
        case "skill": return "Reading a skill"
        case "help": return "Checking Sona's help"
        case "mcp_servers": return "Listing outside MCP servers"
        case "mcp_tools": return "Checking outside MCP tools"
        case "mcp_call": return "Calling an outside MCP tool"
        default: return label
        }
    }

    /// A tool's name is a machine's name, so it reads as one.
    var isTool: Bool { tool != nil }
}

/// Where one offered corpus change has got to. An action that has been undone
/// is an action that is not in effect, which is what dismissed already means.
enum AgentPanelActionState: String, Decodable {
    case pending, applied, dismissed, failed
}

/// What a card acts on, as this Mac held it when the card arrived.
enum AgentPanelActionContext: Decodable {
    case task(handle: String, title: String, project: String?, toProject: String?)
    case project(name: String)
    case note(title: String)
    case outsideCall(arguments: String, longValues: [LongValue])

    /// A string argument longer than a search query.
    struct LongValue: Decodable {
        let path: String
        let chars: Int
    }

    private enum Key: String, CodingKey {
        case kind, handle, title, project, toProject, name, arguments, longValues
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: Key.self)
        let kind = try container.decode(String.self, forKey: .kind)
        switch kind {
        case "task":
            self = .task(
                handle: try container.decode(String.self, forKey: .handle),
                title: try container.decode(String.self, forKey: .title),
                project: try container.decodeIfPresent(String.self, forKey: .project),
                toProject: try container.decodeIfPresent(String.self, forKey: .toProject))
        case "project": self = .project(name: try container.decode(String.self, forKey: .name))
        case "note": self = .note(title: try container.decode(String.self, forKey: .title))
        case "outside_call":
            self = .outsideCall(
                arguments: try container.decode(String.self, forKey: .arguments),
                longValues: try container.decode([LongValue].self, forKey: .longValues))
        default:
            throw DecodingError.dataCorruptedError(
                forKey: .kind, in: container, debugDescription: "unknown action context \(kind)")
        }
    }

    /// An outside call's arguments with escapes decoded, one field a line.
    var decodedArguments: String? {
        if case let .outsideCall(arguments, _) = self { return arguments }
        return nil
    }
}

/// A task a card creates or changes. A field left out stays as it is; on a
/// change, `none` clears a due day or takes the task out of its project.
struct ChatTaskChange: Decodable {
    let reason: String
    let title: String?
    let details: String?
    let status: String?
    let priority: Int?
    let due: String?
    let projectId: String?

    func lines(includingTitle: Bool, context: AgentPanelActionContext?) -> [String] {
        var lines: [String] = []
        if includingTitle, let title { lines.append(String(localized: "Title: \(title)")) }
        if let details {
            lines.append(
                details.isEmpty ? String(localized: "Description: cleared") : String(localized: "Description: \(details)"))
        }
        if let status { lines.append(String(localized: "Status: \(Self.statuses[status] ?? status)")) }
        if let priority { lines.append(String(localized: "Priority: \(Self.priorities[priority] ?? String(priority))")) }
        if let due {
            lines.append(due == "none" ? String(localized: "Due date: cleared") : String(localized: "Due: \(due)"))
        }
        if let projectId {
            let none = String(localized: "none")
            switch context {
            case let .task(_, _, from, to):
                let target = projectId == "none" ? none : to ?? String(localized: "not found")
                lines.append(String(localized: "Project: \(from ?? none) → \(target)"))
            case let .project(name):
                lines.append(String(localized: "Project: \(name)"))
            default:
                lines.append(
                    projectId == "none" ? String(localized: "Project: none") : String(localized: "Project: not found"))
            }
        }
        return lines
    }

    private static let statuses = [
        "triage": String(localized: "Triage"),
        "backlog": String(localized: "Backlog"),
        "todo": String(localized: "To do"),
        "in_progress": String(localized: "In progress"),
        "done": String(localized: "Done"),
        "canceled": String(localized: "Canceled"),
        "duplicate": String(localized: "Duplicate"),
    ]

    private static let priorities = [
        0: String(localized: "None"),
        1: String(localized: "Urgent"),
        2: String(localized: "High"),
        3: String(localized: "Medium"),
        4: String(localized: "Low"),
    ]
}

/// One corpus change an answer offered: what it changes, and why.
enum AgentChatAction: Decodable {
    case resolveLoop(reason: String)
    case assignLoop(reason: String, personId: String)
    case setSeriesTemplate(reason: String, template: String)
    case addVocabularyTerm(reason: String, term: String)
    case renameSpeaker(reason: String, name: String)
    case draftEmail(ChatEmailDraft)
    case postSlack(ChatSlackDraft)
    case createCalendarEvent(ChatCalendarDraft)
    case sendNotes(ChatNotesSend)
    case createTask(ChatTaskChange)
    case updateTask(ChatTaskChange)
    case saveProject(reason: String, name: String, description: String?, isNew: Bool)
    case editNote(reason: String, body: String)
    case callOutsideTool(reason: String, server: String, tool: String, arguments: String)

    private enum Key: String, CodingKey {
        case kind, reason, templateId, term, replacement, name, personId, projectId, description, body
        case server, tool, arguments
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: Key.self)
        let kind = try container.decode(String.self, forKey: .kind)
        let reason = try container.decode(String.self, forKey: .reason)
        switch kind {
        case "resolve_loop":
            self = .resolveLoop(reason: reason)
        case "assign_loop":
            self = .assignLoop(reason: reason, personId: try container.decode(String.self, forKey: .personId))
        case "set_series_template":
            let template = try container.decode(String.self, forKey: .templateId)
            self = .setSeriesTemplate(
                reason: reason, template: Self.templates[template] ?? template)
        case "add_vocabulary_term":
            let term = try container.decode(String.self, forKey: .term)
            self = .addVocabularyTerm(
                reason: reason,
                term: try container.decodeIfPresent(String.self, forKey: .replacement) ?? term)
        case "rename_speaker":
            self = .renameSpeaker(reason: reason, name: try container.decode(String.self, forKey: .name))
        case "draft_email": self = .draftEmail(try ChatEmailDraft(from: decoder))
        case "post_slack": self = .postSlack(try ChatSlackDraft(from: decoder))
        case "create_calendar_event": self = .createCalendarEvent(try ChatCalendarDraft(from: decoder))
        case "send_notes": self = .sendNotes(try ChatNotesSend(from: decoder))
        case "create_task": self = .createTask(try ChatTaskChange(from: decoder))
        case "update_task": self = .updateTask(try ChatTaskChange(from: decoder))
        case "save_project":
            self = .saveProject(
                reason: reason,
                name: try container.decode(String.self, forKey: .name),
                description: try container.decodeIfPresent(String.self, forKey: .description),
                isNew: try container.decodeIfPresent(String.self, forKey: .projectId) == nil)
        case "edit_note":
            self = .editNote(reason: reason, body: try container.decode(String.self, forKey: .body))
        case "call_outside_tool":
            self = .callOutsideTool(
                reason: reason,
                server: try container.decode(String.self, forKey: .server),
                tool: try container.decode(String.self, forKey: .tool),
                arguments: try container.decode(String.self, forKey: .arguments))
        default:
            throw DecodingError.dataCorruptedError(
                forKey: .kind, in: container, debugDescription: "unknown chat action \(kind)")
        }
    }

    /// The assistant's own reason for offering it, which is the sentence that
    /// says which commitment or which meeting this is about.
    var reason: String {
        switch self {
        case let .resolveLoop(reason): reason
        case let .assignLoop(reason, _), let .setSeriesTemplate(reason, _),
             let .addVocabularyTerm(reason, _), let .renameSpeaker(reason, _): reason
        case let .draftEmail(draft): draft.reason
        case let .postSlack(draft): draft.reason
        case let .createCalendarEvent(draft): draft.reason
        case let .sendNotes(draft): draft.reason
        case let .createTask(change), let .updateTask(change): change.reason
        case let .saveProject(reason, _, _, _), let .editNote(reason, _),
             let .callOutsideTool(reason, _, _, _): reason
        }
    }

    /// The person this change hands a commitment to, when it is that kind.
    var personId: String? {
        if case let .assignLoop(_, personId) = self { return personId }
        return nil
    }

    /// What the card says it will change. The kind of change and the task,
    /// note or project it acts on by name, never the row id: an id is a
    /// digest, and printing one would tell the reader nothing. An owner is
    /// named when the people list has a name for the id.
    func line(naming people: [String: String], context: AgentPanelActionContext?) -> String {
        switch (self, context) {
        case (.resolveLoop, _): "Mark a commitment done"
        case let (.assignLoop(_, personId), _):
            people[personId].map { "Give a commitment to \($0)" } ?? "Give a commitment an owner"
        case let (.setSeriesTemplate(_, template), _): "Use the \(template) template for this series"
        case let (.addVocabularyTerm(_, term), _): "Add \"\(term)\" to your vocabulary"
        case let (.renameSpeaker(_, name), _): "Rename a speaker to \(name)"
        case (.draftEmail, _): "Draft an email in Mail"
        case (.postSlack, _): "Post a message to Slack"
        case (.createCalendarEvent, _): "Create a calendar event"
        case (.sendNotes, _): "Send generated meeting notes"
        case let (.createTask(change), _): String(localized: "Create task \"\(change.title ?? "")\"")
        case let (.updateTask, .task(handle, title, _, _)): String(localized: "Update \(handle) \"\(title)\"")
        case (.updateTask, _): String(localized: "Update a task")
        case let (.saveProject(_, name, _, true), _): String(localized: "Create project \"\(name)\"")
        case let (.saveProject, .project(current)): String(localized: "Update project \"\(current)\"")
        case let (.saveProject(_, name, _, _), _): String(localized: "Update project \"\(name)\"")
        case let (.editNote, .note(title)): String(localized: "Replace the text of \"\(title)\"")
        case (.editNote, _): String(localized: "Replace a note's text")
        case let (.callOutsideTool(_, server, _, _), _): String(localized: "Ask \(server)")
        }
    }

    /// Every field the card changes, with the value it sets, so nothing
    /// happens on Apply that the card did not show.
    func changes(context: AgentPanelActionContext?) -> [String] {
        switch self {
        case let .createTask(change): change.lines(includingTitle: false, context: context)
        case let .updateTask(change): change.lines(includingTitle: true, context: context)
        case let .saveProject(_, name, description, _):
            [String(localized: "Name: \(name)")]
                + (description.map {
                    [$0.isEmpty ? String(localized: "Description: cleared") : String(localized: "Description: \($0)")]
                } ?? [])
        case let .editNote(_, body): [String(localized: "New text:\n\(body)")]
        case let .callOutsideTool(_, server, tool, arguments):
            [
                String(localized: "Server: \(server)"),
                String(localized: "Tool: \(tool)"),
                String(localized: "Arguments:\n\(context?.decodedArguments ?? arguments)"),
            ]
        default: []
        }
    }

    /// What the owner should check before pressing: every argument of an
    /// outside call longer than a search query.
    func warnings(context: AgentPanelActionContext?) -> [String] {
        guard case let .outsideCall(_, longValues) = context else { return [] }
        return longValues.map {
            String(localized: "Long value in \($0.path): \($0.chars.formatted()) characters")
        }
    }

    var needsReview: Bool {
        switch self {
        case .draftEmail, .postSlack, .createCalendarEvent, .sendNotes: true
        default: false
        }
    }

    var appliedLabel: String {
        switch self {
        case .draftEmail: "Draft opened in Mail. Nothing was sent."
        case .createCalendarEvent: "Event created. No invitations were sent."
        case .postSlack, .sendNotes: "Sent"
        case .callOutsideTool: "Called"
        default: "Applied"
        }
    }

    /// The five notes templates, named the way the meetings screens name them.
    private static let templates = [
        "general": "General meeting",
        "one_on_one": "One-to-one",
        "interview": "Interview",
        "sales_call": "Sales call",
        "standup": "Standup",
    ]
}

/// One card under an answer: what was offered, whether it has happened, and
/// the receipt it produced.
struct AgentPanelAction: Decodable, Identifiable {
    /// Position in the turn's offer, which is how a command names one.
    let actionIndex: UInt32
    let action: AgentChatAction
    let state: AgentPanelActionState
    let operationId: String?
    let canUndo: Bool
    let detail: String?
    /// What it acts on, as the core read it when the card arrived.
    let context: AgentPanelActionContext?

    var id: UInt32 { actionIndex }

    func line(naming people: [String: String]) -> String { action.line(naming: people, context: context) }
    var changes: [String] { action.changes(context: context) }
    var warnings: [String] { action.warnings(context: context) }
}

struct AgentPanelTurnStatus: Decodable {
    let turnId: String
    let workspace: AgentPanelWorkspace
    let state: AgentPanelTurnState
    let eventCursor: UInt64
    let startedAtUtcMs: Int64
    /// When it reached a terminal state. A finished turn's elapsed time is a
    /// fact about the past, fixed by the core.
    let completedAtUtcMs: Int64?
    let steps: [AgentPanelStep]
    let actions: [AgentPanelAction]
    let failure: AgentPanelTurnFailure?

    var isRunning: Bool { !state.isTerminal }

    /// When the core accepted the turn: the one instant every elapsed number
    /// on the working row counts from.
    var startedAt: Date { Date(timeIntervalSince1970: Double(startedAtUtcMs) / 1000) }

    /// How long the turn took, in milliseconds.
    func workedMs(_ now: Date) -> Int64 {
        max(0, (completedAtUtcMs ?? Self.milliseconds(now)) - startedAtUtcMs)
    }

    /// How long one step took, on the same axis.
    func workedMs(_ step: AgentPanelStep, _ now: Date) -> Int64 {
        max(0, (step.endedAfterMs ?? workedMs(now)) - step.startedAfterMs)
    }

    /// "Working for 12s" while it runs and "Worked for 1m 4s" once it is
    /// over: Aside's two tenses for the one line. Nil for a finished turn the
    /// core never timed, which has no honest number to show.
    func elapsed(_ now: Date) -> String? {
        tense.map { "\($0) \(Self.duration(workedMs(now)))" }
    }

    /// The same line said in full for VoiceOver: "Worked for 1 minute, 4 seconds".
    func spokenElapsed(_ now: Date) -> String? {
        tense.map { "\($0) \(Self.spoken(workedMs(now)))" }
    }

    private var tense: String? {
        if isRunning { return "Working for" }
        return completedAtUtcMs == nil ? nil : "Worked for"
    }

    /// What the working row says the turn is on. A step that bolds a phrase
    /// is naming what it is doing, the way a model's reasoning does in Aside,
    /// so the newest bold phrase is the title. Without one it is the plain
    /// word for where the turn has got to: "Thinking", "Queued", "Waiting for
    /// you".
    var headline: String {
        for step in steps.reversed() {
            guard let bold = step.label.matches(of: #/\*\*([^\n*]+)\*\*/#).last else { continue }
            let phrase = bold.output.1.trimmingCharacters(in: .whitespaces)
            return phrase.isEmpty ? state.label : phrase
        }
        return state.label
    }

    /// The wait message is a promise of the shell, never a relay timeout.
    func isStillWaiting(_ now: Date) -> Bool {
        steps.isEmpty
            && (state == .queued || state == .running)
            && workedMs(now) >= Self.stillWaitingAfterMs
    }

    static let stillWaitingAfterMs: Int64 = 30_000

    /// "12s", "1m 4s", "1h 2m". Whole seconds, floored: read on a clock that
    /// ticks on the turn's own second boundaries, a floored count moves by
    /// exactly one each tick, where a rounded one read at arbitrary moments
    /// shows a second twice and then skips the next.
    static func duration(_ milliseconds: Int64) -> String {
        let seconds = milliseconds / 1000
        if seconds < 60 { return "\(seconds)s" }
        if seconds < 3600 { return "\(seconds / 60)m \(seconds % 60)s" }
        return "\(seconds / 3600)h \(seconds % 3600 / 60)m"
    }

    /// The count `duration` shows, in words: "12 seconds", "1 minute, 4 seconds".
    static func spoken(_ milliseconds: Int64) -> String {
        Duration.seconds(milliseconds / 1000)
            .formatted(.units(allowed: [.hours, .minutes, .seconds], width: .wide))
    }

    /// An instant on the core's axis, in whole milliseconds since the epoch.
    /// Rounded, not truncated: a timeline entry is the start plus whole
    /// seconds, and the float it comes back as can land a hair short of the
    /// millisecond it is.
    private static func milliseconds(_ date: Date) -> Int64 {
        Int64((date.timeIntervalSince1970 * 1000).rounded())
    }
}

enum AgentPanelProposalState: String, Decodable {
    case pending, applied, undone, rejected

    var label: String {
        switch self {
        case .pending: "Not applied yet"
        case .applied: "Applied"
        case .undone: "Undone"
        case .rejected: "Not applied"
        }
    }
}

/// How much a settings change has to be asked about before it happens.
enum AgentPanelConfirmation: String, Decodable {
    case automatic, review, explicit
}

/// One setting a proposal would move: which one, and to what. The value is
/// kept because the card is where the reader decides, and a summary that
/// says "make it quieter" is not the same disclosure as "Audio volume: 0.3".
struct AgentPanelSettingChange: Decodable, Identifiable {
    let key: String
    private let target: Target

    private enum Target {
        case value(String)
        case microphoneID(String)
        case microphoneIDs([String])
    }

    var id: String { key }

    private enum Key: String, CodingKey { case key, value }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: Key.self)
        key = try container.decode(String.self, forKey: .key)
        switch key {
        case "microphone_favorite_order", "microphone_excluded_ids":
            target = .microphoneIDs(try container.decode([String].self, forKey: .value))
        case "microphone_id":
            target = .microphoneID(try container.decode(String.self, forKey: .value))
        default:
            target = .value(try Self.render(container))
        }
    }

    func line(microphoneNames: [String: String]) -> String {
        switch target {
        case .value(let value):
            return "\(Self.name(key)): \(value)"
        case .microphoneID(let id):
            let name = id == "default" ? String(localized: "System default") : microphoneNames[id] ?? id
            return String(localized: "Microphone: \(name)")
        case .microphoneIDs(let ids):
            let names = ids.map { microphoneNames[$0] ?? $0 }
            let list = names.isEmpty ? String(localized: "None") : names.formatted()
            if key == "microphone_favorite_order" {
                return String(localized: "Connected microphone favourites: \(list)")
            }
            return String(localized: "Connected microphones excluded: \(list)")
        }
    }

    private static func render(_ container: KeyedDecodingContainer<Key>) throws -> String {
        if let flag = try? container.decode(Bool.self, forKey: .value) {
            return flag ? "On" : "Off"
        }
        if let number = try? container.decode(Double.self, forKey: .value) {
            return number.formatted(.number.precision(.fractionLength(0...2)))
        }
        if let text = try? container.decode(String.self, forKey: .value) {
            return name(text)
        }
        let toggles = try container.decode([String: Bool].self, forKey: .value)
        return toggles.sorted { $0.key < $1.key }
            .map { "\(name($0.key)) \($0.value ? "on" : "off")" }
            .joined(separator: ", ")
    }

    /// `overlay_style` reads as "Overlay style"; an id that is not a word
    /// list, such as a device id, comes back as it was.
    private static func name(_ key: String) -> String {
        guard key.allSatisfy({ $0.isLetter || $0.isNumber || $0 == "_" }) else { return key }
        let words = key.split(separator: "_").map(String.init)
        guard let first = words.first else { return key }
        return ([first.capitalized] + words.dropFirst()).joined(separator: " ")
    }
}

struct AgentPanelProposal: Decodable {
    let proposalId: String
    let summary: String
    let rationale: String
    let actions: [AgentPanelSettingChange]
    let microphoneNames: [String: String]?
    let followUpQuestion: String?
    let sourceSettingsRevision: UInt64
    let confirmation: AgentPanelConfirmation
    let state: AgentPanelProposalState
    let receiptId: String?
    let appliedRevision: UInt64?

    /// Undo puts back the revision the apply produced, or the one it was
    /// built against when nothing has been applied yet.
    var undoRevision: UInt64 { appliedRevision ?? sourceSettingsRevision }
}

enum AgentChatRole: String, Decodable {
    case user, assistant
}

/// The terminal result remembered with an earlier question.
enum AgentChatOutcome: Decodable {
    case failure(AgentPanelTurnFailure)
    case canceled

    private enum Key: String, CodingKey { case kind, failure }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: Key.self)
        let kind = try container.decode(String.self, forKey: .kind)
        switch kind {
        case "failure":
            self = .failure(try container.decode(AgentPanelTurnFailure.self, forKey: .failure))
        case "canceled":
            self = .canceled
        default:
            throw DecodingError.dataCorruptedError(
                forKey: .kind, in: container, debugDescription: "unknown chat outcome \(kind)")
        }
    }
}

struct AgentChatTurn: Decodable {
    let role: AgentChatRole
    let message: String
    let outcome: AgentChatOutcome?
}

/// One row of the history menu: enough to choose by, and no transcript.
struct AgentChatConversationSummary: Decodable, Identifiable {
    let conversationId: String
    let title: String
    let updatedAtUtcMs: Int64
    let turns: [AgentChatTurn]?

    var id: String { conversationId }
}

struct AgentPanelStatus: Decodable {
    let invalidationId: UInt64
    let transcriptGeneration: String?
    let retainedTurns: Int?
    let stableTurns: Int?
    let relayStatus: AgentPanelRelayStatus
    let conversationId: String?
    var conversation: [AgentChatTurn]
    /// The last write of this conversation to disk did not land. What is on
    /// screen is whole; it is the next launch that would not have it.
    let unsaved: Bool
    /// An action's command answers with the turn alone, so the held status is
    /// patched at the one field that moved rather than re-read.
    var turn: AgentPanelTurnStatus?
    let proposal: AgentPanelProposal?
}

/// The reason a command refused, and the line the chat shows for it.
///
/// `unauthorized_window` is not here: it named a webview that asked from a
/// window it did not own, and the native shell is the only caller on this
/// socket.
enum AgentPanelCommandError: String, Decodable {
    case disabled, unpaired, offline
    case invalidConfiguration = "invalid_configuration"
    case secretUnavailable = "secret_unavailable"
    case untrustedResponse = "untrusted_response"
    case workspaceMismatch = "workspace_mismatch"
    case remoteRejected = "remote_rejected"
    case ownershipRejected = "ownership_rejected"
    case unknownConversation = "unknown_conversation"
    case invalidRequest = "invalid_request"
    case turnActive = "turn_active"
    case unknownTurn = "unknown_turn"
    case unknownProposal = "unknown_proposal"
    case unknownAction = "unknown_action"
    case actionFailed = "action_failed"
    case confirmationRequired = "confirmation_required"
    case staleProposal = "stale_proposal"
    case invalidProposal = "invalid_proposal"
    case invalidSetting = "invalid_setting"
    case notUndoable = "not_undoable"

    /// The ten pairing reasons are worded once, where the pairing screen
    /// keeps them. The rest share one sentence, as the React sheet did.
    var message: String {
        switch self {
        case .disabled: "The agent panel is off."
        case .unpaired: "No server is paired yet."
        case .offline: "The server didn't reply."
        case .invalidConfiguration: "That address or key is not one Sona will use."
        case .secretUnavailable: "This Mac's key could not be read."
        case .untrustedResponse: "The reply was not signed by the paired server."
        case .workspaceMismatch: "The reply did not match the question that was asked."
        case .remoteRejected: "The server refused the request."
        case .ownershipRejected: "The server replied for someone else."
        case .unknownConversation, .invalidRequest, .turnActive, .unknownTurn, .unknownProposal,
             .unknownAction, .actionFailed, .confirmationRequired, .staleProposal, .invalidProposal,
             .invalidSetting, .notUndoable:
            "Sona couldn't finish that answer."
        }
    }
}

struct AgentPanelPublicIdentity: Decodable {
    let keyId: String
    let publicKey: String
}

enum AgentPairingCommand: String, Decodable {
    case set = "set"
    case clear = "clear"
    case testConnection = "test_connection"
}

enum AgentPairingActor: String, Decodable {
    case user
}

/// What the panel is paired to, as the settings store holds it. The private
/// half of this Mac's identity is never here.
struct AgentPairingStatus: Decodable {
    let paired: Bool
    let relayUrl: String?
    let relayKeyId: String?
    let relayPublicKey: String?
    let lastSuccessfulConnectionAtUtcMs: Int64?
}

/// Proof that a pairing change happened: what was asked, by whom, when it
/// committed, and the state it left behind.
struct AgentPairingReceipt: Decodable {
    let schemaVersion: UInt32
    let receiptId: String
    let command: AgentPairingCommand
    let actor: AgentPairingActor
    let requestedAtUtcMs: Int64
    let committedAtUtcMs: Int64
    let pairing: AgentPairingStatus
}

/// The evidence one Ask turn carries, as `sona_query_pack` builds it.
struct ChatContextPack: Decodable {
    /// The pack itself, ready to ride as a turn's context.
    let pack: String
    /// Exactly the rows quoted in the pack. Their number is all the chat
    /// shows, so they stay as the core sent them.
    let sources: [JSONValue]
}

struct ChatSettings: SettingsProjection {
    static let relayKeys: Set<String> = [
        "agent_panel_enabled", "agent_panel_paired", "agent_panel_relay_url",
        "agent_panel_relay_key_id", "agent_panel_relay_public_key",
    ]
    static let settingsKeys = relayKeys.union([
        "agent_panel_last_successful_connection_at", "agent_panel_model_selection",
        "meeting_remote_intelligence_enabled", "app_language",
    ])

    let agentPanelEnabled: Bool?
    let agentPanelRelayUrl: String?
    let agentPanelRelayKeyId: String?
    let agentPanelRelayPublicKey: String?
    let agentPanelPaired: Bool?
    let agentPanelLastSuccessfulConnectionAt: Int64?
    let agentPanelModelSelection: AgentModelSelection?
    let meetingRemoteIntelligenceEnabled: Bool?
    /// The language the reader chose for the app, which is the language a
    /// turn asks to be answered in.
    let appLanguage: String?

    var isEnabled: Bool { agentPanelEnabled ?? true }
    var isPaired: Bool { agentPanelPaired ?? false }
    /// Whether matching quotes may leave this Mac.
    var allowsRemoteIntelligence: Bool { meetingRemoteIntelligenceEnabled ?? false }
    var relayUrl: String { agentPanelRelayUrl ?? "" }
    var relayKeyId: String { agentPanelRelayKeyId ?? "" }
    var relayPublicKey: String { agentPanelRelayPublicKey ?? "" }
    /// The core asks in this language too when it submits a turn itself.
    var language: String { appLanguage ?? "en" }

    /// The last successful *test*, which is the only thing that stamps it.
    var lastTested: Date? {
        agentPanelLastSuccessfulConnectionAt.map {
            Date(timeIntervalSince1970: Double($0) / 1000)
        }
    }
}

/// A row of the scrollback with an identity that survives a re-read: the same
/// role saying the same words twice is one exchange, not one row drawn twice,
/// so the occurrence count is part of the identity.
struct ChatRow: Identifiable {
    let id: String
    let turn: AgentChatTurn

    static func rows(_ conversation: [AgentChatTurn]) -> [ChatRow] {
        var occurrences: [String: Int] = [:]
        return conversation.map { turn in
            let identity = "\(turn.role.rawValue)\u{1F}\(turn.message)"
            let occurrence = occurrences[identity, default: 0]
            occurrences[identity] = occurrence + 1
            return ChatRow(id: "\(identity)\u{1F}\(occurrence)", turn: turn)
        }
    }
}

/// An answer that arrived while the chat was on screen: which row, and the
/// moment it landed. Only this row types itself out. Everything read back,
/// a conversation opened or the panel's first read, is history and is
/// simply there.
struct ChatLanding: Equatable {
    let rowId: String
    let at: Date

    /// The answer `next` adds to the chat `previous` was showing, when it is
    /// one: the conversation grew and ends on the assistant, and it is the
    /// same conversation or the turn that was running in it. A conversation
    /// that only gets its id with its first answer is still that turn's.
    static func between(_ previous: AgentPanelStatus?, _ next: AgentPanelStatus, at now: Date) -> ChatLanding? {
        guard let previous,
              next.conversation.count > previous.conversation.count,
              let last = ChatRow.rows(next.conversation).last,
              last.turn.role == .assistant
        else { return nil }
        let sameChat = next.conversationId != nil && next.conversationId == previous.conversationId
        let ownTurn = previous.turn?.isRunning == true && previous.turn?.turnId == next.turn?.turnId
        guard sameChat || ownTurn else { return nil }
        return ChatLanding(rowId: last.id, at: now)
    }
}

/// One message as alternating prose and `sona://` addresses, in the order it
/// was written.
///
/// An answer worth reading cites where it came from, and the pack it was
/// given is nothing but quotes with `sona://` addresses beside them. Left as
/// text they are unclickable noise; split out here they are the one gesture
/// that turns an answer back into the meeting it came from.
enum ChatSegment {
    case text(String)
    case link(String)

    static func scan(_ message: String) -> [ChatSegment] {
        var segments: [ChatSegment] = []
        /// Where the prose that has not been emitted yet begins.
        var prose = message.startIndex
        var search = message.startIndex
        while let found = message.range(of: scheme, range: search..<message.endIndex) {
            var end = found.upperBound
            while end < message.endIndex, !message[end].isWhitespace, !stops.contains(message[end]) {
                end = message.index(after: end)
            }
            /* Trailing sentence punctuation is trimmed after the fact rather
             * than excluded: a `?` can legitimately open a query string,
             * while a `.` at the end of a sentence never belongs to the
             * address. */
            while end > found.upperBound, trailing.contains(message[message.index(before: end)]) {
                end = message.index(before: end)
            }
            if end == found.upperBound {
                // The bare scheme addresses nothing, so it stays in the prose.
                search = found.upperBound
                continue
            }
            if found.lowerBound > prose {
                segments.append(.text(String(message[prose..<found.lowerBound])))
            }
            segments.append(.link(String(message[found.lowerBound..<end])))
            prose = end
            search = end
        }
        if prose < message.endIndex {
            segments.append(.text(String(message[prose...])))
        }
        return segments
    }

    private static let scheme = "sona://"
    private static let stops: Set<Character> = ["<", ">", "\"", "'", "`", ")", "]"]
    private static let trailing: Set<Character> = [".", ",", ";", ":", "!", "?"]
}
