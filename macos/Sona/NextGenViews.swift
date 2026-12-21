import AppKit
import SwiftUI

// MARK: - Home: Daily Theme, Commute Audio Brief, Loop Closure, Signals & Co-Execution

struct HomeNextGenStrip: View {
    @Environment(AppModel.self) private var model
    @State private var themeText = ""
    @State private var showingSignals = false
    @State private var showingBrief = false
    @State private var showingReconcile = false

    private var store: NextGenStore { model.nextGen }

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 8) {
                Image(systemName: "sparkles")
                    .font(.system(size: 12, weight: .semibold))
                    .foregroundStyle(Theme.accent)
                TextField("Today's theme", text: $themeText)
                    .textFieldStyle(.plain)
                    .font(.system(size: 13))
                    .onSubmit {
                        Task { await store.loadOrSetTheme(themeText) }
                    }
                if !themeText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                    Button("Match") {
                        Task { await store.loadOrSetTheme(themeText) }
                    }
                    .buttonStyle(QuietButton(compact: true))
                }
                Spacer(minLength: 4)
                audioBriefControls
                Button("Brief") {
                    showingBrief = true
                    if store.brief == nil { Task { await store.loadBrief(writeDisk: true) } }
                }
                .buttonStyle(QuietButton(compact: true))
                Button("Loop closure") {
                    showingReconcile = true
                    Task { await store.runReconcile(apply: false) }
                }
                .buttonStyle(QuietButton(compact: true))
                Button("Reflow") {
                    Task { await store.reflowBlocks(dryRun: false) }
                }
                .buttonStyle(QuietButton(compact: true))
                .disabled(store.busyKey == "reflow")
                .help("Reflow stale calendar work blocks into free slots")
                Button("Signals & Tables") {
                    showingSignals = true
                    Task {
                        async let s: Void = store.loadSignals(days: 30)
                        async let t: Void = store.loadSchemas()
                        _ = await (s, t)
                    }
                }
                .buttonStyle(QuietButton(compact: true))
            }

            if let plan = store.themePlan, !plan.matchedTasks.isEmpty {
                ScrollView(.horizontal, showsIndicators: false) {
                    HStack(spacing: 6) {
                        ForEach(plan.matchedTasks.prefix(6)) { task in
                            Button {
                                model.openTask(task.id)
                            } label: {
                                HStack(spacing: 4) {
                                    Text("S-\(task.number)")
                                        .font(.system(size: 11, weight: .semibold, design: .monospaced))
                                        .foregroundStyle(Theme.accent)
                                    Text(task.title)
                                        .font(.system(size: 11))
                                        .lineLimit(1)
                                }
                                .padding(.horizontal, 8)
                                .padding(.vertical, 4)
                                .background(Theme.surface, in: Capsule())
                                .overlay(Capsule().strokeBorder(Theme.border, lineWidth: 1))
                            }
                            .buttonStyle(.plain)
                        }
                    }
                }
            }

            if !model.agents.sessions.isEmpty {
                HStack(spacing: 8) {
                    Text("Agents").metaText(Theme.inkSecondary)
                    ScrollView(.horizontal, showsIndicators: false) {
                        HStack(spacing: 6) {
                            ForEach(model.agents.sessions.prefix(5)) { session in
                                let waitingCount = model.agents.requests.filter {
                                    $0.sessionId == session.id && $0.isOpen && $0.awaitingResponse
                                }.count
                                HStack(spacing: 5) {
                                    Text(session.agent.label)
                                        .font(.system(size: 11, weight: .semibold))
                                    if let taskLabel = session.task, !taskLabel.isEmpty {
                                        Text(taskLabel)
                                            .font(.system(size: 11))
                                            .foregroundStyle(Theme.inkSecondary)
                                            .lineLimit(1)
                                    }
                                    if waitingCount > 0 {
                                        Text("\(waitingCount) waiting")
                                            .font(.system(size: 10, weight: .semibold))
                                            .foregroundStyle(Theme.live)
                                    }
                                }
                                .padding(.horizontal, 8)
                                .padding(.vertical, 3)
                                .background(Theme.surface, in: Capsule())
                                .overlay(Capsule().strokeBorder(Theme.border, lineWidth: 1))
                            }
                        }
                    }
                }
            }

            if let note = store.reflowSummary {
                Text(note).metaText(Theme.inkSecondary).lineLimit(1)
            }

            if let err = store.error {
                Text(err).metaText(Theme.live).lineLimit(2)
            }
        }
        .padding(12)
        .background(Theme.surface, in: RoundedRectangle(cornerRadius: Theme.radiusCard))
        .overlay(
            RoundedRectangle(cornerRadius: Theme.radiusCard)
                .strokeBorder(Theme.border, lineWidth: 1))
        .padding(.bottom, 20)
        .task {
            if store.themePlan == nil {
                await store.loadOrSetTheme(nil)
                if let existing = store.themePlan?.theme, !existing.isEmpty {
                    themeText = existing
                }
            }
        }
        .sheet(isPresented: $showingBrief) {
            AgentBriefSheet().environment(model)
        }
        .sheet(isPresented: $showingReconcile) {
            LoopClosureSheet().environment(model)
        }
        .sheet(isPresented: $showingSignals) {
            SignalsAndTablesSheet().environment(model)
        }
    }

    @ViewBuilder
    private var audioBriefControls: some View {
        HStack(spacing: 4) {
            Button {
                if store.speaker.speaking {
                    store.speaker.togglePause()
                } else {
                    Task {
                        if store.brief == nil { await store.loadBrief(writeDisk: true) }
                        if let script = store.brief?.spokenScript {
                            store.speaker.play(script)
                        }
                    }
                }
            } label: {
                Image(systemName: store.speaker.speaking && !store.speaker.paused ? "pause.fill" : "play.fill")
                    .font(.system(size: 11))
            }
            .buttonStyle(QuietButton(compact: true))
            .help("Listen to brief")

            if store.speaker.speaking {
                Button {
                    store.speaker.stop()
                } label: {
                    Image(systemName: "stop.fill").font(.system(size: 10))
                }
                .buttonStyle(QuietButton(compact: true))
                .help("Stop audio brief")
            }
        }
    }
}

