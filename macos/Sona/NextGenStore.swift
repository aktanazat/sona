import AppKit
import AVFoundation
import Foundation
import Observation
import SwiftUI

// MARK: - Payloads

struct AgentBriefNote: Codable, Identifiable, Equatable, Sendable {
    let id: String
    let kind: String
    let text: String
    let updatedAtMs: Int64
}

struct AgentBriefStats: Codable, Equatable, Sendable {
    let focusCount: UInt32
    let overdueCount: UInt32
    let dueTodayCount: UInt32
    let waitingOnCount: UInt32
    let activeProjects: UInt32
    let activeAgents: UInt32
    let recentMeetings: UInt32
}

struct AgentBriefPayload: Codable, Equatable, Sendable {
    let generatedAtMs: Int64
    let day: String
    let theme: String?
    let markdown: String
    let spokenScript: String
    let filePath: String?
    let notes: [AgentBriefNote]
    let stats: AgentBriefStats
}

struct ReconcileMatch: Codable, Identifiable, Equatable, Sendable {
    var id: String { sourceKey }
    let sourceKey: String
    let channel: String
    let taskId: String
    let taskNumber: Int64
    let taskTitle: String
    let proposedAction: String
    let evidence: String
    let summary: String
    let applied: Bool
}

struct ReconcileChannelStatus: Codable, Identifiable, Equatable, Sendable {
    var id: String { channel }
    let channel: String
    let status: String
    let detail: String
}

struct ReconcileReportPayload: Codable, Equatable, Sendable {
    let appliedMode: Bool
    let examinedTasks: UInt32
    let matches: [ReconcileMatch]
    let channels: [ReconcileChannelStatus]
}

struct GuidedDiffFile: Codable, Identifiable, Equatable, Sendable {
    var id: String { path }
    let path: String
    let category: String
    let additions: UInt32
    let deletions: UInt32
}

struct PromiseCheck: Codable, Identifiable, Equatable, Sendable {
    var id: String { "\(status)-\(requirement)" }
    let requirement: String
    let status: String
    let evidence: String
    let sourceQuote: String?
}

struct TaskDiffReviewPayload: Codable, Equatable, Sendable {
    let taskId: String
    let taskNumber: Int64
    let taskTitle: String
    let repoPath: String
    let summary: String
    let coreFiles: [GuidedDiffFile]
    let secondaryFiles: [GuidedDiffFile]
    let checks: [PromiseCheck]
    let risks: [String]
    let meetingQuotesUsed: UInt32
    let postedCommentId: String?
}

struct SignalQuote: Codable, Identifiable, Equatable, Sendable {
    var id: String { "\(meetingId)-\(atMs)-\(quote.prefix(24))" }
    let meetingId: String
    let meetingTitle: String
    let quote: String
    let kind: String
    let atMs: Int64
    let link: String
}

struct SignalCluster: Codable, Identifiable, Equatable, Sendable {
    let id: String
    let topic: String
    let occurrences: UInt32
    let distinctMeetings: UInt32
    let keywords: [String]
    let quotes: [SignalQuote]
}

struct SignalsReportPayload: Codable, Equatable, Sendable {
    let days: UInt32
    let meetingsScanned: UInt32
    let clusters: [SignalCluster]
}

struct ObjectFieldDef: Codable, Identifiable, Equatable, Sendable {
    var id: String { key }
    let key: String
    let label: String
    let kind: String
}

struct ObjectTypePayload: Codable, Identifiable, Equatable, Sendable {
    let id: String
    let name: String
    let icon: String
    let fields: [ObjectFieldDef]
    let folderId: String?
    let recordCount: UInt32
    let updatedAtMs: Int64
}

struct CellProvenance: Codable, Equatable, Sendable {
    let meetingId: String
    let quote: String
    let updatedAtMs: Int64
}

struct ObjectRecordPayload: Codable, Identifiable, Equatable, Sendable {
    let id: String
    let typeId: String
    let title: String
    let personId: String?
    let projectId: String?
    let values: [String: String]
    let provenance: [String: CellProvenance]
    let updatedAtMs: Int64
}

struct ThemeMatchedTask: Codable, Identifiable, Equatable, Sendable {
    let id: String
    let number: Int64
    let title: String
    let status: String
    let priority: Int64
    let projectName: String?
    let ownerName: String?
    let score: UInt32
}

struct DailyThemePlanPayload: Codable, Equatable, Sendable {
    let day: String
    let theme: String
    let matchedTasks: [ThemeMatchedTask]
}

