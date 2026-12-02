import Foundation

/// Everything the Privacy screen knows: what Sona may read from other apps,
/// which routes off this Mac are live, how history is stored, and the two
/// one-time moves that brought data here — the legacy import and the identity
/// adoption.
///
/// Each read is independent, so one failure leaves the rest of the page
/// standing: a credential store that will not answer costs the egress chips,
/// not the ceiling.
@MainActor
@Observable
final class PrivacyStore {
    // Context capture.
    private(set) var contextCeiling: ContextPolicy = .none
    private(set) var urlCaptureEnabled = false
    private(set) var ceilingBusy = false
    private(set) var urlCaptureBusy = false
    private(set) var diagnostics: ContextDiagnostics?
    private(set) var diagnosticsBusy = false

    // What any other program on this Mac may do with the corpus.
    private(set) var externalQueryEnabled = false
    private(set) var externalMutationsEnabled = false
    private(set) var externalBusy = false

    // Egress.
    private(set) var cleanupRoute: EgressRoute = .checking
    private(set) var transcriptionRoute: EgressRoute = .checking
    private(set) var cloudSync: PrivacyCloudSyncStatus?
    private(set) var cloudSyncFailed = false

    // History at rest.
    private(set) var storage: StorageStatus?
    private(set) var storageFailure: String?

    // What this Mac holds.
    private(set) var inventory: PrivacyInventory?
    private(set) var inventoryFailed = false
    @ObservationIgnored private var inventoryLoading = false
    @ObservationIgnored private var inventoryStale = false

    // The legacy app's data.
    private(set) var upstream: UpstreamImportStatus?
    private(set) var upstreamBusy = false
    private(set) var upstreamImporting = false
    private(set) var upstreamProgress: UpstreamImportProgress?
    private(set) var upstreamResult: UpstreamImportResult?
    private(set) var upstreamFailure: String?
    /// How many older dictations the import would delete, while the person
    /// chooses between importing anyway and cancelling.
    private(set) var upstreamRemovalsToConfirm: Int?
    /// Seeded once from the first status read, then only ever narrowed, so a
    /// refresh cannot silently tick a box the reader cleared.
    var upstreamSelection = UpstreamImportSelection()
    private var upstreamSelectionSeeded = false

    // The one-time adoption of a previous installation's identity.
    private(set) var identity: IdentityAdoptionReceipt?
    private(set) var identityFailure: String?
    private(set) var identityBusy = false
    /// Set once a rollback has finished. From here the only move is to quit:
    /// the core still holds the moved files open.
    private(set) var identityReverted: IdentityRollbackReceipt?
    private(set) var isPortable = false

    /// The last thing the core could not do, shown until the next success.
    private(set) var error: String?

    @ObservationIgnored private let core: Core
    @ObservationIgnored private var readers = 0
    @ObservationIgnored private var settingsLoaded = false
    @ObservationIgnored private var cleanupRead = 0
    @ObservationIgnored private var transcriptionRead = 0

    init(core: Core) {
        self.core = core
        core.observeSettings(PrivacySettings.self) { [weak self] keys in
            guard let self, readers > 0, settingsLoaded else { return }
            Task { await self.loadSettings(changed: keys) }
        }
        core.observe(CoreEvent.historyStorage) { [weak self] _ in
            guard let self, readers > 0 else { return }
            Task { await self.loadStorage() }
        }
        for event in [
            CoreEvent.meetingRemoved, CoreEvent.meetingArtifactChanged,
            CoreEvent.historyUpdate, CoreEvent.scratchpadChanged, CoreEvent.historyStorage,
        ] {
            core.observe(event) { [weak self] _ in
                guard let self, readers > 0, self.inventory != nil else { return }
                Task { await self.refreshInventory() }
            }
        }
        core.observe(CoreEvent.privacyCloudSyncChanged) { [weak self] _ in
            guard let self, readers > 0 else { return }
            Task { await self.loadCloudSync() }
        }
        core.observe(CoreEvent.upstreamImportProgressEvent) { [weak self] line in
            guard let progress: UpstreamImportProgress = try? Core.payload(line) else { return }
            self?.upstreamProgress = progress
        }
    }

    func appeared() {
        readers += 1
        if readers == 1 { Task { await start() } }
    }
    func disappeared() { readers -= 1 }

    /// The first load. Every read is its own task: the page fills in as the
    /// core answers rather than waiting for the slowest one.
    func start() async {
        guard readers > 0 else { return }
        async let settings: Void = loadSettings()
        async let diagnostics: Void = loadDiagnostics()
        async let storage: Void = loadStorage()
        async let cloudSync: Void = loadCloudSync()
        async let upstream: Void = refreshUpstream()
        async let identity: Void = loadIdentity()
        async let portable: Void = loadPortable()
        _ = await (settings, diagnostics, storage, cloudSync, upstream, identity, portable)
    }