// MARK: - Daily Agent Brief & Commute Audio Sheet

struct AgentBriefSheet: View {
    @Environment(AppModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    @State private var noteText = ""
    @State private var noteKind = "correction"

    private var store: NextGenStore { model.nextGen }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            HStack {
                Text("Agent Brief").font(.system(size: 16, weight: .semibold))
                Spacer()
                if let path = store.brief?.filePath {
                    Text(path).metaText(Theme.inkSecondary).lineLimit(1)
                }
                Button("Refresh & Write") {
                    Task { await store.loadBrief(writeDisk: true) }
                }
                .buttonStyle(.secondary)
                Button("Copy") {
                    if let md = store.brief?.markdown {
                        NSPasteboard.general.clearContents()
                        NSPasteboard.general.setString(md, forType: .string)
                    }
                }
                .buttonStyle(.secondary)
                Button("Done") { dismiss() }.buttonStyle(.quiet)
            }

            if let brief = store.brief {
                ScrollView {
                    Text(brief.markdown)
                        .font(.system(size: 12, design: .monospaced))
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(10)
                        .background(Theme.surface, in: RoundedRectangle(cornerRadius: Theme.radiusControl))
                }
                .frame(minHeight: 220, maxHeight: 340)

                VStack(alignment: .leading, spacing: 8) {
                    Text("Pinned corrections").font(.system(size: 12, weight: .semibold))
                    HStack(spacing: 8) {
                        Picker("", selection: $noteKind) {
                            Text("Correction").tag("correction")
                            Text("Priority").tag("priority")
                            Text("Style").tag("style")
                        }
                        .labelsHidden()
                        .frame(width: 110)
                        TextField("Remember across refreshes", text: $noteText)
                            .textFieldStyle(.roundedBorder)
                            .onSubmit {
                                let t = noteText
                                noteText = ""
                                Task { await store.saveBriefNote(kind: noteKind, text: t) }
                            }
                        Button("Pin") {
                            let t = noteText
                            noteText = ""
                            Task { await store.saveBriefNote(kind: noteKind, text: t) }
                        }
                        .buttonStyle(.secondary)
                    }
                    ForEach(brief.notes) { note in
                        HStack {
                            Text("[\(note.kind)] \(note.text)").font(.system(size: 12))
                            Spacer()
                            Button {
                                Task { await store.deleteBriefNote(id: note.id) }
                            } label: {
                                Image(systemName: "xmark").font(.system(size: 10))
                            }
                            .buttonStyle(.plain)
                        }
                    }
                }
            } else {
                ProgressView("Building brief…").frame(maxWidth: .infinity, minHeight: 160)
            }
        }
        .padding(20)
        .frame(width: 660)
    }
}

