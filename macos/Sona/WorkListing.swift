import Foundation

/// A task's priority as the screens name and order it. The wire value is the
/// raw number: 0 none, 1 urgent through 4 low.
enum TaskPriority: Int, CaseIterable, Identifiable {
    case none, urgent, high, medium, low

    init(_ value: Int) {
        self = TaskPriority(rawValue: value) ?? .none
    }

    var id: Int { rawValue }

    var label: String {
        switch self {
        case .none: "No priority"
        case .urgent: "Urgent"
        case .high: "High"
        case .medium: "Medium"
        case .low: "Low"
        }
    }

    /// Urgent first and no priority last, when a list orders by priority.
    var rank: Int { self == .none ? 5 : rawValue }

    static let menuOrder: [TaskPriority] = [.none, .urgent, .high, .medium, .low]
}

/// What a row may show besides its status and title. The raw values are what
/// a saved view stores.
enum TaskProperty: String, CaseIterable, Identifiable {
    case number = "id"
    case priority, labels, project, owner, due, meeting, updated

    var id: String { rawValue }

    var label: String {
        switch self {
        case .number: "ID"
        case .priority: "Priority"
        case .labels: "Labels"
        case .project: "Project"
        case .owner: "Owner"
        case .due: "Due date"
        case .meeting: "Meeting"
        case .updated: "Updated"
        }
    }

    static let standard: [String] = [priority, labels, project, owner, due].map(\.rawValue)
}

/// Where a task falls in My work, in the order the list shows them, after
/// Follow up: waits whose day to ask has come.
enum TaskBucket: Int, CaseIterable {
    case overdue, today, blocked, thisWeek, later, noDate, followUp

    var title: String {
        switch self {
        case .overdue: "Overdue"
        case .today: "Today"
        case .blocked: "Blocked"
        case .thisWeek: "This week"
        case .later: "Later"
        case .noDate: "No date"
        case .followUp: "Follow up"
        }
    }

    var symbol: String {
        switch self {
        case .blocked: "hand.raised"
        case .followUp: "arrowshape.turn.up.right"
        case .overdue, .today, .thisWeek, .later, .noDate: "calendar"
        }
    }

    /// `blocked` only in My work: a task waiting on another comes before
    /// the week ahead unless its own date already presses.
    static func of(_ row: WorkItemRow, now: Int64, blocking: Bool) -> TaskBucket {
        guard let due = row.dueAtMs else {
            return blocking && row.blockedByOpenCount > 0 ? .blocked : .noDate
        }
        let days = PlanningFormat.days(from: now, to: due)
        if days < 0 { return .overdue }
        if days == 0 { return .today }
        if blocking && row.blockedByOpenCount > 0 { return .blocked }
        return days < 7 ? .thisWeek : .later
    }
}

/// The mark a group's header draws before its title.
enum TaskGroupMark: Equatable {
    case status(WorkStatus)
    case priority(TaskPriority)
    case owner(AvatarFace)
    case project
    case meeting
    case cycle
    case label(Double?)
    case milestone
    case bucket(TaskBucket)
    case focus
    case agent
    case none
}

struct TaskGroup: Identifiable, Equatable {
    let id: String
    let title: String
    let mark: TaskGroupMark
    var rows: [WorkItemRow]
    /// What a task dropped on this group, or added from its header, takes.
    var patch: WorkPatch?
    /// The label a task dropped here gains, beside the ones it has.
    var addsLabel: String? = nil
    /// The list's second grouping of these rows; nil without one.
    var subgroups: [TaskGroup]? = nil
    /// How deep a sub-task sits under its parent, by id, when the list
    /// nests them; a row not in it sits at the top.
    var depth: [String: Int] = [:]


    var rowSummary: String {
        let count = "\(rows.count)"
        guard let total = TaskEstimate.totalTitle(rows.lazy.map(\.estimate)) else { return count }
        return "\(count) · \(total)"
    }
}

/// Filtering, ordering and grouping, on the rows the store already holds, so
/// a filter or a regrouping lands in the same frame as the key that asked.
enum TaskListing {
    /// The statuses in the order a list groups them.
    static let statusOrder: [WorkStatus] = [.triage, .inProgress, .notStarted, .backlog, .done, .canceled, .duplicate]

    /// A query ready to test one list's rows: its due windows are worked out
    /// once, for the day `now` falls on, not once per row.
    struct Filter {
        let query: WorkQuery
        let now: Int64
        private let due: [DueSpan]?
        private let cycle: CycleWant?
        private let filters: [Node]

