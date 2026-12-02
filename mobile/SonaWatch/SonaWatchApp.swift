import SwiftUI

@main
struct SonaWatchApp: App {
    @StateObject private var recorder = WatchRecorder()
    @Environment(\.scenePhase) private var scenePhase

    var body: some Scene {
        WindowGroup {
            WatchRecordingView(recorder: recorder)
                .onOpenURL { url in
                    if url == WatchLink.record, !recorder.isRecording { recorder.toggle() }
                }
                .onChange(of: scenePhase) {
                    if scenePhase == .active { recorder.refreshDelivery() }
                }
        }
    }
}

struct WatchRecordingView: View {
    @ObservedObject var recorder: WatchRecorder
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        Group {
            if recorder.isRecording || recorder.deliveries.isEmpty {
                recordButton(expanded: true)
                    .ignoresSafeArea()
            } else {
                VStack(spacing: 4) {
                    recordButton(expanded: false)
                    ScrollView {
                        let latestReceipt = recorder.deliveries.first { $0.state == .arrived }?.id
                        LazyVStack(alignment: .leading, spacing: 12) {
                            ForEach(recorder.deliveries.filter { $0.state != .arrived || $0.id == latestReceipt }) { recording in
                                WatchDeliveryRow(recording: recording, inFlight: recorder.inFlight.contains(recording.id)) {
                                    recorder.retry(recording.id)
                                }
                            }
                        }
                        .padding(.horizontal)
                    }
                }
            }
        }
        .background { Theme.background.ignoresSafeArea() }
    }

    private func recordButton(expanded: Bool) -> some View {
        Button {
            recorder.toggle()
        } label: {
            VStack(spacing: 6) {
                if recorder.isRecording {
                    Text(elapsedText)
                        .font(.title2.weight(.light))
                        .monospacedDigit()
                        .foregroundStyle(Theme.recording)
                    Text("watch.recording")
                        .font(.caption2)
                        .foregroundStyle(Theme.textSecondary)
                } else {
                    Circle()
                        .fill(Theme.recording)
                        .frame(width: 42, height: 42)
                    Text(recorder.status)
                        .font(.caption2)
                        .foregroundStyle(Theme.textSecondary)
                        .multilineTextAlignment(.center)
                }
            }
            .frame(maxWidth: .infinity, minHeight: 60, maxHeight: expanded ? .infinity : nil)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityLabel(Text(recorder.isRecording ? "a11y.watch.stop" : "a11y.watch.record"))
        .accessibilityValue(recorder.isRecording ? Text(elapsedText) : Text(recorder.status))
        .animation(reduceMotion ? nil : .easeOut(duration: 0.18), value: recorder.isRecording)
    }

    private var elapsedText: String {
        let total = Int(recorder.elapsed)
        return String(format: "%02d:%02d", total / 60, total % 60)
    }
}

private struct WatchDeliveryRow: View {
    let recording: WatchRecording
    let inFlight: Bool
    let retry: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(Date(timeIntervalSince1970: Double(recording.recordedAtUtcMs) / 1000),
                 format: .dateTime.month(.abbreviated).day().hour().minute())
                .font(.caption2)
                .foregroundStyle(Theme.textSecondary)
            Text(status)
                .font(.footnote.weight(.semibold))
            if case .kept(let reason?) = recording.state {
                Text(reason == .intake ? "watch.deliveryIntakeFailed" : "watch.deliveryTransportFailed")
                    .font(.caption2)
                    .foregroundStyle(Theme.textSecondary)
            }
            if recording.state != .arrived, !inFlight {
                Button(action: retry) {
                    Text("watch.deliveryRetry").frame(minHeight: 44)
                }
                .buttonStyle(.bordered)
                .accessibilityHint(Text("watch.deliveryRetryHint"))
            }
        }
    }

    private var status: LocalizedStringKey {
        switch recording.state {
        case .arrived: return "watch.deliveryArrived"
        case .queued: return "watch.deliveryQueued"
        case .kept: return inFlight ? "watch.deliveryQueued" : "watch.deliveryKept"
        }
    }
}
