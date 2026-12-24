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

/// `sona://go/<page>` and `sona://settings/<page>`: one page of the window or
/// of Settings, named as its title reads, lowercased, words joined by hyphens.
/// `screens.json` ships the same list in the app's Resources for agents, and
/// `bun run check:screens` fails when it falls behind these cases.
enum PageLink: Equatable {
    case place(Place)
    case settings(SettingsPlace)
    /// A page link naming no page Sona has: nothing opens.
    case unknown

    static let all: [PageLink] = Place.allCases.map(Self.place) + SettingsPlace.allCases.map(Self.settings)

    /// Nil for any other link, a page link with no page or with more than one
    /// included: the engine's route table reads the same shape.
    init?(_ link: String) {
        guard let url = URL(string: link.trimmingCharacters(in: .whitespacesAndNewlines)),
              url.scheme?.lowercased() == "sona", let host = url.host()?.lowercased(),
              host == "go" || host == "settings" else { return nil }
        let parts = url.path().split(separator: "/")
        guard parts.count == 1 else { return nil }
        self = Self.all.first { $0.host == host && $0.slug == parts[0] } ?? .unknown
    }

    var link: String { "sona://\(host)/\(slug)" }

    /// The page's name as a person reads it on screen.
    var title: String {
        switch self {
        case let .place(place): place.title
        case let .settings(page): page.title
        case .unknown: ""
        }
    }

    private var host: String {
        switch self {
        case .place: "go"
        case .settings: "settings"
        case .unknown: ""
        }
    }

    private var slug: String { title.lowercased().split(separator: " ").joined(separator: "-") }
}

/// `-SonaAppearance light` or `dark` on the command line: that process draws
/// in the look whatever the Theme setting says, and nothing is saved.
/// `screens.json` lists both under "looks". `-AppleInterfaceStyle` cannot
/// stand in: AppKit ignores it.
enum LaunchLook: String, CaseIterable {
    case light, dark

    static let argument = "SonaAppearance"

    /// Read from the argument domain only, so no stored default can do it.
    static let current = (UserDefaults.standard
        .volatileDomain(forName: UserDefaults.argumentDomain)[argument] as? String)
        .flatMap(LaunchLook.init(rawValue:))

    var arguments: [String] { ["-" + Self.argument, rawValue] }
}
