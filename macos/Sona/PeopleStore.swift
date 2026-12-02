import AppKit
import Foundation
import Observation

/// Which of the three people screens is up. An organization is not a fourth
/// kind of noun: it is a slice of the list, reached from a label on it or on a
/// person's page.
enum PeopleRoute: Equatable {
    case list
    case person(String)
    case organization(String)
}
struct PeopleArtifactChange: Decodable {
    let sessionId: String?
    let revision: UInt64
    let personIds: Set<String>?
    let workChoicesChanged: Bool?
}


/// Something the shell itself refused, in the one sentence a reader can act on.
/// Used where there is no remote error to quote: a label that committed while
/// the voice behind it was not kept.
struct PersonFailure: LocalizedError {
    let message: String

    var errorDescription: String? { message }
}

/// People, one person, one organization, and everything the corpus answers
/// about them.
///
/// One store for the three screens because they are one read of one corpus:
/// every write returns the revision the next write must carry, and the two
/// meeting events that change a person change the list and the page alike.
/// Reads are guarded by a generation counter, so an answer to a question the
/// screen has moved on from never lands.
@MainActor
@Observable
final class PeopleStore {
    /// Everybody Sona knows, or nil until the first read answers.
    private(set) var entries: [PersonListEntry]?
    /// The list could not be read. Not the same answer as an empty corpus.
    private(set) var listFailed = false
    /// The corpus revision the list was read at.
    private(set) var revision: UInt64 = 0

    private(set) var detail: PersonDetail?
    private(set) var detailFailed = false
    /// The revision `person_detail` answered with, which is what this page's
    /// writes carry.
    private(set) var detailRevision: UInt64 = 0
    var photoRevision: UInt64 { max(revision, detailRevision) }
    private(set) var organization: OrganizationDetail?
    private(set) var organizationFailed = false
    /// Every company the people are at, or nil until the first read answers.
    private(set) var companies: [CompanySummary]?
    /// The companies could not be read. Not the same answer as none.
    private(set) var companiesFailed = false

    /// The meetings a manual link can reach, read a page at a time.
    private(set) var linkPicker = LinkPicker()
    /// Two saved voices from different models cannot be combined. The merge
    /// waits here until the reader says which one the merged person keeps.
    private(set) var voiceConflict: VoiceConflict?
    /// What the last Regenerate did, until the next one or the page changes.
    private(set) var summaryOutcome: PersonSummaryOutcome?

    private(set) var route: PeopleRoute = .list
    /// A write is out. Every verb on the page is held until it answers.
    private(set) var busy = false
    /// The last thing the core could not do, shown until the next success.
    private(set) var error: String?

    @ObservationIgnored let core: Core
    @ObservationIgnored private let photos: PersonPhotoStore
    @ObservationIgnored private var photoChooser: PersonPhotoChooser?
    /// The Contacts picker a person's page attaches a contact through.
    @ObservationIgnored let contactPicker = PersonContactPicker()
    /// Reads are stamped: an answer for a person the screen has left is
    /// dropped rather than drawn over the one it moved to.
    @ObservationIgnored private var generation: UInt64 = 0
    @ObservationIgnored private var refreshTask: Task<Void, Never>?
    @ObservationIgnored private var listDirty = false
    @ObservationIgnored private var companiesDirty = false
    @ObservationIgnored private var routeDirty = false
    @ObservationIgnored private var routeReading = false
    @ObservationIgnored private var detailRevisionFloor: UInt64 = 0

    init(core: Core, photos: PersonPhotoStore) {
        self.core = core
        self.photos = photos
        core.observe(CoreEvent.peopleArtifactChanged) { [weak self] line in self?.artifactChanged(line) }
        core.observe(CoreEvent.peopleMeetingRemoved) { [weak self] line in
            self?.meetingChanged(line, updatesList: true)
        }
        for event in [CoreEvent.meetingTranscriptChanged, CoreEvent.meetingSessionChanged] {
            core.observe(event) { [weak self] line in self?.meetingChanged(line, updatesList: false) }
        }
    }

    /// The first load, once the core is up.
    func start() async {
        await reread()
    }

    // MARK: - Navigation

    func openPerson(_ personId: String) {
        guard route != .person(personId) else { return }
        route = .person(personId)
        clearPerson()
        navigate()
    }

    func openOrganization(_ name: String) {
        guard route != .organization(name) else { return }
        route = .organization(name)
        organization = nil
        organizationFailed = false
        navigate()
    }

