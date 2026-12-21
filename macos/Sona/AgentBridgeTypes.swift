import Foundation

/// The coding-agent bridge's shapes, as `src-tauri/src/agent_bridge.rs` and
/// `src-tauri/src/settings.rs` serialize them. Snake_case arrives as camelCase
/// through `Core.decoder`; enum values are the wire strings themselves.

extension CoreEvent {
    /// The bridge's own heartbeat: `{"status": AgentBridgeStatus}`. The core
    /// sends it whenever the runtime, a session, a request or the queue moved.
    static let agentBridgeUpdate = "agent-bridge-update-event"
}

enum AgentBridgeAgent: String, Decodable, CaseIterable, Hashable, Sendable {
    case claude
    case codex
    case grok
    case omp
    case opencode

    var label: String {
        switch self {
        case .claude: "Claude"
        case .codex: "Codex"
        case .grok: "Grok"
        case .omp: "OMP"
        case .opencode: "OpenCode"
        }
    }

    /// What Sona may do with this agent, which is the one thing the name
    /// cannot carry.
    var detail: String {
        switch self {
        case .claude: "Observe Claude sessions, and reply where Sona supports it."
        case .codex: "Observe Codex sessions, answer approval requests, and reply when a turn ends."
        case .grok: "Observe Grok sessions, answer tool requests, and reply when a turn ends."
        case .omp: "Observe OMP sessions and approval requests. Sona can reply only when an OMP session stops."
        case .opencode: "Reply to OpenCode, answer questions and approve requests once."
        }
    }
}

/// Why the bridge is or is not answering right now.
enum AgentBridgeDiagnostic: String, Decodable, Hashable, Sendable {
    case disabled
    case runtimeUnavailable = "runtime_unavailable"
    case interactiveUnsupported = "interactive_unsupported"
    case appLockHeld = "app_lock_held"
    case active

    var label: String {
        switch self {
        case .disabled: "Disabled"
        case .runtimeUnavailable: "Not running"
        case .interactiveUnsupported: "Replies aren't available"
        case .appLockHeld: "Another Sona instance is active"
        case .active: "Active"
        }
    }
}

struct AgentBridgeStatus: Decodable, Sendable {
    let running: Bool
    let diagnostic: AgentBridgeDiagnostic
    let policyGeneration: UInt64
    let observedSessions: Int
    let pendingMessages: Int
    /// Advances on every change the console lists, so a request landing in
    /// a session already shown still reaches the screen.
    let revision: UInt64
}

/// One agent session the hook has reported. The project is a hash: the bridge
/// never hands the shell a folder path.
struct AgentBridgeObservedSession: Decodable, Identifiable, Sendable {
    let id: String
    let agent: AgentBridgeAgent
    let canonicalProjectHash: String
    let sessionGeneration: UInt64
    let policyGeneration: UInt64
    let lastSeenAtMs: UInt64
    let voiceEnabled: Bool
    let acceptsReply: Bool
    /// The task the session works on, as the agent named it: "S-12" or the
    /// task's id.
    let task: String?

    var lastSeen: Date { Date(timeIntervalSince1970: TimeInterval(lastSeenAtMs) / 1000) }
}

enum AgentBridgeRequestKind: String, Decodable, Sendable {
    case sessionStart = "session_start"
    case userPromptSubmit = "user_prompt_submit"
    case permissionRequest = "permission_request"
    case preToolUse = "pre_tool_use"
    case postToolUse = "post_tool_use"
    case stop
    case notification
    case inputRequest = "input_request"

    var label: String {
        switch self {
        case .sessionStart: "Session started"
        case .userPromptSubmit: "Prompt submitted"
        case .permissionRequest: "Permission request"
        case .preToolUse: "Before tool use"
        case .postToolUse: "After tool use"
        case .stop: "Stop"
        case .notification: "Notification"
        case .inputRequest: "Ready for your reply"
        }
    }

    /// The two kinds a permission rule can answer; the core refuses the rest.
    var isPermission: Bool { self == .permissionRequest || self == .preToolUse }
}

enum AgentBridgeRequestState: String, Decodable, Sendable {
    case observed
    case withdrawing
    case withdrawalFailed = "withdrawal_failed"
    case responded
    case delivered
    case dismissed
    case expired
}

struct AgentBridgeQuestionOption: Decodable, Sendable {
    let label: String
    let description: String?
}