// MARK: - Zero-Effort Loop Closure Sheet

struct LoopClosureSheet: View {
    @Environment(AppModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    @State private var extraRepo = ""

    private var store: NextGenStore { model.nextGen }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            HStack {
                Text("Loop Closure").font(.system(size: 16, weight: .semibold))
                Spacer()
                Button("Scan") {
                    Task {
                        await store.runReconcile(
                            apply: false,
                            repoPath: extraRepo.isEmpty ? nil : extraRepo)
                    }
                }
                .buttonStyle(.secondary)
                if let r = store.reconcileReport, !r.matches.isEmpty, !r.appliedMode {
                    Button("Apply all (\(r.matches.count))") {
                        Task {
                            await store.runReconcile(
                                apply: true,
                                repoPath: extraRepo.isEmpty ? nil : extraRepo)
                            await model.work.refresh()
                        }
                    }
                    .buttonStyle(.primary)
                }
                Button("Done") { dismiss() }.buttonStyle(.quiet)
            }

            HStack(spacing: 8) {
                TextField("Optional git repo path", text: $extraRepo)
                    .textFieldStyle(.roundedBorder)
                Button("Choose repo…") {
                    let panel = NSOpenPanel()
                    panel.canChooseDirectories = true
                    panel.canChooseFiles = false
                    if panel.runModal() == .OK, let url = panel.url {
                        extraRepo = url.path
                        Task { await store.runReconcile(apply: false, repoPath: url.path) }
                    }
                }
                .buttonStyle(.secondary)
            }

            if store.busyKey == "reconcile" {
                ProgressView("Scanning git, Gmail, iMessage…")
                    .frame(maxWidth: .infinity, minHeight: 140)
            } else if let report = store.reconcileReport {
                HStack(spacing: 12) {
                    ForEach(report.channels) { ch in
                        Text("\(ch.channel): \(ch.status)").metaText(Theme.inkSecondary)
                    }
                }
                if report.matches.isEmpty {
                    Text("No open loops matched recent commits, PRs, emails, or messages.")
                        .bodyText(13, Theme.inkSecondary)
                        .padding(.vertical, 20)
                } else {
                    ScrollView {
                        VStack(alignment: .leading, spacing: 8) {
                            ForEach(report.matches) { m in
                                HStack(alignment: .top, spacing: 10) {
                                    Text("S-\(m.taskNumber)")
                                        .font(.system(size: 11, weight: .semibold, design: .monospaced))
                                        .foregroundStyle(Theme.accent)
                                    VStack(alignment: .leading, spacing: 2) {
                                        Text(m.taskTitle).font(.system(size: 13, weight: .medium))
                                        Text(m.summary).metaText(Theme.inkSecondary)
                                        Text(m.evidence).metaText(Theme.inkSecondary).lineLimit(1)
                                    }
                                    Spacer()
                                    Text(m.applied ? "Applied" : m.proposedAction)
                                        .font(.system(size: 11, weight: .semibold))
                                        .foregroundStyle(m.applied ? Theme.accent : Theme.inkSecondary)
                                }
                                .padding(10)
                                .background(Theme.surface, in: RoundedRectangle(cornerRadius: Theme.radiusControl))
                            }
                        }
                    }
                    .frame(minHeight: 180, maxHeight: 320)
                }
            }
        }
        .padding(20)
        .frame(width: 640)
    }
}