    /// The loaded lists stay visible when returning from a detail route.
    func toList() {
        route = .list
        clearPerson()
        organization = nil
        organizationFailed = false
        navigate()
    }

    func reload() {
        invalidate(list: true, companies: true, page: true)
    }

    private func reread() async {
        reload()
        await refreshTask?.value
    }

    private func navigate() {
        generation += 1
        detailRevisionFloor = 0
        invalidate(list: entries == nil || listFailed, companies: companies == nil || companiesFailed,
                   page: route != .list)
    }

    private func artifactChanged(_ line: Data) {
        guard let event: PeopleArtifactChange = try? Core.payload(line) else { reload(); return }
        if let ids = event.personIds {
            let page: Bool
            switch route {
            case .list: page = false
            case let .person(id):
                page = ids.contains(id)
                if !page {
                    detailRevisionFloor = max(detailRevisionFloor, event.revision)
                    if !routeDirty, !routeReading, detail != nil {
                        detailRevision = max(detailRevision, detailRevisionFloor)
                    }
                }
            case .organization: page = organization == nil || organization?.people.contains { ids.contains($0.id) } == true
            }
            invalidate(list: true, companies: true, page: page)
        } else if event.sessionId != nil {
            meetingChanged(line, updatesList: true)
        } else {
            reload()
        }
    }

    private func meetingChanged(_ line: Data, updatesList: Bool) {
        let event: PeopleArtifactChange? = try? Core.payload(line)
        guard let id = event?.sessionId else { reload(); return }
        let page: Bool
        switch route {
        case .list: page = false
        case let .person(personId):
            page = detail?.links.contains { $0.id == id } != false || event?.personIds?.contains(personId) == true
        case .organization:
            page = organization?.recentMeetings.contains { $0.id == id } != false
                || organization?.openLoops.contains { $0.meetingId == id } == true
                || organization?.people.contains { event?.personIds?.contains($0.id) == true } == true
        }
        let membershipChanged = event?.personIds?.isEmpty == false
        invalidate(list: updatesList || membershipChanged || (page && entries?.contains { $0.lastMeeting?.sessionId == id } == true),
                   companies: updatesList || membershipChanged, page: page)
    }

    private func invalidate(list: Bool, companies: Bool, page: Bool) {
        listDirty = listDirty || list
        companiesDirty = companiesDirty || companies
        routeDirty = routeDirty || page
        guard refreshTask == nil, listDirty || (companiesDirty && route == .list) || routeDirty else { return }
        refreshTask = Task { [weak self] in
            guard let self else { return }
            await self.readChanges()
        }
    }

    private func readChanges() async {
        defer { refreshTask = nil }
        while listDirty || (companiesDirty && route == .list) || routeDirty {
            let stamp = generation
            let list = listDirty
            let companies = companiesDirty && route == .list
            let page = routeDirty ? route : .list
            listDirty = false
            if companies { companiesDirty = false }
            routeDirty = false
            routeReading = page != .list
            async let listed: Void = list ? loadList() : ()
            async let companiesRead: Void = companies ? loadCompanies() : ()
            switch page {
            case .list: break
            case let .person(id): await loadDetail(id, stamp)
            case let .organization(name): await loadOrganization(name, stamp)
            }
            _ = await (listed, companiesRead)
            routeReading = false
        }
    }

    private func clearPerson() {
        detail = nil
        detailFailed = false
        linkPicker = LinkPicker()
        voiceConflict = nil
    }

    // MARK: - Reads

    private func loadList() async {
        do {
            let result: PeopleListResult = try await core.request("people_list")
            let before = entries
            entries = result.entries
            revision = result.revision
            listFailed = false
            if case .organization = route, let organization {
                let name = organization.name.lowercased()
                let previous = Set((before ?? []).filter { $0.person.organization?.lowercased() == name }.map(\.id))
                let current = Set(result.entries.filter { $0.person.organization?.lowercased() == name }.map(\.id))
                if previous != current { routeDirty = true }
            } else if case let .person(id) = route, let detail, !routeReading {
                let entry = result.entries.first { $0.id == id }
                let old = before?.first { $0.id == id }
                if entry?.meetingsCount != old?.meetingsCount || entry?.suggestedCount != old?.suggestedCount
                    || entry?.confirmedCount != old?.confirmedCount || (entry == nil && old != nil && detail.person.id == id) {
                    routeDirty = true
                }
            }
        } catch {
            listFailed = true
        }
    }

