import AppKit
import SwiftUI

/// Compact top-center floating pill shown during an active meeting recording.
/// Stays invisible in screen shares when `hideFloatingInScreenshare` is enabled.
struct NotchMeetingPill: View {
    @Environment(AppModel.self) private var model
    @State private var marked = false

    private var session: MeetingSessionSnapshot? { model.live.live?.session }

    var body: some View {
        if let session {
            let clock = model.live.clocks[session.sessionId]
            let unaskedCount =
                model.nextGen.wrapCheck?.sessionId == session.sessionId
                ? model.nextGen.wrapCheck?.unasked.count ?? 0 : 0

            HStack(spacing: 8) {
                LiveDot(state: .recording(since: .now))
                if let clock {
                    MeetingClockText(clock: clock, size: 11, color: Theme.hudInk)
                } else {
                    Text("Recording")
                        .font(.system(size: 11, weight: .medium))
                        .foregroundStyle(Theme.hudInk)
                }

                if unaskedCount > 0 {
                    Button {
                        model.reveal()
                        model.go(.capture)
                    } label: {
                        Text("\(unaskedCount) left")
                            .font(.system(size: 10, weight: .semibold))
                            .foregroundStyle(Theme.hudInk)
                            .padding(.horizontal, 6)
                            .padding(.vertical, 2)
                            .background(Theme.hudLive.opacity(0.85), in: Capsule())
                    }
                    .buttonStyle(.plain)
                    .help("Unasked talking points")
                }

                Divider()
                    .frame(height: 12)
                    .overlay(Theme.hudBorder)

                Button {
                    model.live.bookmark()
                    marked = true
                    Task {
                        try? await Task.sleep(for: .seconds(1.2))
                        marked = false
                    }
                } label: {
                    Image(systemName: marked ? "bookmark.fill" : "bookmark")
                        .font(.system(size: 11, weight: .medium))
                        .foregroundStyle(marked ? Theme.accent : Theme.hudInk)
                        .frame(width: 22, height: 22)
                        .contentShape(Circle())
                }
                .buttonStyle(.plain)
                .help("Bookmark moment")

                Button {
                    Task {
                        await model.nextGen.splitRecording(
                            sessionId: session.sessionId,
                            revision: session.revision)
                    }
                } label: {
                    Image(systemName: "scissors")
                        .font(.system(size: 11, weight: .medium))
                        .foregroundStyle(Theme.hudInk)
                        .frame(width: 22, height: 22)
                        .contentShape(Circle())
                }
                .buttonStyle(.plain)
                .help("Split recording into next meeting")

                Button {
                    model.live.stopFromPanel()
                } label: {
                    Image(systemName: "stop.fill")
                        .font(.system(size: 10, weight: .semibold))
                        .foregroundStyle(Theme.hudLive)
                        .frame(width: 22, height: 22)
                        .background(Theme.hudControl, in: Circle())
                }
                .buttonStyle(.plain)
                .help("Stop recording")
            }
            .padding(.horizontal, 12)
            .frame(height: 30)
            .background(Theme.hud, in: Capsule())
            .overlay(Capsule().strokeBorder(Theme.hudBorder, lineWidth: 1))
            .environment(\.colorScheme, .dark)
            .padding(6)
            .task(id: session.sessionId) {
                await model.nextGen.checkWrap(sessionId: session.sessionId)
            }
        }
    }
}

struct MeetingFloatingOverlaySettingsSection: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        let store = model.settings
        PageSection("Floating overlays") {
            Card {
                ToggleRow(
                    title: "Hide floating panels in screen shares",
                    detail: "Keeps Sona's floating pills and meeting controls out of Zoom, Meet, and screen recordings.",
                    isOn: Binding(
                        get: { store.settings.hideFloatingInScreenshare },
                        set: { value in Task { await store.setHideFloatingInScreenshare(value) } })
                )
                ToggleRow(
                    title: "Meeting notch pill",
                    detail: "Shows a compact top-center recording pill with live timer, bookmark, split, and stop.",
                    isOn: Binding(
                        get: { store.settings.meetingNotchPillEnabled },
                        set: { value in Task { await store.setMeetingNotchPillEnabled(value) } })
                )
            }
        }
    }
}
