import AVFoundation
import Combine
import Foundation
import SwiftUI
import WatchConnectivity

/// The watch records compact AAC and hands the file to the phone.
///
/// It holds no vault key and speaks no vault protocol: the phone encrypts,
/// so a lost or stolen watch carries nothing but its own unsent recordings.
@MainActor
final class WatchRecorder: NSObject, ObservableObject {
    @Published private(set) var isRecording = false
    @Published private(set) var elapsed: TimeInterval = 0
    @Published private(set) var status: LocalizedStringKey = "watch.ready"
    @Published private(set) var deliveries: [WatchRecording] = []
    @Published private(set) var inFlight: Set<UUID> = []

    private let journal = WatchRecordingJournal()
    private var starting = false
    private var loadedDeliveries = false

    private var recorder: AVAudioRecorder?
    private var startedAtUtcMs: Int64 = 0
    private var ticker: Task<Void, Never>?

    override init() {
        super.init()
        loadDeliveries()
        if WCSession.isSupported() {
            WCSession.default.delegate = self
            WCSession.default.activate()
        }
    }

    func refreshDelivery() {
        if !loadedDeliveries, !isRecording { loadDeliveries() }
        guard WCSession.isSupported() else { return }
        let session = WCSession.default
        guard session.activationState == .activated else { return }
        let pending = session.outstandingWatchRecordings
        if inFlight != pending { inFlight = pending }
        for recording in deliveries where recording.state == .kept(nil) {
            enqueue(recording.id)
        }
    }

    func retry(_ id: UUID) {
        enqueue(id, userRequested: true)
    }

    private func enqueue(_ id: UUID, userRequested: Bool = false) {
        guard let recording = deliveries.first(where: { $0.id == id }),
              recording.state != .arrived, !inFlight.contains(id)
        else { return }
        guard WCSession.isSupported(), WCSession.default.activationState == .activated else {
            if userRequested { status = "watch.deliveryPhoneUnavailable" }
            return
        }
        let session = WCSession.default
        let attempt = WatchRecordingAttempt(captureID: id)
        var queued = recording
        queued.state = .queued(attempt.attemptID)
        do {
            try journal.save(queued)
            updateDelivery(queued)
            inFlight.insert(id)
            session.sendWatchRecording(queued, attempt: attempt, at: journal.audioURL(for: id))
            if status == "watch.deliveryStorageUnavailable" || status == "watch.deliveryPhoneUnavailable" {
                status = "watch.ready"
            }
        } catch {
            status = "watch.deliveryStorageUnavailable"
        }
    }

    private func loadDeliveries() {
        do {
            try FileManager.default.createDirectory(at: journal.root, withIntermediateDirectories: true)
            deliveries = try journal.recordings()
            loadedDeliveries = true
        } catch {
            status = "watch.deliveryStorageUnavailable"
        }
    }

    private func updateDelivery(_ recording: WatchRecording) {
        if let index = deliveries.firstIndex(where: { $0.id == recording.id }) {
            if deliveries[index] != recording { deliveries[index] = recording }
        } else {
            deliveries.insert(recording, at: 0)
        }
    }

    func toggle() {
        if isRecording {
            stop()
        } else {
            Task { await start() }
        }
    }

    private func start() async {
        guard !starting, !isRecording else { return }
        starting = true
        defer { starting = false }
        guard await requestPermission() else {
            status = "watch.microphoneOff"
            return
        }
        let session = AVAudioSession.sharedInstance()
        do {
            try session.setCategory(.record, mode: .default)
            try session.setActive(true, options: [])
            try FileManager.default.createDirectory(at: journal.root, withIntermediateDirectories: true)
            let url = journal.audioURL(for: UUID())
            let recorder = try AVAudioRecorder(
                url: url,
                settings: [
                    AVFormatIDKey: Int(kAudioFormatMPEG4AAC),
                    AVSampleRateKey: 16000,
                    AVNumberOfChannelsKey: 1,
                    AVEncoderBitRateKey: 24_000,
                    AVEncoderBitRateStrategyKey: AVAudioBitRateStrategy_Constant,
                ]
            )
            guard recorder.record() else {
                status = "watch.microphoneUnavailable"
                return
            }
            self.recorder = recorder
            startedAtUtcMs = Int64(Date().timeIntervalSince1970 * 1000)
            elapsed = 0
            isRecording = true
            ticker = Task { [weak self] in
                while !Task.isCancelled {
                    do { try await Task.sleep(for: .seconds(1)) } catch { return }
                    guard let self, let recorder = self.recorder else { return }
                    let seconds = floor(recorder.currentTime)
                    if seconds != self.elapsed { self.elapsed = seconds }
                }
            }
        } catch {
            status = "watch.microphoneUnavailable"
        }
    }

    private func stop() {
        guard let recorder else { return }
        let url = recorder.url
        let durationMs = Int64(recorder.currentTime * 1000)
        recorder.stop()
        self.recorder = nil
        ticker?.cancel()
        ticker = nil
        isRecording = false
        try? AVAudioSession.sharedInstance().setActive(false, options: [])
        status = "watch.ready"
        guard let id = WatchRecordingJournal.id(of: url) else { return }
        let recording = WatchRecording(id: id, recordedAtUtcMs: startedAtUtcMs, durationMs: durationMs)
        updateDelivery(recording)
        do {
            try journal.save(recording)
            enqueue(id)
        } catch {
            status = "watch.deliveryStorageUnavailable"
        }
    }

    private func requestPermission() async -> Bool {
        await withCheckedContinuation { continuation in
            AVAudioApplication.requestRecordPermission { granted in
                continuation.resume(returning: granted)
            }
        }
    }
}

extension WatchRecorder: WCSessionDelegate {
    nonisolated func session(
        _ session: WCSession,
        activationDidCompleteWith activationState: WCSessionActivationState,
        error: Error?
    ) {
        Task { @MainActor [weak self] in self?.refreshDelivery() }
    }

    nonisolated func session(_ session: WCSession, didFinish fileTransfer: WCSessionFileTransfer, error: Error?) {
        let attempt = try? WatchRecordingAttempt.read(fileTransfer.file.metadata ?? [:])
        let failed = error != nil
        Task { @MainActor [weak self] in
            guard let self else { return }
            if failed, let attempt, let recording = deliveries.first(where: { $0.id == attempt.captureID }) {
                do {
                    updateDelivery(try journal.markFailed(attempt, reason: .transport, for: recording))
                } catch {
                    status = "watch.deliveryStorageUnavailable"
                }
            }
            refreshDelivery()
        }
    }

    nonisolated func session(_ session: WCSession, didReceiveUserInfo userInfo: [String: Any]) {
        guard let receipt = WatchRecordingReceipt(userInfo: userInfo) else { return }
        Task { @MainActor [weak self] in
            guard let self, let recording = deliveries.first(where: { $0.id == receipt.attempt.captureID }) else { return }
            do {
                updateDelivery(try journal.receive(receipt, for: recording))
            } catch {
                status = "watch.deliveryStorageUnavailable"
            }
            refreshDelivery()
        }
    }
}