struct ViewActionResultPayload: Codable, Equatable, Sendable {
    let prompt: String
    let taskCount: UInt32
    let answer: String
    let matchingHandles: [String]
}

struct AutomationBacktestRow: Codable, Identifiable, Equatable, Sendable {
    var id: String { meetingId }
    let meetingId: String
    let meetingTitle: String
    let matchedTrigger: Bool
    let preview: String
}

struct AutomationBacktestPayload: Codable, Equatable, Sendable {
    let automationId: String
    let automationName: String
    let prompt: String
    let examined: UInt32
    let matched: UInt32
    let rows: [AutomationBacktestRow]
}

struct InlineAgentResultPayload: Codable, Equatable, Sendable {
    let agent: String
    let instruction: String
    let output: String
    let durationMs: UInt64
}

struct WrapCheckItem: Codable, Identifiable, Equatable, Sendable {
    let id: String
    let kind: String
    let personName: String?
    let text: String
    let handle: String?
    let discussed: Bool
}

struct MeetingWrapCheckPayload: Codable, Equatable, Sendable {
    let sessionId: String
    let shouldNudge: Bool
    let reason: String
    let minutesRemaining: Int64?
    let closingCueHeard: Bool
    let unasked: [WrapCheckItem]
    let discussedCount: UInt32
}

struct MeetingLateCatchupPayload: Codable, Equatable, Sendable {
    let sessionId: String
    let minutesCovered: UInt32
    let lineCount: UInt32
    let bullets: [String]
    let speakers: [String]
}

// MARK: - Local Commute Audio Brief Speaker

@MainActor
@Observable
final class AudioBriefSpeaker: NSObject, AVSpeechSynthesizerDelegate {
    private(set) var speaking = false
    private(set) var paused = false
    var rate: Float = AVSpeechUtteranceDefaultSpeechRate

    @ObservationIgnored private let synth = AVSpeechSynthesizer()

    override init() {
        super.init()
        synth.delegate = self
    }

    func play(_ text: String) {
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }
        if synth.isPaused {
            synth.continueSpeaking()
            paused = false
            speaking = true
            return
        }
        synth.stopSpeaking(at: .immediate)
        let utterance = AVSpeechUtterance(string: trimmed)
        utterance.rate = rate
        // Prefer Apple's highest-quality local Enhanced/Premium English voice.
        let voices = AVSpeechSynthesisVoice.speechVoices().filter { $0.language.hasPrefix("en") }
        utterance.voice =
            voices.first { $0.quality == .premium }
            ?? voices.first { $0.quality == .enhanced }
            ?? AVSpeechSynthesisVoice(language: "en-US")
        speaking = true
        paused = false
        synth.speak(utterance)
    }

    func togglePause() {
        if synth.isPaused {
            synth.continueSpeaking()
            paused = false
        } else if synth.isSpeaking {
            synth.pauseSpeaking(at: .word)
            paused = true
        }
    }

    func stop() {
        synth.stopSpeaking(at: .immediate)
        speaking = false
        paused = false
    }

    nonisolated func speechSynthesizer(_ synthesizer: AVSpeechSynthesizer, didFinish utterance: AVSpeechUtterance) {
        Task { @MainActor in
            self.speaking = false
            self.paused = false
        }
    }

    nonisolated func speechSynthesizer(_ synthesizer: AVSpeechSynthesizer, didCancel utterance: AVSpeechUtterance) {
        Task { @MainActor in
            self.speaking = false
            self.paused = false
        }
    }
}

// MARK: - NextGenStore

@MainActor
@Observable
final class NextGenStore {
    private(set) var brief: AgentBriefPayload?
    private(set) var themePlan: DailyThemePlanPayload?
    private(set) var reconcileReport: ReconcileReportPayload?
    private(set) var signals: SignalsReportPayload?
    private(set) var objectTypes: [ObjectTypePayload] = []
    private(set) var recordsByType: [String: [ObjectRecordPayload]] = [:]
    private(set) var diffReviewByTask: [String: TaskDiffReviewPayload] = [:]
    private(set) var viewActionResult: ViewActionResultPayload?
    private(set) var backtestByLoop: [String: AutomationBacktestPayload] = [:]
    private(set) var inlineAgentResult: InlineAgentResultPayload?
    private(set) var wrapCheck: MeetingWrapCheckPayload?
    private(set) var lateCatchup: MeetingLateCatchupPayload?
    private(set) var reflowSummary: String?

    private(set) var busyKey: String?
    private(set) var error: String?

    let speaker = AudioBriefSpeaker()