    // MARK: - Context capture

    func setContextCeiling(_ ceiling: ContextPolicy) async {
        guard ceiling != contextCeiling else { return }
        ceilingBusy = true
        defer { ceilingBusy = false }
        let previous = contextCeiling
        contextCeiling = ceiling
        do {
            try await core.request("change_context_policy_ceiling_setting", ["ceiling": ceiling.rawValue])
            error = nil
            await loadDiagnostics()
        } catch {
            contextCeiling = previous
            readPreferences()
            self.error = "Couldn't save what Sona reads from other apps. \(error.localizedDescription)"
        }
    }

    func setUrlCapture(_ enabled: Bool) async {
        urlCaptureBusy = true
        defer { urlCaptureBusy = false }
        let previous = urlCaptureEnabled
        urlCaptureEnabled = enabled
        do {
            try await core.request("change_context_url_capture_enabled_setting", ["enabled": enabled])
            error = nil
            await loadDiagnostics()
        } catch {
            urlCaptureEnabled = previous
            readPreferences()
            self.error = "Browser URL capture could not be saved. \(error.localizedDescription)"
        }
    }

    func refreshDiagnostics() async {
        await loadDiagnostics()
    }

    // MARK: - What this Mac holds

    /// Counts are read whenever the page shows and after anything that
    /// changes them. A read asked for while one runs folds into one more
    /// read after it, so a burst of events costs two reads, not one each.
    func refreshInventory() async {
        guard !inventoryLoading else {
            inventoryStale = true
            return
        }
        inventoryLoading = true
        defer { inventoryLoading = false }
        repeat {
            inventoryStale = false
            do {
                inventory = try await core.request("privacy_inventory")
                inventoryFailed = false
            } catch {
                inventoryFailed = true
            }
        } while inventoryStale
    }

    // MARK: - External access

    func setExternalQuery(_ enabled: Bool) async {
        await setExternal("change_external_query_enabled_setting", enabled, keyPath: \.externalQueryEnabled)
    }

    func setExternalMutations(_ enabled: Bool) async {
        await setExternal("change_external_mutations_enabled_setting", enabled, keyPath: \.externalMutationsEnabled)
    }

    private func setExternal(
        _ method: String, _ enabled: Bool, keyPath: ReferenceWritableKeyPath<PrivacyStore, Bool>
    ) async {
        externalBusy = true
        defer { externalBusy = false }
        let previous = self[keyPath: keyPath]
        self[keyPath: keyPath] = enabled
        do {
            try await core.request(method, ["enabled": enabled])
            error = nil
        } catch {
            self[keyPath: keyPath] = previous
            readPreferences()
            self.error = "That permission could not be saved. \(error.localizedDescription)"
        }
    }

    // MARK: - Egress

    /// A failed secret-state read is transient — the credential store can be
    /// locked — so the row offers this rather than a dead end.
    func retryEgress() async {
        cleanupRoute = .checking
        transcriptionRoute = .checking
        guard let settings = try? core.settings(PrivacySettings.self) else {
            cleanupRoute = .failed
            transcriptionRoute = .failed
            return
        }
        await loadRoutes(settings)
    }

    func reloadCloudSync() async {
        await loadCloudSync()
    }

    // MARK: - History storage

    func reloadStorage() async {
        await loadStorage()
    }

    // MARK: - Upstream import

    func refreshUpstream() async {
        upstreamBusy = true
        defer { upstreamBusy = false }
        do {
            let status: UpstreamImportStatus = try await core.request("get_upstream_import_status")
            upstream = status
            upstreamFailure = nil
            narrowSelection(to: status)
        } catch let failure as CoreError {
            upstream = nil
            // A Mac with no legacy app is the ordinary case, not a failure.
            let code = failure.remote(as: UpstreamImportFailure.self)
            upstreamFailure = code == .sourceUnavailable
                ? nil
                : (code?.sentence ?? "The legacy app's data could not be inspected.")
        } catch {
            upstream = nil
            upstreamFailure = "The legacy app's data could not be inspected."
        }
    }

    /// Ticking history off unticks recordings: recordings are imported only
    /// with history, and a hidden tick is a promise the import will not keep.
    func setUpstreamHistory(_ history: Bool) {
        upstreamSelection.history = history
        if !history {
            upstreamSelection.recordings = false
        }
    }

    func setUpstreamSettings(_ settings: Bool) {
        upstreamSelection.settings = settings
    }

    func setUpstreamRecordings(_ recordings: Bool) {
        upstreamSelection.recordings = recordings
    }

    /// The source holds something worth importing at all.
    var upstreamHasData: Bool {
        upstream?.settingsAvailable == true || (upstream?.historyEntries ?? 0) > 0
    }