// MARK: - Signals & Living Typed Objects Sheet

struct SignalsAndTablesSheet: View {
    @Environment(AppModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    @State private var tab = 0
    @State private var selectedTypeId: String?
    @State private var newRecordTitle = ""
    @State private var newRecordValues: [String: String] = [:]

    private var store: NextGenStore { model.nextGen }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            HStack {
                Picker("", selection: $tab) {
                    Text("Signals").tag(0)
                    Text("Living Tables").tag(1)
                }
                .pickerStyle(.segmented)
                .frame(width: 240)
                Spacer()
                Button("Done") { dismiss() }.buttonStyle(.quiet)
            }

            if tab == 0 {
                signalsView
            } else {
                tablesView
            }
        }
        .padding(20)
        .frame(width: 720, height: 480)
    }

    @ViewBuilder
    private var signalsView: some View {
        if store.busyKey == "signals" {
            ProgressView("Clustering recurring themes…").frame(maxWidth: .infinity, maxHeight: .infinity)
        } else if let report = store.signals {
            if report.clusters.isEmpty {
                Text("No recurring themes found across the last \(report.days) days (\(report.meetingsScanned) meetings scanned).")
                    .bodyText(13, Theme.inkSecondary)
                    .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
            } else {
                ScrollView {
                    VStack(alignment: .leading, spacing: 10) {
                        ForEach(report.clusters) { cl in
                            VStack(alignment: .leading, spacing: 6) {
                                HStack {
                                    Text(cl.topic).font(.system(size: 13, weight: .semibold))
                                    Spacer()
                                    Text("\(cl.occurrences) mentions · \(cl.distinctMeetings) meetings")
                                        .metaText(Theme.inkSecondary)
                                }
                                ForEach(cl.quotes.prefix(3)) { q in
                                    HStack(alignment: .top, spacing: 6) {
                                        Text("•").metaText(Theme.accent)
                                        VStack(alignment: .leading, spacing: 1) {
                                            Text(q.quote).font(.system(size: 12))
                                            Text(q.meetingTitle).metaText(Theme.inkSecondary)
                                        }
                                    }
                                }
                            }
                            .padding(10)
                            .background(Theme.surface, in: RoundedRectangle(cornerRadius: Theme.radiusControl))
                        }
                    }
                }
            }
        }
    }

    @ViewBuilder
    private var tablesView: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 8) {
                ForEach(store.objectTypes) { ty in
                    Button("\(ty.name) (\(ty.recordCount))") {
                        selectedTypeId = ty.id
                        Task { await store.loadSchemaRecords(typeId: ty.id) }
                    }
                    .buttonStyle(QuietButton(compact: true))
                }
                Spacer()
                Menu("New table preset") {
                    Button("Investor CRM") {
                        Task {
                            await store.saveSchema(name: "Investor", fields: [
                                ObjectFieldDef(key: "firm", label: "Firm", kind: "text"),
                                ObjectFieldDef(key: "stage", label: "Stage", kind: "select"),
                                ObjectFieldDef(key: "check_size", label: "Check size", kind: "text"),
                                ObjectFieldDef(key: "objection", label: "Key objection", kind: "text"),
                                ObjectFieldDef(key: "next_step", label: "Next step", kind: "text"),
                            ])
                        }
                    }
                    Button("Customer Pilot") {
                        Task {
                            await store.saveSchema(name: "Customer Pilot", fields: [
                                ObjectFieldDef(key: "site", label: "Site", kind: "text"),
                                ObjectFieldDef(key: "equipment", label: "Equipment", kind: "text"),
                                ObjectFieldDef(key: "budget", label: "Budget", kind: "text"),
                                ObjectFieldDef(key: "blocker", label: "Blocker", kind: "text"),
                            ])
                        }
                    }
                    Button("Vendor") {
                        Task {
                            await store.saveSchema(name: "Vendor", fields: [
                                ObjectFieldDef(key: "lead_time", label: "Lead time", kind: "text"),
                                ObjectFieldDef(key: "quote", label: "Quote", kind: "text"),
                                ObjectFieldDef(key: "status", label: "Status", kind: "select"),
                            ])
                        }
                    }
                }
            }

            let active = store.objectTypes.first { $0.id == selectedTypeId } ?? store.objectTypes.first
            if let ty = active {
                HStack(spacing: 6) {
                    TextField("New \(ty.name) name", text: $newRecordTitle)
                        .textFieldStyle(.roundedBorder)
                    ForEach(ty.fields.prefix(3)) { f in
                        TextField(
                            f.label,
                            text: Binding(
                                get: { newRecordValues[f.key] ?? "" },
                                set: { newRecordValues[f.key] = $0 }))
                            .textFieldStyle(.roundedBorder)
                    }
                    Button("Add") {
                        let t = newRecordTitle
                        let v = newRecordValues
                        newRecordTitle = ""
                        newRecordValues = [:]
                        Task { await store.saveSchemaRecord(typeId: ty.id, title: t, values: v) }
                    }
                    .buttonStyle(.secondary)
                    .disabled(newRecordTitle.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                }

                let rows = store.recordsByType[ty.id] ?? []
                if rows.isEmpty {
                    Text("No \(ty.name) rows yet.").bodyText(13, Theme.inkSecondary)
                } else {
                    ScrollView {
                        VStack(alignment: .leading, spacing: 6) {
                            ForEach(rows) { rec in
                                HStack(spacing: 12) {
                                    Text(rec.title).font(.system(size: 12, weight: .semibold)).frame(width: 140, alignment: .leading)
                                    ForEach(ty.fields) { f in
                                        Text(rec.values[f.key] ?? "—")
                                            .font(.system(size: 12))
                                            .foregroundStyle(Theme.inkSecondary)
                                            .frame(maxWidth: .infinity, alignment: .leading)
                                    }
                                }
                                .padding(8)
                                .background(Theme.surface, in: RoundedRectangle(cornerRadius: Theme.radiusRow))
                            }
                        }
                    }
                }
            } else {
                Text("No tables yet. Pick a preset to start one.").bodyText(13, Theme.inkSecondary)
            }
        }
    }
}