        private enum Value {
            case none, me, repeating, text(String), day(Int64, Int64), at(Int64)
            /// Cycle scope: the ids that joined their cycle after it began.
            case planned(Set<String>), added(Set<String>)
        }

        /// One condition with its values read the way the core reads them.
        private struct Condition {
            let field: WorkConditionField
            let op: WorkConditionOp
            let values: [Value]
            let projectLabels: [String: [String]]

            init(_ condition: WorkCondition, now: Int64, cycles: [WorkCycle], projectLabels: [String: [String]]) {
                field = condition.field
                op = condition.op
                self.projectLabels = projectLabels
                values = condition.values.map { [field] raw in
                    let whitespace: CharacterSet = field == .repeat ? .whitespacesAndNewlines : .whitespaces
                    let text = raw.trimmingCharacters(in: whitespace).lowercased()
                    if text == "none", field != .priority { return .none }
                    switch field {
                    case .owner where text == "me": return .me
                    case .repeat where text == "set": return .repeating
                    case .cycleScope:
                        let added = Set(cycles.flatMap { $0.addedAfterStart ?? [] })
                        return text == "added" ? .added(added) : .planned(added)
                    case .cycle where text == "current" || text == "next":
                        let state: WorkCycleState = text == "current" ? .current : .upcoming
                        return cycles.first { $0.state == state }.map { .text(String($0.number)) } ?? .none
                    case .priority:
                        let names = ["none": "0", "no_priority": "0", "urgent": "1", "high": "2", "medium": "3", "low": "4"]
                        return .text(names[text] ?? text)
                    case .due, .created, .updated, .completed:
                        return Self.day(text, now: now)
                    case .status, .delegate, .repeat: return .text(text)
                    case .owner, .cycle, .project, .milestone, .label, .projectLabel, .parent, .estimate, .forPerson:
                        return .text(raw.trimmingCharacters(in: .whitespaces))
                    }
                }
            }

            private static func day(_ text: String, now: Int64) -> Value {
                if let ms = Int64(text) { return .at(ms) }
                let calendar = Calendar.current
                let today = calendar.startOfDay(for: PlanningFormat.moment(now))
                let parts = text.split(separator: "-").compactMap { Int($0) }
                let step = text.hasPrefix("next_") ? 1 : text.hasPrefix("last_") ? -1 : 0
                let monday = calendar.date(byAdding: .day, value: -((calendar.component(.weekday, from: today) + 5) % 7), to: today)
                let month = calendar.date(from: calendar.dateComponents([.year, .month], from: today))
                let (start, unit): (Date?, Calendar.Component) = switch text {
                case "today": (today, .day)
                case "tomorrow": (calendar.date(byAdding: .day, value: 1, to: today), .day)
                case "yesterday": (calendar.date(byAdding: .day, value: -1, to: today), .day)
                case "this_week", "next_week", "last_week":
                    (monday.flatMap { calendar.date(byAdding: .day, value: 7 * step, to: $0) }, .weekOfYear)
                case "this_month", "next_month", "last_month":
                    (month.flatMap { calendar.date(byAdding: .month, value: step, to: $0) }, .month)
                default: (parts.count == 3
                    ? calendar.date(from: DateComponents(year: parts[0], month: parts[1], day: parts[2])) : nil, .day)
                }
                guard let start, let end = calendar.date(byAdding: unit, value: 1, to: start) else { return .day(0, 0) }
                return .day(TaskDates.milliseconds(start), TaskDates.milliseconds(end))
            }

            private func text(_ row: WorkItemRow) -> String? {
                switch field {
                case .status: row.status.rawValue
                case .priority: String(row.priority)
                case .owner: row.ownerPersonId
                case .delegate: row.doer?.agent.lowercased()
                case .project: row.projectId
                case .milestone: row.milestoneId
                case .parent: row.parentId
                case .cycle, .cycleScope: row.cycle.map { String($0) }
                case .estimate: row.estimate.map { String($0) }
                case .forPerson: row.forPersonId
                case .repeat: row.repeat?.every
                case .label, .projectLabel, .due, .created, .updated, .completed: nil
                }
            }

            private func at(_ row: WorkItemRow) -> Int64? {
                switch field {
                case .due: row.dueAtMs
                case .created: row.createdAtMs
                case .updated: row.updatedAtMs
                case .completed: row.completedAtMs
                default: nil
                }
            }