    @ObservationIgnored private let core: Core

    init(core: Core) {
        self.core = core
    }

    func loadBrief(writeDisk: Bool = true) async {
        busyKey = "brief"
        error = nil
        defer { if busyKey == "brief" { busyKey = nil } }
        do {
            struct Args: Encodable { let writeDisk: Bool }
            brief = try await core.request("work_agent_brief", Args(writeDisk: writeDisk))
        } catch {
            self.error = error.localizedDescription
        }
    }

    func saveBriefNote(kind: String, text: String) async {
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }
        do {
            struct Args: Encodable { let id: String?; let kind: String; let text: String }
            let _: AgentBriefNote = try await core.request(
                "work_agent_brief_note_save", Args(id: nil, kind: kind, text: trimmed))
            await loadBrief(writeDisk: true)
        } catch {
            self.error = error.localizedDescription
        }
    }

    func deleteBriefNote(id: String) async {
        do {
            struct Args: Encodable { let id: String }
            let _: Bool = try await core.request("work_agent_brief_note_delete", Args(id: id))
            await loadBrief(writeDisk: true)
        } catch {
            self.error = error.localizedDescription
        }
    }

    func loadOrSetTheme(_ text: String?) async {
        busyKey = "theme"
        error = nil
        defer { if busyKey == "theme" { busyKey = nil } }
        do {
            struct Args: Encodable { let theme: String?; let day: String? }
            themePlan = try await core.request("work_day_theme", Args(theme: text, day: nil))
        } catch {
            self.error = error.localizedDescription
        }
    }

    func runReconcile(apply: Bool = false, repoPath: String? = nil) async {
        busyKey = "reconcile"
        error = nil
        defer { if busyKey == "reconcile" { busyKey = nil } }
        do {
            struct Args: Encodable {
                let apply: Bool
                let repoPath: String?
                let channels: [String]?
            }
            reconcileReport = try await core.request(
                "work_reconcile", Args(apply: apply, repoPath: repoPath, channels: nil))
        } catch {
            self.error = error.localizedDescription
        }
    }

    func runTaskReview(taskId: String, repoPath: String? = nil, postComment: Bool = false) async {
        busyKey = "review-\(taskId)"
        error = nil
        defer { if busyKey == "review-\(taskId)" { busyKey = nil } }
        do {
            struct Args: Encodable {
                let taskId: String
                let repoPath: String?
                let baseRef: String?
                let prRef: String?
                let postComment: Bool
            }
            let review: TaskDiffReviewPayload = try await core.request(
                "work_task_review",
                Args(
                    taskId: taskId,
                    repoPath: repoPath,
                    baseRef: nil,
                    prRef: nil,
                    postComment: postComment))
            diffReviewByTask[taskId] = review
        } catch {
            self.error = error.localizedDescription
        }
    }

    func loadSignals(days: UInt32 = 30) async {
        busyKey = "signals"
        error = nil
        defer { if busyKey == "signals" { busyKey = nil } }
        do {
            struct Args: Encodable { let days: UInt32; let folder: String? }
            signals = try await core.request("work_signals", Args(days: days, folder: nil))
        } catch {
            self.error = error.localizedDescription
        }
    }

    func loadSchemas() async {
        do {
            objectTypes = try await core.request("work_schema_list")
            if let first = objectTypes.first {
                await loadSchemaRecords(typeId: first.id)
            }
        } catch {
            self.error = error.localizedDescription
        }
    }

    func saveSchema(name: String, fields: [ObjectFieldDef]) async {
        do {
            struct Args: Encodable {
                let id: String?
                let name: String
                let icon: String?
                let fields: [ObjectFieldDef]
                let folderId: String?
            }
            let created: ObjectTypePayload = try await core.request(
                "work_schema_save",
                Args(id: nil, name: name, icon: "tablecells", fields: fields, folderId: nil))
            await loadSchemas()
            await loadSchemaRecords(typeId: created.id)
        } catch {
            self.error = error.localizedDescription
        }
    }

    func loadSchemaRecords(typeId: String) async {
        do {
            struct Args: Encodable { let typeId: String }
            recordsByType[typeId] = try await core.request(
                "work_schema_records", Args(typeId: typeId))
        } catch {
            self.error = error.localizedDescription
        }
    }

    func saveSchemaRecord(typeId: String, title: String, values: [String: String]) async {
        do {
            struct Args: Encodable {
                let id: String?
                let typeId: String
                let title: String
                let personId: String?
                let projectId: String?
                let values: [String: String]
                let provenance: [String: CellProvenance]?
            }
            let _: ObjectRecordPayload = try await core.request(
                "work_schema_record_save",
                Args(
                    id: nil,
                    typeId: typeId,
                    title: title,
                    personId: nil,
                    projectId: nil,
                    values: values,
                    provenance: nil))
            await loadSchemaRecords(typeId: typeId)
            await loadSchemas()
        } catch {
            self.error = error.localizedDescription
        }
    }

    func actOnView(taskIds: [String], prompt: String) async {
        busyKey = "view-act"
        error = nil
        defer { if busyKey == "view-act" { busyKey = nil } }
        do {
            struct Args: Encodable { let taskIds: [String]; let prompt: String }
            viewActionResult = try await core.request(
                "work_view_act", Args(taskIds: taskIds, prompt: prompt))
        } catch {
            self.error = error.localizedDescription
        }
    }

    func backtestAutomation(id: String, last: UInt32 = 5) async {
        busyKey = "backtest-\(id)"
        error = nil
        defer { if busyKey == "backtest-\(id)" { busyKey = nil } }
        do {
            struct Args: Encodable { let automationId: String; let last: UInt32 }
            backtestByLoop[id] = try await core.request(
                "work_automation_test", Args(automationId: id, last: last))
        } catch {
            self.error = error.localizedDescription
        }
    }

    func runInlineAgent(agent: String, instruction: String, noteContext: String) async {
        busyKey = "inline-agent"
        error = nil
        defer { if busyKey == "inline-agent" { busyKey = nil } }
        do {
            struct Args: Encodable {
                let agent: String
                let instruction: String
                let noteContext: String
            }
            inlineAgentResult = try await core.request(
                "work_inline_agent_run",
                Args(agent: agent, instruction: instruction, noteContext: noteContext))
        } catch {
            self.error = error.localizedDescription
        }
    }

    func clearInlineResult() {
        inlineAgentResult = nil
    }

    func checkWrap(sessionId: String) async {
        busyKey = "wrap-\(sessionId)"
        defer { if busyKey == "wrap-\(sessionId)" { busyKey = nil } }
        do {
            struct Args: Encodable { let sessionId: String }
            wrapCheck = try await core.request("meeting_wrap_check", Args(sessionId: sessionId))
        } catch {
            self.error = error.localizedDescription
        }
    }

    func loadLateCatchup(sessionId: String, minutes: UInt32 = 10) async {
        busyKey = "catchup-\(sessionId)"
        defer { if busyKey == "catchup-\(sessionId)" { busyKey = nil } }
        do {
            struct Args: Encodable { let sessionId: String; let minutes: UInt32 }
            lateCatchup = try await core.request(
                "meeting_late_catchup", Args(sessionId: sessionId, minutes: minutes))
        } catch {
            self.error = error.localizedDescription
        }
    }

    func splitRecording(sessionId: String, revision: Int, newTitle: String? = nil) async {
        busyKey = "split-\(sessionId)"
        error = nil
        defer { if busyKey == "split-\(sessionId)" { busyKey = nil } }
        do {
            struct Req: Encodable {
                let operationId: String
                let sessionId: String
                let expectedRevision: UInt64
            }
            struct Args: Encodable {
                let request: Req
                let newTitle: String?
            }
            let _: JSONValue = try await core.request(
                "meeting_split_recording",
                Args(
                    request: Req(
                        operationId: UUID().uuidString,
                        sessionId: sessionId,
                        expectedRevision: UInt64(max(0, revision))),
                    newTitle: newTitle))
        } catch {
            self.error = error.localizedDescription
        }
    }

    func reflowBlocks(dryRun: Bool = false) async {
        busyKey = "reflow"
        error = nil
        defer { if busyKey == "reflow" { busyKey = nil } }
        do {
            struct Args: Encodable { let dryRun: Bool }
            struct ReflowItem: Decodable { let taskId: String }
            struct ReflowResult: Decodable {
                let moved: [ReflowItem]
                let unplaced: [String]
                let dryRun: Bool
            }
            let res: ReflowResult = try await core.request(
                "work_blocks_reflow", Args(dryRun: dryRun))
            if res.moved.isEmpty && res.unplaced.isEmpty {
                reflowSummary = "No stale blocks to reflow."
            } else {
                let verb = res.dryRun ? "Would move" : "Reflowed"
                reflowSummary = "\(verb) \(res.moved.count) block(s)\(res.unplaced.isEmpty ? "" : ", \(res.unplaced.count) unplaced")."
            }
        } catch {
            self.error = error.localizedDescription
        }
    }
}
