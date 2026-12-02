import SwiftUI

/// The Settings window: every page in a sidebar, the chosen one beside it.
struct SettingsWindow: View {
    @Environment(AppModel.self) private var model
    @State private var paneWidth: CGFloat = 0

    var body: some View {
        NavigationSplitView {
            SettingsSidebar()
                .navigationSplitViewColumnWidth(Theme.sidebarWidth)
                .toolbar(removing: .sidebarToggle)
        } detail: {
            Group {
                if model.ready, model.onboarding.step == .done {
                    SettingsScreen()
                } else {
                    Text(model.ready ? "Finish setting up Sona first." : "Starting…")
                        .bodyText(13, Theme.inkSecondary)
                        .frame(maxWidth: .infinity, maxHeight: .infinity)
                        .keepsWindowToolbar()
                }
            }
            .background(Theme.page.ignoresSafeArea())
            .onGeometryChange(for: CGFloat.self) { $0.size.width } action: { paneWidth = $0 }
            .environment(\.paneWidth, paneWidth)
            .toolbar(removing: .title)
        }
        .frame(minWidth: 900, minHeight: 640)
        .navigationTitle(model.settingsPlace.title)
        .onAppear { model.windowOpened() }
        .onDisappear { model.windowClosed() }
    }
}

private struct SettingsSidebar: View {
    @Environment(AppModel.self) private var model

    private enum Category: String, CaseIterable {
        case general = "General", speech = "Speech", workspace = "Workspace", data = "Data & access"
    }

    private static func entry(_ page: SettingsPlace) -> (category: Category, icon: String) {
        switch page {
        case .essentials: (.general, "slider.horizontal.3")
        case .profile: (.general, "person.crop.circle")
        case .appearance: (.general, "circle.lefthalf.filled")
        case .shortcuts: (.general, "keyboard")
        case .about: (.general, "info.circle")
        case .dictation: (.speech, "waveform")
        case .models: (.speech, "cpu")
        case .modes: (.speech, "switch.2")
        case .vocabulary: (.speech, "character.book.closed")
        case .prompts: (.speech, "text.quote")
        case .meetings: (.workspace, "video")
        case .tasks: (.workspace, "checklist")
        case .workflows: (.workspace, "arrow.triangle.branch")
        case .quicklinks: (.workspace, "link")
        case .documents: (.workspace, "doc.on.doc")
        case .agents: (.data, "terminal")
        case .sync: (.data, "arrow.triangle.2.circlepath")
        case .connections: (.data, "point.3.connected.trianglepath.dotted")
        case .privacy: (.data, "hand.raised")
        case .importing: (.data, "waveform.badge.plus")
        case .workImport: (.data, "square.and.arrow.down")
        case .debug: (.data, "stethoscope")
        }
    }

    private static let pages = Dictionary(grouping: SettingsPlace.allCases) { entry($0).category }

    var body: some View {
        @Bindable var model = model
        let term = model.settingsPageFilter.trimmingCharacters(in: .whitespacesAndNewlines)
        let pages = term.isEmpty ? Self.pages : Self.pages.mapValues {
            $0.filter { $0.title.localizedStandardContains(term) }
        }
        VStack(alignment: .leading, spacing: 0) {
            HStack(spacing: Space.xs) {
                SearchField(prompt: "Find a page", text: $model.settingsPageFilter)
                    .onSubmit {
                        guard !term.isEmpty,
                              let first = Category.allCases.lazy.compactMap({ pages[$0]?.first }).first else { return }
                        model.settingsPlace = first
                    }
                if !model.settingsPageFilter.isEmpty {
                    Button { model.settingsPageFilter = "" } label: { Image(systemName: "xmark.circle") }
                        .buttonStyle(.icon)
                        .accessibilityLabel("Clear page filter")
                }
            }
            .padding(.horizontal, Space.m)
            .frame(height: Theme.headerHeight)
            if pages.values.allSatisfy(\.isEmpty) {
                Text("No matching pages").metaText()
                    .padding(Space.l)
                Spacer()
            } else {
                ScrollViewReader { scroll in
                    List(selection: Binding<SettingsPlace?>(
                        get: { model.settingsPlace },
                        set: { if let page = $0 { model.settingsPlace = page } })
                    ) {
                        ForEach(Category.allCases, id: \.self) { category in
                            if let matches = pages[category], !matches.isEmpty {
                                Section(category.rawValue) {
                                    ForEach(matches) { page in
                                        Label(page.title, systemImage: Self.entry(page).icon)
                                            .font(TypeScale.list)
                                            .labelStyle(.titleAndIcon)
                                            .tag(page)
                                            .id(page)
                                    }
                                }
                            }
                        }
                    }
                    .listStyle(.sidebar)
                    .scrollContentBackground(.hidden)
                    .onAppear { scroll.scrollTo(model.settingsPlace) }
                    .onChange(of: model.settingsPlace) { _, page in scroll.scrollTo(page) }
                    .onChange(of: term) { _, term in
                        if term.isEmpty { scroll.scrollTo(model.settingsPlace) }
                    }
                }
            }
        }
        .frame(width: Theme.sidebarWidth)
        .sidebarSurface(model.about.material)
        .keepsWindowToolbar()
    }
}