struct AgentBridgeQuestion: Decodable, Sendable {
    let header: String
    let question: String
    let options: [AgentBridgeQuestionOption]
    let multiSelect: Bool
    let custom: Bool
    let required: Bool
}

/// One hook invocation the bridge saw, and whether it is still holding its
/// agent open for an answer.
struct AgentBridgeObservedRequest: Decodable, Identifiable, Sendable {
    let id: String
    let sessionId: String
    let agent: AgentBridgeAgent
    let kind: AgentBridgeRequestKind
    let toolName: String?
    /// What the tool is about to do: a shell command verbatim, any other
    /// input as compact JSON, cut to one screenful by the core.
    let toolInputPreview: String?
    let permissionMode: String?
    let expiresAtMs: UInt64
    let state: AgentBridgeRequestState
    /// The core's own answer to "can this be replied to", so the console and
    /// the responder never disagree about which invocations are waiting.
    let awaitingResponse: Bool
    let message: String?
    let questions: [AgentBridgeQuestion]?

    var expiresAt: Date { Date(timeIntervalSince1970: TimeInterval(expiresAtMs) / 1000) }

    var isOpen: Bool { state == .observed }

    var stateLabel: String {
        switch state {
        case .observed: awaitingResponse ? "Waiting for you" : "Observed"
        case .withdrawing: "Closing request"
        case .withdrawalFailed: "Couldn't close request"
        case .responded: agent == .opencode ? "Waiting for OpenCode" : "Answered"
        case .delivered: "Sent"
        case .dismissed: "No longer waiting"
        case .expired: "Expired"
        }
    }

    var isQuestion: Bool { questions?.isEmpty == false }

    func canAnswerQuestions(interactiveReady: Bool) -> Bool {
        interactiveReady && isOpen && isQuestion && awaitingResponse
    }

    /// Allow and Deny appear only when an answer will actually reach the
    /// agent: the bridge is live, the row is open, the kind takes a rule, and
    /// the hook is still waiting.
    func canRespond(interactiveReady: Bool) -> Bool {
        interactiveReady && isOpen && !isQuestion && kind.isPermission && awaitingResponse
    }

    /// The hook already returned, so Sona can only watch this one.
    var observeOnly: Bool { isOpen && kind.isPermission && !awaitingResponse }

    var headline: String {
        if isQuestion { return "\(agent.label) · Questions" }
        let head = "\(agent.label) · \(kind.label)"
        guard let toolName, !toolName.isEmpty else { return head }
        return "\(head) · \(toolName)"
    }
}

enum AgentBridgePendingState: String, Decodable, Sendable {
    case held
    case responseWritten = "response_written"
    case emitted
    case copyOnly = "copy_only"
    case cancelled

    var label: String {
        switch self {
        case .held: "Waiting until the agent stops"
        case .responseWritten: "Reply written"
        case .emitted: "Sent"
        case .copyOnly: "Copy-only"
        case .cancelled: "Cancelled"
        }
    }
}

/// A reply waiting on a confirmation. The text is held in the core's memory
/// only: confirming sends back the exact words that were previewed.
struct AgentBridgePendingMessage: Decodable, Identifiable, Equatable, Sendable {
    let id: String
    let agent: AgentBridgeAgent
    let sessionId: String
    let text: String
    let expiresAtMs: UInt64
    let state: AgentBridgePendingState
    let confirmed: Bool

    var expiresAt: Date { Date(timeIntervalSince1970: TimeInterval(expiresAtMs) / 1000) }

    var canConfirm: Bool { state == .held && !confirmed }

    var canCancel: Bool { state == .held || state == .copyOnly }

    /// What is true of this reply now, not what to do about it.
    var stateLabel: String {
        if agent == .opencode {
            switch state {
            case .held: return confirmed ? "Waiting to send" : "Review your reply"
            case .responseWritten: return "Waiting for OpenCode"
            case .emitted, .copyOnly, .cancelled: return state.label
            }
        }
        return state == .held && confirmed ? "Will send when the agent stops" : state.label
    }
}

enum AgentBridgePermissionDecision: String, Decodable, Sendable {
    case allow
    case deny

    var label: String { self == .allow ? "Allow" : "Deny" }
}