    /// What is ticked can actually be imported.
    var upstreamSelectionValid: Bool {
        (upstreamSelection.settings && upstream?.settingsAvailable == true)
            || (upstreamSelection.history && (upstream?.historyEntries ?? 0) > 0)
    }

    var upstreamImportAvailable: Bool {
        upstream?.available == true && upstream?.appState == .closed
    }

    /// `removalsAllowed` is how many older dictations the person agreed the
    /// import may push out of Dictations to keep; the core asks again when
    /// the import would need more.
    func startUpstreamImport(removalsAllowed: Int = 0) async {
        guard !upstreamImporting, let status = upstream, status.appState == .closed else { return }
        guard upstreamSelectionValid else {
            upstreamFailure = UpstreamImportFailure.invalidSelection.sentence
            return
        }
        upstreamImporting = true
        upstreamFailure = nil
        upstreamProgress = nil
        upstreamResult = nil
        upstreamRemovalsToConfirm = nil
        defer { upstreamImporting = false }
        do {
            let result: UpstreamImportResult = try await core.request(
                "import_legacy_app",
                [
                    "selection": try JSONValue(upstreamSelection),
                    "removalsAllowed": .number(Double(removalsAllowed)),
                ])
            upstreamResult = result
            error = nil
            await loadSettings()
            await refreshUpstream()
        } catch let failure as CoreError {
            if let ask = failure.remote(as: UpstreamHistoryRemovals.self) {
                upstreamProgress = nil
                // The settings part may have landed before the history asked.
                await loadSettings()
                await refreshUpstream()
                upstreamRemovalsToConfirm = ask.historyWouldRemoveOlder.removals
                return
            }
            upstreamFailure = failure.remote(as: UpstreamImportFailure.self)?.sentence
                ?? UpstreamImportFailure.internalFailure.sentence
        } catch {
            upstreamFailure = UpstreamImportFailure.internalFailure.sentence
        }
    }

    func declineUpstreamRemovals() {
        upstreamRemovalsToConfirm = nil
    }

    /// Put the settings this Mac had before the import back, from the backup
    /// the import wrote. History and recordings stay: they were added to, not
    /// replaced.
    func revertUpstreamSettings() async {
        guard !upstreamImporting else { return }
        upstreamImporting = true
        upstreamFailure = nil
        upstreamResult = nil
        defer { upstreamImporting = false }
        do {
            try await core.request("revert_upstream_import_settings")
            error = nil
            await loadSettings()
            await refreshUpstream()
        } catch let failure as CoreError {
            upstreamFailure = failure.remote(as: UpstreamImportFailure.self)?.sentence
                ?? UpstreamImportFailure.internalFailure.sentence
        } catch {
            upstreamFailure = UpstreamImportFailure.internalFailure.sentence
        }
    }

    // MARK: - Identity adoption

    func refreshIdentity() async {
        await loadIdentity()
    }

    /// Move the adopted data back where it came from. Only a completed
    /// adoption can be undone, and only while the legacy app is closed. The
    /// receipt names the backup that keeps what Sona wrote since adopting.
    func revertIdentity() async {
        guard !identityBusy, identityReverted == nil else { return }
        identityBusy = true
        identityFailure = nil
        defer { identityBusy = false }
        do {
            let receipt: IdentityRollbackReceipt = try await core.request("revert_identity_adoption")
            error = nil
            identityReverted = receipt
        } catch let failure as CoreError {
            identityFailure = failure.remote(as: IdentityAdoptionFailure.self)?.sentence
                ?? failure.localizedDescription
        } catch {
            identityFailure = error.localizedDescription
        }
    }

    // MARK: - Reads

    private func applyPreferences(_ settings: PrivacySettings) {
        contextCeiling = settings.contextPolicyCeiling ?? .none
        urlCaptureEnabled = settings.contextUrlCaptureEnabled ?? false
        externalQueryEnabled = settings.externalQueryEnabled ?? false
        externalMutationsEnabled = settings.externalMutationsEnabled ?? false
    }

    private func readPreferences() {
        if let settings = try? core.settings(PrivacySettings.self) { applyPreferences(settings) }
    }

    private func loadSettings(changed: Set<String> = PrivacySettings.settingsKeys) async {
        do {
            let settings: PrivacySettings = try core.settings()
            settingsLoaded = true
            applyPreferences(settings)
            async let cleanup: Void = changed.isDisjoint(with: PrivacySettings.cleanupKeys)
                ? () : loadCleanupRoute(settings)
            async let transcription: Void = changed.isDisjoint(with: PrivacySettings.transcriptionKeys)
                ? () : loadTranscriptionRoute(settings)
            _ = await (cleanup, transcription)
        } catch {
            self.error = error.localizedDescription
            cleanupRoute = .failed
            transcriptionRoute = .failed
        }
    }