    private func loadDetail(_ personId: String, _ stamp: UInt64) async {
        do {
            let result: PersonDetailResult = try await core.request("person_detail", ["personId": personId])
            guard stamp == generation else { return }
            detail = result.detail
            detailRevision = routeDirty ? result.revision : max(result.revision, detailRevisionFloor)
            detailFailed = false
        } catch {
            guard stamp == generation else { return }
            detailFailed = true
        }
    }


    /// The label on a chip and the slug in a link are the same key: the
    /// command slugifies whatever it is given, so neither side derives one.
    private func loadOrganization(_ name: String, _ stamp: UInt64) async {
        do {
            let result: OrganizationDetailResult = try await core.request("organization_detail", ["slug": name])
            guard stamp == generation else { return }
            organization = result.detail
            organizationFailed = false
        } catch {
            guard stamp == generation else { return }
            organizationFailed = true
        }
    }

    private func loadCompanies() async {
        do {
            let result: CompaniesListResult = try await core.request("companies_list")
            companies = result.companies
            companiesFailed = false
        } catch {
            companiesFailed = true
        }
    }

    /// The first page of meetings a manual link can reach: the newest ones
    /// this person is not on already, narrowed by the title they typed.
    func loadLinkCandidates(query: String = "") {
        linkPicker = LinkPicker(query: query, state: .loading())
        Task { await readLinkCandidates(after: nil) }
    }

    /// The next page of the same picker.
    func loadMoreLinkCandidates() {
        guard case let .loaded(rows, cursor) = linkPicker.state, let cursor else { return }
        linkPicker.state = .loading(more: rows)
        Task { await readLinkCandidates(after: cursor) }
    }

    private func readLinkCandidates(after cursor: Int64?) async {
        let picker = linkPicker
        let linked = Set((detail?.links ?? []).map(\.id))
        let request: [String: JSONValue] = [
            "limit": .number(50),
            "cursorUtcMs": cursor.map { .number(Double($0)) } ?? .null,
            "filter": .object(["titleQuery": .string(picker.query)]),
        ]
        do {
            let page: LinkCandidatePage = try await core.request("meeting_list", request)
            guard linkPicker.query == picker.query else { return }
            let earlier = linkPicker.state.rows
            let rows = earlier + page.entries.filter { !linked.contains($0.sessionId) }
            // The next cursor is the last row read, linked or not: a page of
            // already-linked meetings still moves the picker on.
            let next = page.hasMore ? page.entries.last?.createdAtUtcMs : nil
            linkPicker.state = .loaded(rows, next: next)
        } catch {
            guard linkPicker.query == picker.query else { return }
            linkPicker.state = .failed(Self.message(error), earlier: linkPicker.state.rows)
        }
    }

    /// Everybody in one meeting's roster, read against every meeting before
    /// it. The band a meeting shows above its notes.
    func meetingContext(_ sessionId: String) async -> [PersonMeetingContextRow] {
        do {
            let result: PersonMeetingContextResult = try await core.request(
                "meeting_people_context", ["sessionId": sessionId])
            error = nil
            return result.rows
        } catch {
            self.error = Self.message(error)
            return []
        }
    }

    // MARK: - Writes

    /// A rename is one value with a receipt behind it, so there is no
    /// confirmation and no Save: the field commits when it is left.
    func rename(to displayName: String) {
        guard case let .person(personId) = route else { return }
        write { revision, core in
            let request = PersonRenameRequest(
                personId: personId, displayName: displayName, expectedRevision: revision)
            return try await core.request("person_rename", ["request": request])
        }
    }

    /// The emails calendar invites match this person by, as a whole list.
    func setEmails(_ calendarEmails: [String]) {
        guard case let .person(personId) = route else { return }
        struct Params: Encodable { let personId: String; let calendarEmails: [String] }
        write { _, core in
            try await core.request(
                "person_emails_set", Params(personId: personId, calendarEmails: calendarEmails))
        }
    }