            private func hits(_ row: WorkItemRow, _ value: Value) -> Bool {
                switch (field, value) {
                case let (.cycleScope, .planned(added)): row.cycle != nil && !added.contains(row.id)
                case let (.cycleScope, .added(added)): row.cycle != nil && added.contains(row.id)
                case (_, .planned), (_, .added): false
                case (.repeat, .repeating): row.repeat != nil
                case (_, .repeating): false
                case (.label, .none): row.labelIds.isEmpty
                case let (.label, .text(id)): row.labelIds.contains(id)
                case (.projectLabel, .none): projectLabels[row.projectId ?? ""]?.isEmpty ?? true
                case let (.projectLabel, .text(id)): projectLabels[row.projectId ?? ""]?.contains(id) ?? false
                case (.owner, .me): row.ownerIsSelf
                case (_, .me): false
                case (_, .none): field.dated ? at(row) == nil : text(row) == nil
                case let (_, .day(start, end)): at(row).map { start <= $0 && $0 < end } ?? false
                case let (_, .at(ms)): at(row) == ms
                case let (_, .text(value)): text(row) == value
                }
            }

            func holds(_ row: WorkItemRow) -> Bool {
                switch op {
                case .is where field == .label, .includesAll: return values.allSatisfy { hits(row, $0) }
                case .is, .anyOf, .includesAny: return values.contains { hits(row, $0) }
                case .isNot, .noneOf: return !values.contains { hits(row, $0) }
                case .before, .after:
                    guard let at = at(row) else { return false }
                    return values.contains { value in
                        switch (op, value) {
                        case let (.before, .day(start, _)), let (.before, .at(start)): at < start
                        case let (.after, .day(_, end)): at >= end
                        case let (.after, .at(ms)): at > ms
                        default: false
                        }
                    }
                }
            }
        }

        /// A filter with its conditions read, as the core reads a group.
        private enum Node {
            case one(Condition)
            case any([Node])
            case all([Node])

            init(_ filter: WorkFilter, now: Int64, cycles: [WorkCycle], projectLabels: [String: [String]]) {
                switch filter {
                case let .condition(condition):
                    self = .one(Condition(condition, now: now, cycles: cycles, projectLabels: projectLabels))
                case let .any(members):
                    self = .any(members.map { Node($0, now: now, cycles: cycles, projectLabels: projectLabels) })
                case let .all(members):
                    self = .all(members.map { Node($0, now: now, cycles: cycles, projectLabels: projectLabels) })
                }
            }

            func holds(_ row: WorkItemRow) -> Bool {
                switch self {
                case let .one(condition): condition.holds(row)
                case let .any(members): members.contains { $0.holds(row) }
                case let .all(members): members.allSatisfy { $0.holds(row) }
                }
            }
        }

        private enum CycleWant {
            case number(Int64), noCycle, nothing

            func holds(_ row: WorkItemRow) -> Bool {
                switch self {
                case let .number(number): row.cycle == number
                case .noCycle: row.cycle == nil
                case .nothing: false
                }
            }
        }

        init(_ query: WorkQuery, now: Int64, cycles: [WorkCycle] = [], projectLabels: [String: [String]] = [:]) {
            self.query = query
            self.now = now
            due = query.due.map { DueSpan.pin($0, now: now) }
            let current = cycles.first { $0.state == .current }
            let named: WorkCycle? = switch query.cycle {
            case .current?: current
            case .next?: cycles.first { $0.startsAtMs == current?.endsAtMs }
            case .noCycle?, .number?, nil: nil
            }
            cycle = switch query.cycle {
            case nil: nil
            case .noCycle?: .noCycle
            case let .number(number)?: .number(number)
            case .current?, .next?: named.map { .number($0.number) } ?? .nothing
            }
            filters = (query.filters ?? []).map { Node($0, now: now, cycles: cycles, projectLabels: projectLabels) }
        }