    private func loadDiagnostics() async {
        diagnosticsBusy = true
        defer { diagnosticsBusy = false }
        do {
            diagnostics = try await core.request("get_context_diagnostics")
        } catch {
            self.error = "Diagnostics could not be refreshed. \(error.localizedDescription)"
        }
    }

    private func loadStorage() async {
        do {
            storage = try await core.request("history_storage_status")
            storageFailure = nil
        } catch {
            storage = nil
            storageFailure = "Sona could not read how history is stored. \(error.localizedDescription)"
        }
    }

    private func loadCloudSync() async {
        do {
            cloudSync = try await core.request("cloud_sync_service_status")
            cloudSyncFailed = false
        } catch {
            cloudSync = nil
            cloudSyncFailed = true
        }
    }

    private func loadIdentity() async {
        do {
            identity = try await core.request("get_identity_adoption_status")
            identityFailure = nil
        } catch let failure as CoreError {
            identity = nil
            identityFailure = failure.remote(as: IdentityAdoptionFailure.self)?.sentence
                ?? failure.localizedDescription
        } catch {
            identity = nil
            identityFailure = error.localizedDescription
        }
    }

    private func loadPortable() async {
        isPortable = (try? await core.request("is_portable")) ?? false
    }

    /// Which routes off this Mac are live, read from the credential store
    /// rather than inferred from settings: a provider is a route only once a
    /// key for it exists.
    private func loadRoutes(_ settings: PrivacySettings) async {
        await loadCleanupRoute(settings)
        await loadTranscriptionRoute(settings)
    }

    private func loadCleanupRoute(_ settings: PrivacySettings) async {
        cleanupRead += 1
        let read = cleanupRead
        var destinations = Set<String>()
        for mode in settings.modes ?? [] where mode.llm.enabled {
            // A mode with no provider of its own sends to the global one, so
            // the route it opens is the global provider's.
            destinations.insert(mode.llm.providerId ?? settings.postProcessProviderId ?? "")
        }
        let candidates = (settings.postProcessProviders ?? []).filter { provider in
            guard destinations.contains(provider.id),
                  provider.id != ProviderCatalog.appleIntelligenceId,
                  provider.id != ProviderCatalog.localCleanupId else { return false }
            guard let host = URL(string: provider.baseUrl)?.host?.lowercased() else { return true }
            return host != "localhost" && host != "127.0.0.1" && host != "::1"
        }
        guard !candidates.isEmpty else {
            cleanupRoute = .thisMac
            return
        }
        var configured: [String] = []
        var refused = false
        for provider in candidates {
            do {
                let secret: EgressSecretState = try await core.request(
                    "get_provider_secret_state", ["kind": "llm", "providerId": provider.id])
                if secret.configured {
                    configured.append(provider.label)
                }
            } catch {
                refused = true
            }
        }
        guard read == cleanupRead else { return }
        // The same rule as transcription below: a key that could not be
        // checked is not a key that is absent, and "this Mac" is a claim.
        cleanupRoute = refused ? .failed : (configured.isEmpty ? .thisMac : .providers(configured))
    }

    private func loadTranscriptionRoute(_ settings: PrivacySettings) async {
        transcriptionRead += 1
        let read = transcriptionRead
        var live: [String] = []
        var refused = false
        for provider in EgressConsent.cloudSttProviders {
            let state = settings.cloudSttProviders?.first { $0.provider == provider.provider }
            guard EgressConsent.isCurrent(state) else { continue }
            do {
                let secret: EgressSecretState = try await core.request(
                    "get_provider_secret_state", ["kind": "stt", "providerId": provider.account])
                if secret.configured {
                    live.append(provider.label)
                }
            } catch {
                refused = true
            }
        }
        guard read == transcriptionRead else { return }
        // A route whose state could not be read shows no fact at all: a chip
        // reading "this Mac" would be a guess, and this is the one page that
        // cannot guess.
        transcriptionRoute = refused ? .failed : (live.isEmpty ? .thisMac : .providers(live))
    }

    private func narrowSelection(to status: UpstreamImportStatus) {
        guard upstreamSelectionSeeded else {
            upstreamSelectionSeeded = true
            upstreamSelection = UpstreamImportSelection(
                settings: status.settingsAvailable && !status.settingsImported,
                history: status.historyEntries > 0,
                recordings: false)
            return
        }
        upstreamSelection = UpstreamImportSelection(
            settings: upstreamSelection.settings && status.settingsAvailable,
            history: upstreamSelection.history && status.historyEntries > 0,
            recordings: upstreamSelection.recordings
                && status.historyEntries > 0
                && status.recordingFiles > 0)
    }
}