    /// Other names, role, organization or notes. A field left nil stays as
    /// it is; an empty one is cleared.
    func setProfile(aliases: [String]? = nil, role: String? = nil, organization: String? = nil, notes: String? = nil) {
        guard case let .person(personId) = route else { return }
        struct Params: Encodable {
            let personId: String
            let aliases: [String]?
            let role: String?
            let organization: String?
            let notes: String?
        }
        write { _, core in
            try await Self.namesTaken("Someone else already goes by one of these names.") {
                try await core.request(
                    "person_profile_set",
                    Params(personId: personId, aliases: aliases, role: role, organization: organization, notes: notes))
            }
        }
    }

    /// A person made by hand, before any meeting names them; their page
    /// opens once they exist.
    func create(named displayName: String) {
        write(
            { _, core in
                try await Self.namesTaken("Someone is already called \(displayName).") {
                    try await core.request("person_create", ["displayName": displayName])
                }
            },
            then: { store, result in
                guard let id = result.person?.id else { return store.reload() }
                store.openPerson(id)
            })
    }

    /// Neither write carries a revision, so the core's stale-revision refusal
    /// can only mean a name another person already has.
    private static func namesTaken(
        _ sentence: String, _ write: () async throws -> PeopleMutationResult
    ) async throws -> PeopleMutationResult {
        do {
            return try await write()
        } catch let error as CoreError where error.remote(as: PeopleCommandError.self) == .staleRevision {
            throw PersonFailure(message: sentence)
        }
    }

    func choosePhotoSource() {
        guard !busy, case let .person(personId) = route,
              let person = detail?.person, person.id == personId else { return }
        if let photoChooser {
            photoChooser.showWindow(nil)
            return
        }
        let chooser = PersonPhotoChooser(
            core: core, personId: personId, name: person.displayName, revision: detailRevision,
            saved: { [weak self] in self?.photos.invalidate(); self?.reload() },
            closed: { [weak self] in self?.photoChooser = nil })
        photoChooser = chooser
        chooser.present()
    }

    func removeAvatar() {
        guard !busy, case let .person(personId) = route else { return }
        busy = true
        let revision = detailRevision
        act { [self] in
            defer { busy = false }
            let request = PersonAvatarSetRequest(
                personId: personId, expectedRevision: revision, pngBase64: nil,
                provenance: nil, originalBase64: nil)
            do {
                let _: PersonAvatarResult = try await core.request("person_avatar_set", ["request": request])
                photos.invalidate()
                await reread()
            } catch {
                await reread()
                throw error
            }
        }
    }

    /// Opens the Contacts picker. The contact picked there is the only one
    /// that ever reaches this person.
    func chooseContact() {
        guard !busy, case let .person(personId) = route,
              let person = detail?.person, person.id == personId else { return }
        contactPicker.present(fallbackName: person.displayName) { [weak self] card in
            guard let self else { return }
            guard let card else {
                error = "That contact has nothing besides a name to add."
                return
            }
            setContact(card, for: personId)
        }
    }

    func removeContact() {
        guard case let .person(personId) = route else { return }
        setContact(nil, for: personId)
    }

    private func setContact(_ card: PersonContactCard?, for personId: String) {
        guard !busy, route == .person(personId) else { return }
        write { revision, core in
            let request = PersonContactSetRequest(personId: personId, expectedRevision: revision, contact: card)
            return try await core.request("person_contact_set", ["request": request])
        }
    }

    /// Merging keeps both records' samples, which is what merging two records
    /// of one person means, and follows whatever the merge left behind. Two
    /// saved voices from different models cannot be combined; that merge
    /// stops to ask which voice survives, and `resolveVoiceConflict` finishes
    /// it.
    func merge(into targetPersonId: String) {
        merge(into: targetPersonId, voice: .combineCompatible)
    }

    func resolveVoiceConflict(keepSource: Bool) {
        guard let conflict = voiceConflict else { return }
        voiceConflict = nil
        merge(into: conflict.targetPersonId, voice: keepSource ? .replaceTargetWithSource : .discardSource)
    }

    func dismissVoiceConflict() {
        voiceConflict = nil
    }

    private func merge(into targetPersonId: String, voice: PersonVoiceResolution) {
        guard case let .person(personId) = route else { return }
        let targetName = entries?.first { $0.person.id == targetPersonId }?.person.displayName
        write(
            { revision, core in
                let request = PersonMergeRequest(
                    sourcePersonId: personId,
                    targetPersonId: targetPersonId,
                    expectedRevision: revision,
                    voiceProfileResolution: voice)
                return try await core.request("person_merge", ["request": request])
            },
            then: { store, result in
                store.follow(result.person?.id ?? targetPersonId)
            },
            refused: { store, refusal in
                guard refusal == .profileModelIncompatible, voice == .combineCompatible else { return false }
                store.voiceConflict = VoiceConflict(
                    targetPersonId: targetPersonId, targetName: targetName ?? "the other person")
                return true
            })
    }