// MARK: - Filter-Scoped "Ask or Act on This View"

struct ViewActionBar: View {
    @Environment(AppModel.self) private var model
    let taskIds: [String]
    @State private var prompt = ""

    private var store: NextGenStore { model.nextGen }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 8) {
                Image(systemName: "wand.and.stars")
                    .font(.system(size: 11))
                    .foregroundStyle(Theme.accent)
                TextField("Ask or act on these \(taskIds.count) tasks…", text: $prompt)
                    .textFieldStyle(.plain)
                    .font(.system(size: 12))
                    .onSubmit { run() }
                if store.busyKey == "view-act" {
                    ProgressView().controlSize(.small)
                } else if !prompt.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                    Button("Run") { run() }
                        .buttonStyle(QuietButton(compact: true))
                }
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 6)
            .background(Theme.surface, in: RoundedRectangle(cornerRadius: Theme.radiusControl))
            .overlay(RoundedRectangle(cornerRadius: Theme.radiusControl).strokeBorder(Theme.border, lineWidth: 1))

            if let res = store.viewActionResult {
                VStack(alignment: .leading, spacing: 4) {
                    HStack {
                        Text("\(res.taskCount) tasks · \(res.prompt)").metaText(Theme.inkSecondary)
                        Spacer()
                        Button("Copy") {
                            NSPasteboard.general.clearContents()
                            NSPasteboard.general.setString(res.answer, forType: .string)
                        }
                        .buttonStyle(QuietButton(compact: true))
                    }
                    Text(res.answer)
                        .font(.system(size: 12))
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                }
                .padding(10)
                .background(Theme.surface, in: RoundedRectangle(cornerRadius: Theme.radiusControl))
                .overlay(RoundedRectangle(cornerRadius: Theme.radiusControl).strokeBorder(Theme.border, lineWidth: 1))
            }
        }
        .padding(.horizontal, 16)
        .padding(.vertical, 6)
    }

    private func run() {
        let p = prompt
        guard !p.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty, !taskIds.isEmpty else { return }
        Task { await store.actOnView(taskIds: taskIds, prompt: p) }
    }
}

