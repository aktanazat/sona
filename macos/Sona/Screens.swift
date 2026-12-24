import Foundation

/// The places a window shows. Library and Activity open from Home, Calendar
/// and Initiatives from Projects, Triage from Inbox, so the sidebar lists
/// only the rest; Automations sits at its foot beside Settings.
enum Place: Int, CaseIterable, Identifiable {
    case capture, library, meetings, people, scratchpad, projects, calendar, tasks, triage, today, inbox, archive, loops, initiatives
    case activity, shared, updates

    static let sidebar: [Place] = [.capture, .inbox, .tasks, .meetings, .scratchpad, .people, .projects, .shared]

    var id: Int { rawValue }

    /// The sidebar row that stays lit while this place shows.
    var parent: Place {
        switch self {
        case .library, .activity: .capture
        case .calendar, .initiatives: .projects
        case .triage, .updates: .inbox
        case .today, .archive: .tasks
        case .capture, .meetings, .people, .scratchpad, .projects, .tasks, .inbox, .loops, .shared: self
        }
    }

    var title: String {
        switch self {
        case .capture: "Home"
        case .library: "Library"
        case .activity: "Activity"
        case .meetings: "Meetings"
        case .people: "People"
        case .scratchpad: "Notes"
        case .projects: "Projects"
        case .calendar: "Calendar"
        case .tasks: "Tasks"
        case .triage: "Triage"
        case .today: "Today"
        case .shared: "Shared"
        case .updates: "Updates"
        case .inbox: "Inbox"
        case .archive: "Archive"
        case .loops: "Automations"
        case .initiatives: "Initiatives"
        }
    }

    var icon: String {
        switch self {
        case .capture: "house"
        case .library: "books.vertical"
        case .activity: "chart.bar"
        case .meetings: "video"
        case .people: "person.2"
        case .scratchpad: "square.and.pencil"
        case .projects: "folder"
        case .calendar: "calendar"
        case .tasks: "checklist"
        case .triage: "tray"
        case .today: "sun.max"
        case .shared: "link"
        case .updates: "newspaper"
        case .inbox: "bell"
        case .archive: "archivebox"
        case .loops: "repeat"
        case .initiatives: "scope"
        }
    }
}

/// Settings' pages, in the order its list shows them.
enum SettingsPlace: String, CaseIterable, Identifiable {
    case profile, essentials, appearance, shortcuts, dictation, models, modes, vocabulary, prompts, workflows, meetings
    case agents, sync, privacy, importing, workImport, documents, about, debug
    case connections, tasks
    case quicklinks

    var id: String { rawValue }

    var title: String {
        switch self {
        case .profile: "Profile"
        case .essentials: "Essentials"
        case .shortcuts: "Shortcuts"
        case .appearance: "Appearance"
        case .dictation: "Dictation"
        case .models: "Models"
        case .modes: "Modes"
        case .vocabulary: "Vocabulary"
        case .prompts: "Prompts"
        case .workflows: "Workflows"
        case .meetings: "Meetings"
        case .agents: "Agents"
        case .sync: "Sync"
        case .privacy: "Privacy"
        case .importing: "Import audio"
        case .workImport: "Import work"
        case .documents: "Documents"
        case .about: "About"
        case .debug: "Debug"
        case .connections: "Connections"
        case .tasks: "Tasks"
        case .quicklinks: "Quicklinks"
        }
    }
}
