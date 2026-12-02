import Combine
import EventKit
import Foundation

/// EventKit values do not leave the executor that owns their store.
private actor PhoneCalendarReader {
    private let store = EKEventStore()

    func upcoming(requestAccess: Bool) async throws -> [PhoneCalendar.Event]? {
        if requestAccess, EKEventStore.authorizationStatus(for: .event) == .notDetermined {
            _ = try await store.requestFullAccessToEvents()
        }
        guard EKEventStore.authorizationStatus(for: .event) == .fullAccess else { return nil }
        let now = Date()
        let predicate = store.predicateForEvents(withStart: now, end: now.addingTimeInterval(7 * 86400), calendars: nil)
        return store.events(matching: predicate).filter { !$0.isAllDay && $0.endDate > now }
            .sorted { $0.startDate < $1.startDate }
            .map { PhoneCalendar.Event(title: $0.title, startDate: $0.startDate, manifest: .init($0)) }
    }
}

@MainActor
final class PhoneCalendar: ObservableObject {
    struct Event: Sendable {
        let title: String?
        let startDate: Date
        let manifest: DeviceRecordingManifest.CalendarEvent
    }

    @Published private(set) var events: [Event] = []
    @Published private(set) var loading = false
    @Published private(set) var error: String?
    private let reader = PhoneCalendarReader()
    private var reading: Task<Void, Never>?
    private var shouldRequestAccess = false
    static let enabledKey = "sona.calendar.enabled"

    private var enabled: Bool { UserDefaults.standard.bool(forKey: Self.enabledKey) }

    func refresh(requestAccess: Bool = false) async {
        guard enabled else { clear(); return }
        if requestAccess, EKEventStore.authorizationStatus(for: .event) == .notDetermined {
            shouldRequestAccess = true
        }
        if let reading { await reading.value; return }
        let task = Task { await read() }
        reading = task
        await task.value
        reading = nil
    }

    private func read() async {
        loading = true
        defer { loading = false }
        repeat {
            guard enabled else { clear(); return }
            let requestAccess = shouldRequestAccess
            shouldRequestAccess = false
            do {
                let next = try await reader.upcoming(requestAccess: requestAccess)
                guard enabled else { clear(); return }
                events = next ?? []
                error = next == nil ? NSLocalizedString("calendar.denied", comment: "") : nil
            } catch {
                guard enabled else { clear(); return }
                self.error = error.localizedDescription
            }
        } while shouldRequestAccess
    }

    private func clear() {
        if !events.isEmpty { events = [] }
        if error != nil { error = nil }
        shouldRequestAccess = false
    }
}

extension DeviceRecordingManifest.CalendarEvent {
    /// What EventKit says about the event, unreduced, so the desktop reads it with the
    /// same helpers it reads its own calendar with.
    init(_ event: EKEvent) {
        self.init(
            identifier: event.calendarItemIdentifier,
            title: event.title ?? "",
            start_utc_ms: Int64(event.startDate.timeIntervalSince1970 * 1000),
            end_utc_ms: Int64(event.endDate.timeIntervalSince1970 * 1000),
            attendees: (event.attendees ?? []).map { participant in
                Attendee(
                    name: participant.name,
                    status: participant.participantStatus.rawValue,
                    is_self: participant.isCurrentUser,
                    url: participant.url.absoluteString
                )
            },
            location: event.location,
            place: event.structuredLocation?.geoLocation.map { pin in
                Place(
                    title: event.structuredLocation?.title,
                    latitude: pin.coordinate.latitude,
                    longitude: pin.coordinate.longitude
                )
            }
        )
    }
}