        func matches(_ row: WorkItemRow) -> Bool {
            if !query.includeArchived, row.archivedAtMs != nil { return false }
            if !query.includeSnoozed, let wake = row.snoozedUntilMs, wake > now { return false }
            if let statuses = query.statuses, !statuses.contains(row.status) { return false }
            if let direction = query.direction, row.direction != direction { return false }
            if let owners = query.ownerPersonIds, !owners.contains(row.ownerPersonId ?? "") { return false }
            if let projects = query.projectIds, !projects.contains(row.projectId ?? "none") { return false }
            if let labels = query.labelIds, !labels.contains(where: row.labelIds.contains) { return false }
            if let priorities = query.priorities, !priorities.contains(row.priority) { return false }
            if let before = query.dueBeforeMs {
                guard let due = row.dueAtMs, due < before else { return false }
            }
            if let due, !due.contains(where: { $0.holds(row) }) { return false }
            if let cycle, !cycle.holds(row) { return false }
            if !filters.allSatisfy({ $0.holds(row) }) { return false }
            if let meeting = query.sourceMeetingId, row.sourceMeetingId != meeting { return false }
            if let search = query.search?.trimmingCharacters(in: .whitespaces), !search.isEmpty {
                let number = search.hasPrefix("#") ? String(search.dropFirst()) : search
                guard row.title.localizedCaseInsensitiveContains(search)
                    || (row.details ?? "").localizedCaseInsensitiveContains(search)
                    || "\(row.number)" == number
                else { return false }
            }
            return true
        }
    }

    /// A due window pinned to one day on this Mac's clock, as the core pins it.
    enum DueSpan {
        /// Accepted, unfinished work due before this time.
        case overdue(Int64)
        /// Due at or after the first time and before the second.
        case between(Int64, Int64)
        case noDate

        /// Each window as it stands on the day `now` falls on. Weeks start on
        /// Monday.
        static func pin(_ windows: [WorkDue], now: Int64) -> [DueSpan] {
            let calendar = Calendar.current
            let today = calendar.startOfDay(for: PlanningFormat.moment(now))
            func start(_ days: Int) -> Int64 {
                TaskDates.milliseconds(calendar.date(byAdding: .day, value: days, to: today) ?? today)
            }
            let first = start(0)
            let sinceMonday = (calendar.component(.weekday, from: today) + 5) % 7
            return windows.map { window in
                switch window {
                case .overdue: .overdue(first)
                case .today: .between(first, start(1))
                case .thisWeek: .between(first, start(7 - sinceMonday))
                case let .nextDays(days): .between(first, start(Int(days) + 1))
                case .noDate: .noDate
                }
            }
        }

        func holds(_ row: WorkItemRow) -> Bool {
            switch (self, row.dueAtMs) {
            case let (.overdue(before), due?): due < before && row.status.isOpen
            case let (.between(from, until), due?): from <= due && due < until
            case (.noDate, nil): true
            case (.overdue, nil), (.between, nil), (.noDate, _?): false
            }
        }
    }

    static func ordered(_ rows: [WorkItemRow], by order: WorkOrderBy) -> [WorkItemRow] {
        rows.sorted { left, right in
            switch order {
            case .priority:
                let (a, b) = (TaskPriority(left.priority).rank, TaskPriority(right.priority).rank)
                if a != b { return a < b }
                return earlierDue(left, right) ?? (left.number > right.number)
            case .due:
                if let due = earlierDue(left, right) { return due }
                let (a, b) = (TaskPriority(left.priority).rank, TaskPriority(right.priority).rank)
                return a != b ? a < b : left.number > right.number
            case .updated:
                return left.updatedAtMs != right.updatedAtMs ? left.updatedAtMs > right.updatedAtMs : left.number > right.number
            case .created:
                return left.createdAtMs != right.createdAtMs ? left.createdAtMs > right.createdAtMs : left.number > right.number
            case .status:
                let (a, b) = (statusRank[left.status] ?? 0, statusRank[right.status] ?? 0)
                if a != b { return a < b }
                let (p, q) = (TaskPriority(left.priority).rank, TaskPriority(right.priority).rank)
                return p != q ? p < q : left.number < right.number
            case .manual:
                return left.sortOrder != right.sortOrder ? left.sortOrder < right.sortOrder : left.number < right.number
            }
        }
    }

    /// Rows in a display's order: turned around when it runs against the
    /// order's natural way, as the core turns it, and ordered by priority,
    /// work with no priority last unless the display puts it first.
    static func ordered(_ rows: [WorkItemRow], display: WorkDisplay) -> [WorkItemRow] {
        let natural = ordered(rows, by: display.orderBy)
        let turned = display.direction == display.orderBy.natural ? natural : Array(natural.reversed())
        guard display.orderBy == .priority else { return turned }
        let none = turned.filter { $0.priority == TaskPriority.none.rawValue }
        let rest = turned.filter { $0.priority != TaskPriority.none.rawValue }
        return display.noPriorityFirst ? none + rest : rest + none
    }