// MARK: - Meeting-Grounded PR & Diff Review Card (TaskDetailView)

struct TaskDiffReviewCard: View {
    @Environment(AppModel.self) private var model
    let taskId: String
    @State private var repoPath = ""

    private var store: NextGenStore { model.nextGen }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack {
                Text("Diff Review").font(.system(size: 12, weight: .semibold)).foregroundStyle(Theme.inkSecondary)
                Spacer()
                Button("Review diff") {
                    let chosen: String?
                    if !repoPath.isEmpty {
                        chosen = repoPath
                    } else {
                        let panel = NSOpenPanel()
                        panel.canChooseDirectories = true
                        panel.canChooseFiles = false
                        panel.prompt = "Review repo"
                        chosen = panel.runModal() == .OK ? panel.url?.path : nil
                        if let c = chosen { repoPath = c }
                    }
                    guard let chosen else { return }
                    Task { await store.runTaskReview(taskId: taskId, repoPath: chosen, postComment: false) }
                }
                .buttonStyle(QuietButton(compact: true))
                .disabled(store.busyKey == "review-\(taskId)")
            }

            if store.busyKey == "review-\(taskId)" {
                ProgressView("Checking diff against meeting promises…").controlSize(.small)
            } else if let rev = store.diffReviewByTask[taskId] {
                VStack(alignment: .leading, spacing: 8) {
                    Text(rev.summary).font(.system(size: 12))
                    if !rev.coreFiles.isEmpty {
                        Text("Core files (\(rev.coreFiles.count))").metaText(Theme.inkSecondary)
                        ForEach(rev.coreFiles.prefix(6)) { f in
                            HStack {
                                Text(f.path).font(.system(size: 11, design: .monospaced))
                                Spacer()
                                Text("+\(f.additions) -\(f.deletions)").metaText(Theme.inkSecondary)
                            }
                        }
                    }
                    if !rev.checks.isEmpty {
                        Text("Meeting promise checks").metaText(Theme.inkSecondary)
                        ForEach(rev.checks) { c in
                            HStack(alignment: .top, spacing: 6) {
                                Text(c.status.uppercased())
                                    .font(.system(size: 10, weight: .semibold))
                                    .foregroundStyle(c.status == "satisfied" ? Theme.accent : Theme.live)
                                VStack(alignment: .leading, spacing: 1) {
                                    Text(c.requirement).font(.system(size: 12))
                                    Text(c.evidence).metaText(Theme.inkSecondary)
                                }
                            }
                        }
                    }
                    if rev.postedCommentId == nil {
                        Button("Post as comment") {
                            Task { await store.runTaskReview(taskId: taskId, repoPath: rev.repoPath, postComment: true) }
                        }
                        .buttonStyle(QuietButton(compact: true))
                    }
                }
                .padding(10)
                .background(Theme.surface, in: RoundedRectangle(cornerRadius: Theme.radiusControl))
                .overlay(RoundedRectangle(cornerRadius: Theme.radiusControl).strokeBorder(Theme.border, lineWidth: 1))
            }
        }
        .padding(.top, 20)
    }
}