    func delete() {
        guard case let .person(personId) = route else { return }
        write(
            { revision, core in
                let request = PersonDeleteRequest(personId: personId, expectedRevision: revision)
                return try await core.request("person_delete", ["request": request])
            },
            then: { store, _ in store.toList() })
    }

    /// Moves the chosen evidence onto another person, new or existing, and
    /// follows a newly created one.
    func split(
        to target: PersonSplitTarget,
        meetingIds: [String],
        aliases: [String],
        calendarEmails: [String],
        documentIds: [String]
    ) {
        guard case let .person(personId) = route else { return }
        write(
            { revision, core in
                let request = PersonSplitRequest(
                    sourcePersonId: personId,
                    target: target,
                    meetingIds: meetingIds,
                    aliases: aliases,
                    calendarEmails: calendarEmails,
                    documentIds: documentIds,
                    expectedRevision: revision)
                return try await core.request("person_split", ["request": request])
            },
            then: { store, result in
                guard let split = result.person?.id, split != personId else {
                    store.reload()
                    return
                }
                store.follow(split)
            })
    }

    func confirmLink(_ meetingId: String) {
        link("link_confirm", meetingId)
    }

    func removeLink(_ meetingId: String) {
        link("link_remove", meetingId)
    }

    /// You say this meeting was with this person: the strongest evidence there
    /// is, and the only kind Sona never guesses at.
    func addManualLink(_ meetingId: String) {
        linkPicker = LinkPicker()
        link("link_add_manual", meetingId)
    }

    private func link(_ method: String, _ meetingId: String) {
        guard case let .person(personId) = route else { return }
        write { revision, core in
            let request = LinkRequest(
                meetingId: meetingId, personId: personId, expectedRevision: revision)
            return try await core.request(method, ["request": request])
        }
    }

    /// One model call over this person's own evidence. The core says what
    /// the call did; a paragraph that did not change is reported as such
    /// rather than shown again as if it were new.
    func regenerateSummary() {
        guard case let .person(personId) = route else { return }
        busy = true
        summaryOutcome = nil
        act { [self] in
            defer { busy = false }
            let result: PersonSummaryRegenerateResult = try await core.request(
                "person_summary_regenerate", ["personId": personId])
            guard route == .person(personId) else { return }
            detail = result.page.detail
            detailRevision = result.page.revision
            summaryOutcome = result.outcome
        }
    }

    /// Sona stops recognising this voice on this Mac. The person's name and
    /// their meetings stay.
    func removeVoiceProfile() {
        guard case let .person(personId) = route else { return }
        busy = true
        act { [self] in
            defer { busy = false }
            let request = VoiceProfileRemovalRequest(
                personId: personId, expectedPeopleRevision: detailRevision)
            let _: VoiceProfileEnrollmentStatus = try await core.request(
                "voice_remove_profile", ["request": request])
            await reread()
        }
    }

    // MARK: - Machinery

    /// Runs one write at the revision the open page was read at, then re-reads.
    /// `then` replaces that re-read for the two verbs that move the page
    /// somewhere else, and owns re-reading wherever it lands. `refused` sees a
    /// refusal first and answers true when it has turned it into a question
    /// for the reader, in which case it is not an error and the page does not
    /// re-read.
    private func write(
        _ operation: @escaping (UInt64, Core) async throws -> PeopleMutationResult,
        then: ((PeopleStore, PeopleMutationResult) -> Void)? = nil,
        refused: ((PeopleStore, PeopleCommandError) -> Bool)? = nil
    ) {
        busy = true
        act { [self] in
            defer { busy = false }
            do {
                let result = try await operation(detailRevision, core)
                if let then {
                    then(self, result)
                } else {
                    await reread()
                }
            } catch {
                if let refused, let refusal = (error as? CoreError)?.remote(as: PeopleCommandError.self),
                   refused(self, refusal)
                {
                    return
                }
                // A refusal is itself a fact about the corpus — usually that
                // it moved — so the page re-reads before the reader decides
                // what to do about it.
                await reread()
                throw error
            }
        }
    }