    /// Rows with each sub-task right after its parent when both are in
    /// them, and how deep each nested one sits.
    static func nested(_ rows: [WorkItemRow]) -> (rows: [WorkItemRow], depth: [String: Int]) {
        let ids = Set(rows.map(\.id))
        let under = Dictionary(grouping: rows.filter { $0.parentId.map(ids.contains) == true }) { $0.parentId ?? "" }
        var placed: [WorkItemRow] = []
        var depth: [String: Int] = [:]
        func place(_ row: WorkItemRow, at level: Int) {
            guard depth[row.id] == nil else { return }
            placed.append(row)
            depth[row.id] = level
            for child in under[row.id] ?? [] { place(child, at: level + 1) }
        }
        for row in rows where row.parentId.map(ids.contains) != true { place(row, at: 0) }
        for row in rows { place(row, at: 0) }
        return (placed, depth.filter { $0.value > 0 })
    }

    /// Dated work before undated, sooner first; nil when both dates tie.
    private static func earlierDue(_ left: WorkItemRow, _ right: WorkItemRow) -> Bool? {
        switch (left.dueAtMs, right.dueAtMs) {
        case let (a?, b?) where a != b: a < b
        case (.some, nil): true
        case (nil, .some): false
        default: nil
        }
    }

    private static let statusRank = Dictionary(uniqueKeysWithValues: statusOrder.enumerated().map { ($1, $0) })

    /// A list's groups as its display asks; a list, not a board, splits
    /// each again by its second grouping and nests sub-tasks when asked.
    static func groups(
        _ rows: [WorkItemRow], display: WorkDisplay, now: Int64,
        projects: [WorkProjectChoice], people: [WorkPersonChoice], cycles: [WorkCycle] = [],
        labels: [String: WorkLabel] = [:], milestones: [PlanningMilestone] = []
    ) -> [TaskGroup] {
        let shown = display.showSubTasks ? rows : rows.filter { $0.parentId == nil }
        let groups = grouped(ordered(shown, display: display), display: display, now: now, projects: projects,
                             people: people, cycles: cycles, labels: labels, milestones: milestones)
        guard display.layout == .list else { return groups }
        let nests = display.showSubTasks && display.nestSubTasks
        var second = display
        second.groupBy = display.subGroupBy
        second.showEmptyGroups = false
        let splits = display.subGroupBy != .none && display.subGroupBy != display.groupBy
        return groups.map { group in
            var group = group
            let id = group.id
            if splits {
                group.subgroups = grouped(group.rows, display: second, now: now, projects: projects, people: people,
                                          cycles: cycles, labels: labels, milestones: milestones)
                    .map { sub in
                        var sub = TaskGroup(id: "\(id)|\(sub.id)", title: sub.title, mark: sub.mark,
                                            rows: sub.rows, patch: sub.patch, addsLabel: sub.addsLabel)
                        if nests { (sub.rows, sub.depth) = nested(sub.rows) }
                        return sub
                    }
            } else if nests {
                (group.rows, group.depth) = nested(group.rows)
            }
            return group
        }
    }