// MARK: - Live Meeting Wrap Check, Late Catch-Up & Split Recording

struct LiveWrapCheckBar: View {
    @Environment(AppModel.self) private var model
    let session: MeetingSessionSnapshot

    private var store: NextGenStore { model.nextGen }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 6) {
                Button("Wrap check") {
                    Task { await store.checkWrap(sessionId: session.sessionId) }
                }
                .buttonStyle(QuietButton(compact: true))
                Button("Catch up") {
                    Task { await store.loadLateCatchup(sessionId: session.sessionId, minutes: 10) }
                }
                .buttonStyle(QuietButton(compact: true))
                Button("Split") {
                    Task {
                        await store.splitRecording(
                            sessionId: session.sessionId,
                            revision: session.revision)
                    }
                }
                .buttonStyle(QuietButton(compact: true))
                .help("Seal this recording and start the next meeting immediately")
            }

            if let wc = store.wrapCheck, wc.sessionId == session.sessionId, !wc.unasked.isEmpty {
                VStack(alignment: .leading, spacing: 4) {
                    Text(wc.reason).font(.system(size: 11, weight: .semibold)).foregroundStyle(wc.shouldNudge ? Theme.live : Theme.inkSecondary)
                    ForEach(wc.unasked.prefix(4)) { item in
                        HStack(alignment: .top, spacing: 6) {
                            Text("○").font(.system(size: 11)).foregroundStyle(Theme.accent)
                            VStack(alignment: .leading, spacing: 1) {
                                Text(item.text).font(.system(size: 12))
                                if let who = item.personName {
                                    Text(who).metaText(Theme.inkSecondary)
                                }
                            }
                        }
                    }
                }
                .padding(8)
                .background(Theme.surface, in: RoundedRectangle(cornerRadius: Theme.radiusControl))
                .overlay(RoundedRectangle(cornerRadius: Theme.radiusControl).strokeBorder(Theme.border, lineWidth: 1))
            }

            if let cu = store.lateCatchup, cu.sessionId == session.sessionId, !cu.bullets.isEmpty {
                VStack(alignment: .leading, spacing: 4) {
                    Text("Last \(cu.minutesCovered)m catch-up").metaText(Theme.inkSecondary)
                    ForEach(cu.bullets, id: \.self) { b in
                        Text("• \(b)").font(.system(size: 11))
                    }
                }
                .padding(8)
                .background(Theme.surface, in: RoundedRectangle(cornerRadius: Theme.radiusControl))
            }
        }
        .padding(.bottom, 12)
        .task(id: session.sessionId) {
            await store.checkWrap(sessionId: session.sessionId)
        }
    }
}

// MARK: - Inline @Agent Execution inside Notes

struct InlineAgentBar: View {
    @Environment(AppModel.self) private var model
    let store: ScratchpadStore
    @State private var command = ""

    private var ng: NextGenStore { model.nextGen }