    /// Opens another person after a merge or a split moved this page.
    private func follow(_ personId: String) {
        route = .person(personId)
        clearPerson()
        reload()
        navigate()
    }

    /// Runs one action: clears the error it started with on success, and on
    /// failure keeps the sentence the command earned.
    private func act(_ work: @escaping @MainActor () async throws -> Void) {
        Task {
            do {
                try await work()
                error = nil
            } catch {
                self.error = Self.message(error)
            }
        }
    }

    /// The core's own refusal where there is one, and what the transport said
    /// otherwise.
    static func message(_ error: Error) -> String {
        if let error = error as? CoreError, let refusal = error.remote(as: PeopleCommandError.self) {
            return refusal.message
        }
        return error.localizedDescription
    }
}

/// The speakers in one meeting that Sona cannot put a name to, and the three
/// answers a reader can give: this is that person, no it is this one, or take
/// the name off and forget the voice.
///
/// Per session, so the shell can hold one beside a meeting without the people
/// list paying for it. Every revision a request carries is read back
/// immediately before that request: the identify half moves the meeting and
/// the corpus on, so a second write from an older snapshot would be refused.
@MainActor
@Observable
final class VoiceIdentityStore {
    /// Which question the sheet is asking.
    enum Question: Equatable {
        /// A speaker with nobody behind them yet.
        case label(String)
        /// A speaker whose person is wrong.
        case correct(String)

        var speakerId: String {
            switch self {
            case let .label(speakerId), let .correct(speakerId): speakerId
            }
        }

        var isCorrection: Bool {
            if case .correct = self { return true }
            return false
        }
    }

    /// The meeting whose speakers this is about.
    private(set) var sessionId: String?
    /// Every speaker the meeting has, under the name the transcript carries.
    private(set) var speakers: [VoiceIdentitySpeaker] = []
    /// The ones with nobody behind them yet.
    private(set) var unresolved: [VoiceIdentitySpeaker] = []
    /// Waiting speakers whose voice matches someone you named in another
    /// meeting. Only a confirm writes; one is gone once its speaker has a name.
    private(set) var suggestions: [VoiceSpeakerSuggestion] = []
    /// Waiting speakers whose voice other meetings heard and nobody named
    /// there either. Naming the speaker names the meetings kept with it.
    private(set) var sameVoice: [SameVoice] = []
    private(set) var namedByVoice: [VoiceNamedSpeaker] = []
    /// Who a label can point at. Nil until the read answers.
    private(set) var people: [PersonListEntry]?
    private(set) var peopleFailed = false
    private(set) var question: Question?
    /// Marking a speaker unknown deletes the samples kept from it and cannot
    /// be taken back, so the sheet asks first.
    private(set) var confirmingUnknown = false
    private(set) var busy = false
    private(set) var error: String?
    /// Whether the first read for this meeting has answered, either way.
    private(set) var loaded = false

    @ObservationIgnored private let core: Core

    /// The people this meeting already names, from its invite or its links,
    /// whom the label sheet offers first.
    private(set) var inMeeting: Set<String> = []

    init(core: Core) {
        self.core = core
        core.observe(CoreEvent.peopleArtifactChanged) { [weak self] _ in
            guard let self, let sessionId else { return }
            Task { await self.load(sessionId) }
        }
        // Diarization and the voice matcher land with the transcript, so the
        // speakers and their names are re-read when it changes.
        core.observe(CoreEvent.meetingTranscriptChanged) { [weak self] _ in
            guard let self, let sessionId else { return }
            Task { await self.load(sessionId) }
        }
    }

    /// Nothing to read until a session is named; the shell calls `load`.
    func start() async {}

    /// Reads one meeting's speakers, which of them are unresolved, and who
    /// they could be.
    func load(_ sessionId: String) async {
        if self.sessionId != sessionId {
            loaded = false
            speakers = []
            unresolved = []
            suggestions = []
            sameVoice = []
            namedByVoice = []
        }
        self.sessionId = sessionId
        do {
            try await reread(sessionId)
            error = nil
        } catch {
            self.error = PeopleStore.message(error)
        }
        loaded = true
        await loadPeople()
    }