    /// Ordered rows split by `display.groupBy`; the board's swimlanes pass a
    /// display grouped by its second grouping.
    static func grouped(
        _ rows: [WorkItemRow], display: WorkDisplay, now: Int64,
        projects: [WorkProjectChoice], people: [WorkPersonChoice], cycles: [WorkCycle],
        labels: [String: WorkLabel], milestones: [PlanningMilestone]
    ) -> [TaskGroup] {
        let showEmpty = display.showEmptyGroups
        switch display.groupBy {
        case .none:
            return [TaskGroup(id: "all", title: "All", mark: .none, rows: rows)]
        case .status:
            let present = Set(rows.map(\.status))
            return statusOrder
                .filter { present.contains($0) || (display.showEmptyGroups && $0 != .triage && $0 != .duplicate) }
                .map { status in
                    TaskGroup(id: "status:\(status.rawValue)", title: status.label, mark: .status(status),
                              rows: rows.filter { $0.status == status }, patch: WorkPatch(status: status))
                }
        case .priority:
            let present = Set(rows.map(\.priority))
            return [TaskPriority.urgent, .high, .medium, .low, .none]
                .filter { present.contains($0.rawValue) || display.showEmptyGroups }
                .map { priority in
                    TaskGroup(id: "priority:\(priority.rawValue)", title: priority.label, mark: .priority(priority),
                              rows: rows.filter { $0.priority == priority.rawValue },
                              patch: WorkPatch(priority: priority.rawValue))
                }
        case .due:
            let buckets: [TaskBucket] = [.overdue, .today, .thisWeek, .later, .noDate]
            let keyed = Dictionary(grouping: rows) { TaskBucket.of($0, now: now, blocking: false) }
            return buckets
                .filter { keyed[$0] != nil || display.showEmptyGroups }
                .map { bucket in
                    TaskGroup(id: "due:\(bucket.rawValue)", title: bucket.title, mark: .bucket(bucket),
                              rows: keyed[bucket] ?? [], patch: bucket == .noDate ? WorkPatch(dueAtMs: .clear) : nil)
                }
        case .owner:
            var groups: [TaskGroup] = []
            let mine = rows.filter(\.ownerIsSelf)
            if !mine.isEmpty || display.showEmptyGroups {
                groups.append(TaskGroup(id: "owner:self", title: "Me", mark: .owner(AvatarFace(kind: .me, name: "Me")),
                                        rows: mine, patch: WorkPatch(owner: .myself)))
            }
            let named = Dictionary(grouping: rows.filter { !$0.ownerIsSelf && $0.ownerPersonId != nil }) { $0.ownerPersonId ?? "" }
            let ids = display.showEmptyGroups ? people.map(\.id) : Array(named.keys)
            let names = ids.map { id in (id: id, name: people.first { $0.id == id }?.name ?? named[id]?.first?.ownerName ?? "Someone") }
            for (id, name) in names.sorted(by: byName) {
                groups.append(TaskGroup(id: "owner:\(id)", title: name,
                                        mark: .owner(AvatarFace(kind: .person(id), name: name)),
                                        rows: named[id] ?? [], patch: WorkPatch(owner: .person(id))))
            }
            let nobody = rows.filter { !$0.ownerIsSelf && $0.ownerPersonId == nil }
            if !nobody.isEmpty || display.showEmptyGroups {
                groups.append(TaskGroup(id: "owner:nobody", title: "No owner",
                                        mark: .owner(AvatarFace(kind: .unassigned, name: "No owner")),
                                        rows: nobody, patch: WorkPatch(owner: .nobody)))
            }
            return groups
        case .project:
            let keyed = Dictionary(grouping: rows) { $0.projectId ?? "" }
            let listed = display.showEmptyGroups
                ? projects.filter { $0.status != .completed }.map(\.id)
                : keyed.keys.filter { !$0.isEmpty }
            var groups = listed
                .map { id in (id: id, name: projects.first { $0.id == id }?.title ?? keyed[id]?.first?.projectTitle ?? "Project") }
                .sorted(by: byName)
                .map { id, title in
                    TaskGroup(id: "project:\(id)", title: title, mark: .project, rows: keyed[id] ?? [],
                              patch: WorkPatch(projectId: .set(id)))
                }
            if keyed[""] != nil || display.showEmptyGroups {
                groups.append(TaskGroup(id: "project:none", title: "No project", mark: .project, rows: keyed[""] ?? [],
                                        patch: WorkPatch(projectId: .clear)))
            }
            return groups
        case .meeting:
            let keyed = Dictionary(grouping: rows) { $0.sourceMeetingId ?? "" }
            var groups = keyed.keys.filter { !$0.isEmpty }
                .sorted { left, right in
                    let (a, b) = (keyed[left]?.first?.createdAtMs ?? 0, keyed[right]?.first?.createdAtMs ?? 0)
                    return a != b ? a > b : left < right
                }
                .map { id in
                    TaskGroup(id: "meeting:\(id)", title: keyed[id]?.first?.sourceMeetingTitle ?? "Meeting",
                              mark: .meeting, rows: keyed[id] ?? [])
                }
            if let loose = keyed[""] {
                groups.append(TaskGroup(id: "meeting:none", title: "Not from a meeting", mark: .meeting, rows: loose))
            }
            return groups
        case .cycle:
            let keyed = Dictionary(grouping: rows) { $0.cycle ?? -1 }
            let listed = showEmpty
                ? Set(cycles.filter { $0.state != .past }.map(\.number)).union(keyed.keys.filter { $0 >= 0 })
                : Set(keyed.keys.filter { $0 >= 0 })
            var groups = listed.sorted().map { number in
                let name = cycles.first { $0.number == number }?.name
                return TaskGroup(id: "cycle:\(number)", title: name.map { "Cycle \(number): \($0)" } ?? "Cycle \(number)",
                                 mark: .cycle, rows: keyed[number] ?? [], patch: WorkPatch(cycle: .set(number)))
            }
            if keyed[-1] != nil || showEmpty {
                groups.append(TaskGroup(id: "cycle:none", title: "No cycle", mark: .cycle, rows: keyed[-1] ?? [],
                                        patch: WorkPatch(cycle: .clear)))
            }
            return groups
        case .label:
            var byLabel: [String: [WorkItemRow]] = [:]
            var bare: [WorkItemRow] = []
            for row in rows {
                if row.labelIds.isEmpty { bare.append(row) }
                for id in row.labelIds { byLabel[id, default: []].append(row) }
            }
            let used = Set(byLabel.keys)
            let ids = showEmpty ? used.union(labels.keys) : used
            var groups = ids
                .map { id in (id: id, name: labels[id]?.name ?? "Label") }
                .sorted(by: byName)
                .map { id, name in
                    TaskGroup(id: "label:\(id)", title: name, mark: .label(labels[id]?.hue),
                              rows: byLabel[id] ?? [], patch: WorkPatch(labelIds: [id]),
                              addsLabel: id)
                }
            if !bare.isEmpty || showEmpty {
                groups.append(TaskGroup(id: "label:none", title: "No labels", mark: .label(nil), rows: bare,
                                        patch: WorkPatch(labelIds: [])))
            }
            return groups
        case .milestone:
            let keyed = Dictionary(grouping: rows) { $0.milestoneId ?? "" }
            let byId = Dictionary(milestones.map { ($0.id, $0) }, uniquingKeysWith: { first, _ in first })
            let present = keyed.keys.filter { !$0.isEmpty }
            let shownIds = Set(showEmpty ? present + milestones.filter { $0.status != .done }.map(\.id) : present)
            var groups = shownIds
                .map { id in (id: id, name: byId[id]?.title ?? "Milestone") }
                .sorted(by: byName)
                .map { id, title in
                    var patch = WorkPatch(milestoneId: .set(id))
                    if let project = byId[id]?.projectId { patch.projectId = .set(project) }
                    return TaskGroup(id: "milestone:\(id)", title: title, mark: .milestone, rows: keyed[id] ?? [],
                                     patch: patch)
                }
            if keyed[""] != nil || showEmpty {
                groups.append(TaskGroup(id: "milestone:none", title: "No milestone", mark: .milestone,
                                        rows: keyed[""] ?? [], patch: WorkPatch(milestoneId: .clear)))
            }
            return groups
        }
    }