/// One settings page. Each page is a slice's own; the ones that come as a
/// column get the page and the title here.
struct SettingsScreen: View {
    @Environment(AppModel.self) private var model
    @State private var quicklink: QuicklinkEdit?

    var body: some View {
        tab.frame(maxWidth: .infinity, maxHeight: .infinity)
            .sheet(item: $quicklink) { QuicklinkEditor(store: model.quicklinks, id: $0.id) }
    }

    /// A meeting a settings page links to opens in the main window.
    private func openMeeting(_ id: MeetingSessionId) {
        model.reveal()
        model.openMeeting(id)
    }

    @ViewBuilder
    private var tab: some View {
        switch model.settingsPlace {
        case .profile:
            ProfileSettingsView()
        case .essentials:
            EssentialsView(store: model.settings, activeInput: model.activeDictationInput) {
                MeetingDetectionEssentials(store: model.meetingSettings)
            }
        case .shortcuts:
            ShortcutsSettingsView(store: model.settings)
        case .appearance:
            AppearanceView(store: model.about)
        case .dictation:
            DictationSettingsView(store: model.settings, onOpenModes: { model.showSettings(.modes) }) {
                SettingsCaptureRows(store: model.settings)
            }
        case .models:
            Page {
                ModelsTab()
                ProvidersView(store: model.providers)
            }
        case .modes:
            Page {
                PageTitle("Modes", subtitle: "A mode is a prompt and the apps it applies to.")
                ModesView(
                    store: model.modes,
                    openVocabulary: { model.showSettings(.vocabulary) },
                    openPrivacy: { model.showSettings(.privacy) },
                    openProviders: { model.showSettings(.models) })
            }
        case .vocabulary:
            Page {
                VocabularyView(store: model.vocabulary)
            }
        case .prompts:
            PromptsView(store: model.prompts)
        case .workflows:
            WorkflowsView(
                store: model.workflows,
                openMeeting: openMeeting,
                openDocuments: { model.showSettings(.documents) })
        case .quicklinks:
            QuicklinksView(store: model.quicklinks,
                           edit: { quicklink = QuicklinkEdit(id: $0) },
                           open: { model.openQuicklink($0) })
        case .meetings:
            Page {
                PageTitle("Meetings", subtitle: "When Sona notices a call, what it keeps, and what it does after.")
                MeetingSettingsView(store: model.meetingSettings, openPrompts: { model.showSettings(.prompts) })
                MeetingPrepSettingsView(store: model.prep)
            }
        case .agents:
            Page {
                PageTitle("Agents", subtitle: "Coding agents on this Mac can read meetings you share with them.") {
                    Button(model.agents.loading ? "Refreshing…" : "Refresh") { model.agents.refreshAll() }
                        .buttonStyle(.compact)
                        .disabled(model.agents.loading)
                }
                AgentBridgeView(store: model.agents)
                AgentPairingView(store: model.pairing)
            }
        case .sync:
            Page {
                PageTitle("Sync", subtitle: "Meetings between your devices, end to end encrypted with a key that never leaves them. Pair a phone by pasting the code it shows.")
                CloudSyncView(store: model.cloudSync, openMeeting: openMeeting)
            }
        case .connections:
            ConnectionsView(store: model.connections)
        case .tasks:
            TasksSettingsView()
        case .privacy:
            PrivacyView(store: model.privacy)
        case .importing:
            ImportView(store: model.imports, openLink: model.open(link:))
        case .workImport:
            WorkImportView(store: model.workImport)
        case .documents:
            DocumentsView(store: model.documents)
        case .about:
            AboutView(store: model.about)
        case .debug:
            DebugView(store: model.debug)
        }
    }
}

private struct QuicklinkEdit: Identifiable {
    let id: UUID?
}