    private func reread(_ sessionId: String) async throws {
        do {
            let status: VoiceIdentityStatus = try await core.request(
                "voice_identity_status", ["sessionId": sessionId])
            let meeting: VoiceIdentityMeeting = try await core.request("meeting_get", ["sessionId": sessionId])
            speakers = meeting.speakers
            let waiting = Set(status.unresolvedActiveSpeakerIds)
            // A status id can name a speaker this read has not seen yet; a
            // count nobody can act on is worse than one refresh late.
            unresolved = meeting.speakers.filter { waiting.contains($0.speakerId) }
            let askable = Set(unresolved.map(\.speakerId))
            suggestions = status.suggestions.filter { askable.contains($0.speakerId) }
            sameVoice = status.sameVoice.filter { askable.contains($0.speakerId) }
            namedByVoice = status.namedByVoice
        } catch {
            speakers = []
            unresolved = []
            suggestions = []
            sameVoice = []
            namedByVoice = []
            throw error
        }
    }

    func loadPeople() async {
        do {
            let result: PeopleListResult = try await core.request("people_list")
            people = result.entries
            peopleFailed = false
        } catch {
            peopleFailed = true
        }
        await loadRoster()
    }

    /// Who the meeting's invite and links name. The sheet still lists
    /// everybody when this cannot be read; it only loses the grouping.
    private func loadRoster() async {
        guard let sessionId else {
            inMeeting = []
            return
        }
        do {
            let result: PersonMeetingContextResult = try await core.request(
                "meeting_people_context", ["sessionId": sessionId])
            guard self.sessionId == sessionId else { return }
            inMeeting = Set(result.rows.map(\.personId))
        } catch {
            guard self.sessionId == sessionId else { return }
            inMeeting = []
        }
    }

    /// Opens the sheet on the first speaker still waiting for a name.
    func askNext() {
        guard let speaker = unresolved.first else { return }
        ask(.label(speaker.speakerId))
    }

    func askCorrection(_ speakerId: String) {
        guard speakers.contains(where: { $0.speakerId == speakerId }) else { return }
        ask(.correct(speakerId))
    }

    /// Every route that changes which speaker the sheet asks about also drops
    /// a pending "mark unknown", so an answer meant for one speaker can never
    /// land on the next.
    func ask(_ question: Question?) {
        confirmingUnknown = false
        self.question = question
    }

    func requestUnknown() {
        confirmingUnknown = true
    }

    func cancelUnknown() {
        confirmingUnknown = false
    }

    func speaker(_ speakerId: String) -> VoiceIdentitySpeaker? {
        speakers.first { $0.speakerId == speakerId }
    }

    func voiceName(_ speakerId: String) -> VoiceNamedSpeaker? {
        namedByVoice.first { $0.speakerId == speakerId }
    }

    func undoVoiceName(_ speakerId: String) {
        guard let sessionId, let named = voiceName(speakerId),
              let expectedSpeaker = speaker(speakerId), !busy else { return }
        busy = true
        act { [self] in
            defer { busy = false }
            let meeting: VoiceIdentityMeeting = try await core.request(
                "meeting_get", ["sessionId": sessionId])
            guard meeting.speakers.first(where: { $0.speakerId == speakerId })?.revision
                == expectedSpeaker.revision else {
                try await reread(sessionId)
                throw PersonFailure(message: "This speaker changed. Try again.")
            }
            let result: MeetingMutationResult = try await core.request(
                "meeting_speaker_rename",
                MeetingRequest.speakerRename(
                    sessionId, revision: Int(meeting.session.revision),
                    speakerId: speakerId, displayName: named.originalDisplayName))
            if let refusal = result.receipt.refusal {
                try await reread(sessionId)
                throw PersonFailure(message: refusal)
            }
            try await reread(sessionId)
            if question?.speakerId == speakerId { ask(nil) }
        }
    }

    /// Names the speaker, and the same voice in the `sameVoice` meetings, and
    /// remembers the voice when asked to.
    ///
    /// The label commits first and moves the meeting on, so a failure in the
    /// enrollment half must not skip the re-read: the sheet would sit on a
    /// speaker that is already named, and the next save would carry a revision
    /// the store has left behind.
    func save(_ target: VoiceIdentityTarget, remember: Bool, sameVoice meetings: [SameVoiceMeeting]) {
        guard let question, let sessionId else { return }
        let others = meetings.map {
            SameVoiceSpeaker(
                sessionId: $0.sessionId, speakerId: $0.speakerId,
                expectedSpeakerRevision: $0.speakerRevision)
        }
        busy = true
        act { [self] in
            defer { busy = false }
            let resolved = try await identify(
                sessionId: sessionId,
                speakerId: question.speakerId,
                action: question.isCorrection ? .correctTo(target) : .label(target, sameVoice: others))
            var failure: Error?
            if remember, let personId = resolved {
                do {
                    try await enroll(personId: personId, sessionId: sessionId, speakerId: question.speakerId)
                } catch {
                    failure = error
                }
            }
            try await reread(sessionId)
            // A correction answers one speaker; labelling walks the queue, so
            // the sheet moves on to whoever is still unnamed.
            ask(question.isCorrection ? nil : unresolved.first.map { .label($0.speakerId) })
            if let failure { throw failure }
        }
    }