    /// Names in Finder order; one name shared by two falls back to the id, so
    /// groups keep one order from launch to launch.
    private static func byName(_ left: (id: String, name: String), _ right: (id: String, name: String)) -> Bool {
        switch left.name.localizedStandardCompare(right.name) {
        case .orderedAscending: true
        case .orderedDescending: false
        case .orderedSame: left.id < right.id
        }
    }

    /// My work: the open tasks `belongs` picks, by what presses first, under the ones
    /// today's plan picked, in the order they were picked. Waits whose day
    /// to ask has come lead the rest, the longest waiting first.
    static func myWork(_ rows: [WorkItemRow], now: Int64, focus: [String] = [],
                       belongs: (WorkItemRow) -> Bool) -> [TaskGroup] {
        let shown = Filter(WorkQuery(), now: now)
        let open = rows.filter { belongs($0) && $0.status.isOpen && shown.matches($0) }
        let byId = Dictionary(open.map { ($0.id, $0) }, uniquingKeysWith: { first, _ in first })
        let focused = focus.compactMap { byId[$0] }
        let picked = Set(focused.map(\.id))
        let rest = open.filter { !picked.contains($0.id) }
        let asks = { (row: WorkItemRow) in row.followUpAtMs.map { $0 <= now } == true }
        let asking = rest.filter(asks)
        let keyed = Dictionary(grouping: ordered(rest.filter { !asks($0) }, by: .due)) {
            TaskBucket.of($0, now: now, blocking: true)
        }
        let follow = asking.isEmpty ? [] : [TaskGroup(
            id: "bucket:\(TaskBucket.followUp.rawValue)", title: TaskBucket.followUp.title, mark: .bucket(.followUp),
            rows: asking.sorted { ($0.followUpAtMs ?? 0, $0.number) < ($1.followUpAtMs ?? 0, $1.number) })]
        let buckets = follow + TaskBucket.allCases.compactMap { bucket -> TaskGroup? in
            guard let rows = keyed[bucket] else { return nil }
            return TaskGroup(id: "bucket:\(bucket.rawValue)", title: bucket.title, mark: .bucket(bucket), rows: rows)
        }
        guard !focused.isEmpty else { return buckets }
        return [TaskGroup(id: "focus", title: "Focus", mark: .focus, rows: focused)] + buckets
    }