    private var detectedLine: (agent: String, instruction: String)? {
        for line in store.body.components(separatedBy: .newlines).reversed() {
            let trimmed = line.trimmingCharacters(in: .whitespaces)
            for prefix in ["@claude ", "@codex ", "@omp ", "@sona "] {
                if trimmed.lowercased().hasPrefix(prefix) {
                    let agent = String(prefix.dropFirst().dropLast())
                    let inst = String(trimmed.dropFirst(prefix.count)).trimmingCharacters(in: .whitespaces)
                    if !inst.isEmpty { return (agent, inst) }
                }
            }
        }
        return nil
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 8) {
                if let found = detectedLine {
                    Button("Run @\(found.agent): \(found.instruction.prefix(40))") {
                        Task {
                            await ng.runInlineAgent(
                                agent: found.agent,
                                instruction: found.instruction,
                                noteContext: store.body)
                        }
                    }
                    .buttonStyle(.secondary)
                    .disabled(ng.busyKey == "inline-agent")
                }
                TextField("@claude or @codex instruction…", text: $command)
                    .textFieldStyle(.roundedBorder)
                    .font(.system(size: 12))
                    .onSubmit { runTyped() }
                if ng.busyKey == "inline-agent" {
                    ProgressView().controlSize(.small)
                } else if !command.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                    Button("Run inline") { runTyped() }
                        .buttonStyle(QuietButton(compact: true))
                }
            }

            if let res = ng.inlineAgentResult {
                VStack(alignment: .leading, spacing: 6) {
                    HStack {
                        Text("@\(res.agent) · \(res.durationMs)ms").metaText(Theme.inkSecondary)
                        Spacer()
                        Button("Insert into note") {
                            let merged = store.body + "\n\n" + res.output
                            store.typeBody(merged)
                            ng.clearInlineResult()
                        }
                        .buttonStyle(QuietButton(compact: true))
                        Button("Dismiss") { ng.clearInlineResult() }
                            .buttonStyle(QuietButton(compact: true))
                    }
                    Text(res.output)
                        .font(.system(size: 12))
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                }
                .padding(10)
                .background(Theme.surface, in: RoundedRectangle(cornerRadius: Theme.radiusControl))
                .overlay(RoundedRectangle(cornerRadius: Theme.radiusControl).strokeBorder(Theme.border, lineWidth: 1))
            }
        }
        .padding(.bottom, 16)
    }

    private func runTyped() {
        let trimmed = command.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }
        let parts = trimmed.split(separator: " ", maxSplits: 1)
        let (agent, inst): (String, String)
        if let first = parts.first, first.hasPrefix("@"), parts.count == 2 {
            agent = String(first.dropFirst())
            inst = String(parts[1])
        } else {
            agent = "sona"
            inst = trimmed
        }
        command = ""
        Task { await ng.runInlineAgent(agent: agent, instruction: inst, noteContext: store.body) }
    }
}

// MARK: - Automation Backtest Button (LoopsScreen)

struct AutomationBacktestSection: View {
    @Environment(AppModel.self) private var model
    let loopId: String

    private var store: NextGenStore { model.nextGen }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack {
                Button("Backtest (last 5 meetings)") {
                    Task { await store.backtestAutomation(id: loopId, last: 5) }
                }
                .buttonStyle(.secondary)
                .disabled(store.busyKey == "backtest-\(loopId)")
                if store.busyKey == "backtest-\(loopId)" {
                    ProgressView().controlSize(.small)
                }
            }

            if let bt = store.backtestByLoop[loopId] {
                VStack(alignment: .leading, spacing: 6) {
                    Text("Matched \(bt.matched) of \(bt.examined) meetings (dry run)")
                        .font(.system(size: 12, weight: .semibold))
                    ForEach(bt.rows) { row in
                        HStack(alignment: .top, spacing: 6) {
                            Text(row.matchedTrigger ? "MATCH" : "SKIP")
                                .font(.system(size: 10, weight: .semibold))
                                .foregroundStyle(row.matchedTrigger ? Theme.accent : Theme.inkSecondary)
                            VStack(alignment: .leading, spacing: 1) {
                                Text(row.meetingTitle).font(.system(size: 12, weight: .medium))
                                Text(row.preview).metaText(Theme.inkSecondary)
                            }
                        }
                    }
                }
                .padding(10)
                .background(Theme.surface, in: RoundedRectangle(cornerRadius: Theme.radiusControl))
                .overlay(RoundedRectangle(cornerRadius: Theme.radiusControl).strokeBorder(Theme.border, lineWidth: 1))
            }
        }
        .padding(.bottom, 12)
    }
}