    /// Takes the name off this speaker and deletes the samples kept from it.
    func markUnknown() {
        guard let question, let sessionId else { return }
        busy = true
        act { [self] in
            defer { busy = false }
            _ = try await identify(
                sessionId: sessionId, speakerId: question.speakerId, action: .markUnknown)
            try await reread(sessionId)
            ask(nil)
        }
    }

    /// Names a waiting speaker as the person their voice matches: the same
    /// write the sheet makes when that person is picked. A voice that is your
    /// own gets your name, the way renaming it by hand does, and no person.
    func confirm(_ suggestion: VoiceSpeakerSuggestion) {
        guard let sessionId else { return }
        busy = true
        act { [self] in
            defer { busy = false }
            if let personId = suggestion.personId {
                _ = try await identify(
                    sessionId: sessionId,
                    speakerId: suggestion.speakerId,
                    action: .label(.existing(personId: personId), sameVoice: []))
            } else {
                let meeting: VoiceIdentityMeeting = try await core.request(
                    "meeting_get", ["sessionId": sessionId])
                let result: MeetingMutationResult = try await core.request(
                    "meeting_speaker_rename",
                    MeetingRequest.speakerRename(
                        sessionId, revision: Int(meeting.session.revision),
                        speakerId: suggestion.speakerId, displayName: suggestion.displayName))
                if let refusal = result.receipt.refusal {
                    throw PersonFailure(message: refusal)
                }
            }
            try await reread(sessionId)
        }
    }

    private func identify(
        sessionId: String, speakerId: String, action: VoiceIdentityAction
    ) async throws -> String? {
        let people: PeopleListResult = try await core.request("people_list")
        let meeting: VoiceIdentityMeeting = try await core.request("meeting_get", ["sessionId": sessionId])
        let request = VoiceIdentityRequest(
            operationId: UUID().uuidString,
            requestedAtUtcMs: Int64(Date.now.timeIntervalSince1970 * 1000),
            sessionId: sessionId,
            expectedMeetingRevision: meeting.session.revision,
            expectedPeopleRevision: people.revision,
            speakerId: speakerId,
            action: action)
        let result: VoiceIdentityResult = try await core.request(
            "voice_identify_speaker", ["request": request])
        return result.resolvedPersonId
    }

    /// Enrollment needs the speaker's own revision too, and the identify half
    /// has just moved all three, so every one of them is read again here.
    private func enroll(personId: String, sessionId: String, speakerId: String) async throws {
        let people: PeopleListResult = try await core.request("people_list")
        let meeting: VoiceIdentityMeeting = try await core.request("meeting_get", ["sessionId": sessionId])
        guard let speaker = meeting.speakers.first(where: { $0.speakerId == speakerId }) else {
            throw PersonFailure(message: PeopleCommandError.insufficientEnrollmentEvidence.message)
        }
        let request = VoiceProfileEnrollmentRequest(
            personId: personId,
            sessionId: sessionId,
            speakerId: speakerId,
            expectedMeetingRevision: meeting.session.revision,
            expectedSpeakerRevision: speaker.revision,
            expectedPeopleRevision: people.revision,
            consentVersion: 1)
        let status: VoiceProfileEnrollmentStatus = try await core.request(
            "voice_enroll_profile", ["request": request])
        // The label committed and nothing was kept: the one outcome with no
        // refusal behind it, so it says exactly what the refusals say.
        guard status.enrolled else {
            throw PersonFailure(message: PeopleCommandError.insufficientEnrollmentEvidence.message)
        }
    }

    private func act(_ work: @escaping @MainActor () async throws -> Void) {
        Task {
            do {
                try await work()
                error = nil
            } catch {
                self.error = PeopleStore.message(error)
            }
        }
    }
}