    /// What to pick up next: Todo tasks that nothing open blocks, out of
    /// snooze, most urgent first, as `sona work ready` lists them.
    static func ready(_ rows: [WorkItemRow], now: Int64) -> [TaskGroup] {
        let shown = Filter(WorkQuery(statuses: [.notStarted]), now: now)
        let ready = rows.filter { shown.matches($0) && $0.blockedByOpenCount == 0 }
        return [TaskGroup(id: "ready", title: "Ready", mark: .none, rows: ordered(ready, by: .priority))]
    }
}

/// Dates a person can pick or type for a due date or a snooze.
enum TaskDates {
    static func now() -> Int64 { milliseconds(.now) }

    static func milliseconds(_ date: Date) -> Int64 { Int64((date.timeIntervalSince1970 * 1000).rounded()) }

    /// The start of the day `offset` days from today, plus `hour`.
    static func day(_ offset: Int, hour: Int = 17, from date: Date = .now) -> Int64 {
        let calendar = Calendar.current
        let start = calendar.startOfDay(for: date)
        let day = calendar.date(byAdding: .day, value: offset, to: start) ?? start
        let moment = calendar.date(bySettingHour: hour, minute: 0, second: 0, of: day) ?? day
        return milliseconds(moment)
    }

    /// The next given weekday (1 Sunday … 7 Saturday) after today.
    static func next(weekday: Int, hour: Int = 17) -> Int64 {
        let calendar = Calendar.current
        let today = calendar.component(.weekday, from: .now)
        let ahead = (weekday - today + 7) % 7
        return day(ahead == 0 ? 7 : ahead, hour: hour)
    }

    /// Three hours from now on the hour, while that is still today.
    static func laterToday() -> Int64? {
        let calendar = Calendar.current
        guard let hour = calendar.dateInterval(of: .hour, for: .now.addingTimeInterval(3 * 3600))?.end,
              calendar.isDateInToday(hour)
        else { return nil }
        return milliseconds(hour)
    }

    /// A date written in words, "fri", "nov 20", "in 3 days", when the system
    /// reads one; 5 pm that day, like the dates the pickers offer.
    static func parse(_ text: String) -> Int64? {
        let trimmed = text.trimmingCharacters(in: .whitespaces)
        guard trimmed.count >= 2,
              let detector = try? NSDataDetector(types: NSTextCheckingResult.CheckingType.date.rawValue),
              let match = detector.firstMatch(in: trimmed, range: NSRange(trimmed.startIndex..., in: trimmed)),
              let date = match.date
        else { return nil }
        return day(0, hour: 17, from: date)
    }

    static func label(_ milliseconds: Int64, now: Int64) -> String {
        let days = PlanningFormat.days(from: now, to: milliseconds)
        return switch days {
        case -1: "Yesterday"
        case 0: "Today"
        case 1: "Tomorrow"
        case 2...6: PlanningFormat.moment(milliseconds).formatted(.dateTime.weekday(.wide))
        default: PlanningFormat.day(milliseconds)
        }
    }

    /// "2h", "3d", "Nov 3": how long ago, as tight as a row's meta column.
    static func ago(_ milliseconds: Int64, now: Int64) -> String {
        let minutes = max(0, (now - milliseconds) / 60_000)
        if minutes < 1 { return "now" }
        if minutes < 60 { return "\(minutes)m" }
        if minutes < 24 * 60 { return "\(minutes / 60)h" }
        if minutes < 7 * 24 * 60 { return "\(minutes / (24 * 60))d" }
        return PlanningFormat.day(milliseconds)
    }
}