/// One exact rule: this tool, with this input, in this project. The core
/// hashes the input itself, so a rule can never be widened from here.
struct AgentBridgePermissionRule: Decodable, Identifiable, Sendable {
    let id: String
    let agent: AgentBridgeAgent
    let canonicalProjectHash: String
    let toolName: String
    let permissionMode: String?
    let toolInputHash: String
    let decision: AgentBridgePermissionDecision
    let userCreated: Bool?
}

/// A project the agents may act in, as a hash of its canonical path.
struct AgentBridgeProjectScope: Decodable, Identifiable, Sendable {
    let canonicalProjectHash: String

    var id: String { canonicalProjectHash }
}

/// The persisted bridge policy: switches, authorized projects, exact rules.
/// No user text and no provider payloads ever land here.
struct AgentBridgeSettings: Decodable, Sendable {
    let masterEnabled: Bool
    let claudeEnabled: Bool
    let codexEnabled: Bool
    let grokEnabled: Bool
    let ompEnabled: Bool
    let opencodeEnabled: Bool
    let policyGeneration: UInt64?
    let allowedProjects: [AgentBridgeProjectScope]
    let permissionRules: [AgentBridgePermissionRule]

    /// What the console shows before the first read answers.
    static let empty = AgentBridgeSettings(
        masterEnabled: false, claudeEnabled: false, codexEnabled: false, grokEnabled: false,
        ompEnabled: false, opencodeEnabled: false, policyGeneration: nil, allowedProjects: [], permissionRules: [])

    func isEnabled(_ agent: AgentBridgeAgent) -> Bool {
        switch agent {
        case .claude: claudeEnabled
        case .codex: codexEnabled
        case .grok: grokEnabled
        case .omp: ompEnabled
        case .opencode: opencodeEnabled
        }
    }
}

/// The payload of `agent-bridge-update-event`.
struct AgentBridgeUpdate: Decodable, Sendable {
    let status: AgentBridgeStatus
}

/// Whether changes to tasks land at once or wait for the user: one setting
/// for agents, one for Sona's own suggestions.
enum WorkAutonomy: String, Codable, CaseIterable, Hashable, Sendable {
    case suggest, tiered, apply

    var label: String {
        switch self {
        case .suggest: "Suggest"
        case .tiered: "Tiered"
        case .apply: "Apply"
        }
    }
}

struct AgentBridgeAppSettings: SettingsProjection, Sendable {
    static let settingsKeys: Set<String> = [
        "agent_bridge", "work_agent_changes", "work_sona_changes", "work_close_parents",
        "work_close_subtasks", "work_start_parent", "work_digest_enabled", "work_digest_day",
        "work_auto_close_stale_days", "work_auto_archive_days", "work_triage_auto_apply",
    ]

    let agentBridge: AgentBridgeSettings?
    let workAgentChanges: WorkAutonomy?
    let workSonaChanges: WorkAutonomy?
    let workCloseParents: Bool?
    let workCloseSubtasks: Bool?
    let workStartParent: Bool?
    let workDigestEnabled: Bool?
    let workDigestDay: DigestDay?
    let workAutoCloseStaleDays: Int?
    let workAutoArchiveDays: Int?
    let workTriageAutoApply: [WorkAutoField]?
}

/// How this slice draws what the bridge hands it.
enum AgentBridgeFormat {
    /// Clock time to the second, the resolution a request's expiry is read at.
    static let expiry: DateFormatter = {
        let formatter = DateFormatter()
        formatter.dateFormat = "HH:mm:ss"
        return formatter
    }()

    /// An opaque id where only a name is needed, as in a menu of sessions.
    static func short(_ id: String) -> String {
        id.count <= 14 ? id : "\(id.prefix(12))…"
    }
}

/// One outside MCP server listed in Settings > Agents. Tokens stay in Keychain.
struct AgentMcpServerSummary: Decodable, Identifiable, Equatable, Sendable {
    let id: String
    let name: String
    let url: String
    let hasToken: Bool
}

/// One tool an outside MCP server marks read-only. Talk to Sona may ask to
/// call it only once it is switched on here.
struct AgentMcpToolSummary: Decodable, Identifiable, Equatable, Sendable {
    let name: String
    let description: String
    var enabled: Bool

    var id: String { name }
}

/// The standing guidance text: what every agent task and Talk to Sona answer is told to follow.
struct AgentGuidance: Decodable {
    let text: String
}
