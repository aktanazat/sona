import SwiftUI
import UIKit

struct BoardScreen: View {
    let model: AppModel
    @Environment(\.horizontalSizeClass) private var sizeClass
    @State private var open: BoardTile?
    @State private var showsPairing = false

    var body: some View {
        @Bindable var navigation = model.boardPresentation
        NavigationStack {
            board
                .scrollContentBackground(.hidden)
                .background(Theme.background)
                .navigationTitle("tab.board")
                .navigationBarTitleDisplayMode(.inline)
                .toolbar { ToolbarItem(placement: .primaryAction) { AskSonaButton(model: model) } }
                .refreshable { await model.refreshBoard() }
                .safeAreaInset(edge: .bottom) { status }
                .sheet(item: $open.yielding(to: model)) { tile in
                    ThoughtDetailScreen(model: model, tile: tile)
                }
                .sheet(isPresented: $showsPairing.yielding(to: model)) {
                    PairingScreen(model: model)
                }
                .navigationDestination(isPresented: $navigation.showsToday) {
                    TodayScreen(model: model, today: model.today)
                }
                .task { await model.refreshBoard() }
        }
        .tint(Theme.accent)
    }

    /// A list on a phone; on a wide screen such as an iPad's, the thoughts as cards in as
    /// many columns as fit.
    @ViewBuilder
    private var board: some View {
        let sections = model.boardPresentation.sections
        if sizeClass == .regular {
            ScrollView {
                if let today = model.boardPresentation.today {
                    TodayEntry(today: today) { model.boardPresentation.showsToday = true }
                        .padding(16)
                        .background(Theme.surface, in: RoundedRectangle(cornerRadius: Theme.cardRadius, style: .continuous))
                        .padding(.bottom, 16)
                }
                if sections.isEmpty {
                    empty
                } else {
                    LazyVGrid(columns: [GridItem(.adaptive(minimum: 260), spacing: 16)], alignment: .leading, spacing: 16) {
                        ForEach(sections) { section in
                            Section {
                                ForEach(section.tiles) { tile in
                                    tileButton(tile)
                                        .padding(16)
                                        .frame(maxHeight: .infinity, alignment: .top)
                                        .background(
                                            Theme.surface,
                                            in: RoundedRectangle(cornerRadius: Theme.cardRadius, style: .continuous)
                                        )
                                }
                            } header: {
                                header(section).padding(.top, 8)
                            }
                        }
                    }
                }
            }
            .contentMargins(Theme.pageInset, for: .scrollContent)
        } else {
            List {
                if let today = model.boardPresentation.today {
                    Section {
                        TodayEntry(today: today) { model.boardPresentation.showsToday = true }
                            .listRowBackground(Theme.surface)
                    }
                }
                if sections.isEmpty {
                    empty
                        .listRowBackground(Color.clear)
                } else {
                    ForEach(sections) { section in
                        Section {
                            ForEach(section.tiles) { tile in
                                tileButton(tile)
                                    .listRowBackground(Theme.surface)
                            }
                        } header: {
                            header(section)
                        }
                        .textCase(nil)
                    }
                }
            }
            .listStyle(.insetGrouped)
            .readableColumn()
        }
    }

    private func tileButton(_ tile: BoardTile) -> some View {
        Button { open = tile } label: {
            BoardTileView(model: model, tile: tile)
        }
        .buttonStyle(.plain)
        .accessibilityElement(children: .combine)
        .accessibilityHint(Text("a11y.thought"))
        .accessibilityIdentifier("tile-\(tile.id)")
    }

    private func header(_ section: BoardSection) -> some View {
        HStack(spacing: 8) {
            if let cluster = section.cluster {
                Circle()
                    .fill(Theme.cluster(hue: cluster.hue))
                    .frame(width: 8, height: 8)
                    .accessibilityHidden(true)
                Text(cluster.name)
            } else {
                Text("board.unsorted")
            }
            Spacer()
            Text(verbatim: "\(section.tiles.count)")
                .monospacedDigit()
                .foregroundStyle(Theme.textTertiary)
        }
        .font(.subheadline.weight(.semibold))
        .foregroundStyle(Theme.textSecondary)
        .accessibilityElement(children: .combine)
    }

    private var empty: some View {
        VStack(spacing: 16) {
            Text(model.boardPresentation.paired ? "board.empty" : "board.notPaired")
                .font(.body)
                .foregroundStyle(Theme.textSecondary)
                .multilineTextAlignment(.center)
            if !model.boardPresentation.paired {
                Button("pairing.line.hint") { showsPairing = true }
                    .buttonStyle(.bordered)
                    .buttonBorderShape(.capsule)
                    .controlSize(.large)
                    .accessibilityIdentifier("board-pair")
            }
        }
        .frame(maxWidth: .infinity, minHeight: 240)
        .accessibilityIdentifier("board-empty")
    }

    @ViewBuilder
    private var status: some View {
        switch model.boardState {
        case .idle:
            EmptyView()
        case .syncing, .offline:
            Text(model.boardState == .syncing ? "board.syncing" : "board.offline")
                .font(.footnote)
                .foregroundStyle(Theme.textSecondary)
                .padding(.horizontal, 16)
                .padding(.vertical, 10)
                .glassEffect(.regular, in: Capsule())
                .padding(.bottom, 8)
                .accessibilityIdentifier("board-status")
        }
    }
}

private struct BoardTileView: View {
    let model: AppModel
    let tile: BoardTile

    var body: some View {
        HStack(alignment: .top, spacing: 12) {
            if let image = tile.thought.images.first {
                AttachmentImage(
                    model: model, objectId: tile.id, head: tile.head, image: image, maxSide: 56
                )
                .frame(width: 56, height: 56)
                .clipShape(RoundedRectangle(cornerRadius: Theme.controlRadius, style: .continuous))
                .accessibilityHidden(true)
            }
            VStack(alignment: .leading, spacing: 4) {
                (tile.title.map { Text(verbatim: $0) } ?? fallbackTitle)
                    .font(.body.weight(.semibold))
                    .foregroundStyle(Theme.textPrimary)
                    .lineLimit(3)
                if let summary = tile.card?.summary, !summary.isEmpty {
                    Text(summary)
                        .font(.subheadline)
                        .foregroundStyle(Theme.textSecondary)
                        .lineLimit(2)
                }
                HStack(spacing: 6) {
                    Image(systemName: glyph)
                    if tile.thought.images.count > 1 {
                        Text(verbatim: "\(tile.thought.images.count)")
                    }
                    Spacer()
                    if tile.card?.pinned == true {
                        Image(systemName: "pin.fill")
                            .accessibilityLabel(Text("board.pinned"))
                    }
                }
                .font(.footnote)
                .foregroundStyle(Theme.textTertiary)
                .padding(.top, 2)
            }
        }
        .padding(.vertical, 4)
        .frame(maxWidth: .infinity, minHeight: 44, alignment: .leading)
        .contentShape(Rectangle())
    }

    private var fallbackTitle: Text {
        if tile.thought.audio != nil { return Text("board.voice") }
        if tile.thought.link != nil { return Text("board.link") }
        let count = tile.thought.images.count
        if count > 1 {
            return Text(String(format: NSLocalizedString("board.photos", comment: ""), count))
        }
        return Text("board.photo")
    }

    private var glyph: String {
        if tile.thought.audio != nil { return "waveform" }
        if tile.thought.link != nil { return "link" }
        if !tile.thought.images.isEmpty { return "photo" }
        return "text.alignleft"
    }
}

/// An image attachment, from the cache or the vault, holding its space while it loads.
private struct AttachmentImage: View {
    let model: AppModel
    let objectId: String
    let head: BoardHead
    let image: ThoughtManifest.Image
    /// Decode no larger than this on the long edge; nil keeps the stored size.
    var maxSide: CGFloat?
    @Environment(\.displayScale) private var displayScale
    @State private var loaded: UIImage?

    var body: some View {
        ZStack {
            Theme.inset
            if let loaded {
                Image(uiImage: loaded)
                    .resizable()
                    .scaledToFill()
            }
        }
        .task(id: "\(objectId)/\(head.revisionId)/\(image.sha256)") {
            loaded = nil
            let pixels = maxSide.map { Int(($0 * displayScale).rounded(.up)) }
            let image = await model.image(objectId: objectId, head: head, image: image, pixels: pixels)
            if !Task.isCancelled { loaded = image }
        }
    }
}

private func aspect(_ image: ThoughtManifest.Image) -> CGFloat {
    guard image.width > 0, image.height > 0 else { return 1 }
    return CGFloat(image.width) / CGFloat(image.height)
}

/// Everything in one thought, and the one way to remove it.
private struct ThoughtDetailScreen: View {
    @ObservedObject var model: AppModel
    let tile: BoardTile
    @Environment(\.dismiss) private var dismiss
    @State private var confirmsDelete = false
    @State private var deleting = false
    @StateObject private var playback = NotePlayback()
    @State private var loadingAudio: Task<Void, Never>?
    @State private var temporaryAudio: URL?
    @State private var capturing = false

    var body: some View {
        NavigationStack {
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 16) {
                    ForEach(Array(tile.thought.images.enumerated()), id: \.offset) { _, image in
                        AttachmentImage(model: model, objectId: tile.id, head: tile.head, image: image)
                            .aspectRatio(aspect(image), contentMode: .fit)
                            .clipShape(
                                RoundedRectangle(cornerRadius: Theme.cardRadius, style: .continuous)
                            )
                    }
                    if let card = tile.card {
                        VStack(alignment: .leading, spacing: 8) {
                            Text(card.title)
                                .font(.title3.weight(.semibold))
                                .foregroundStyle(Theme.textPrimary)
                            HStack(spacing: 8) {
                                Circle()
                                    .fill(Theme.cluster(hue: card.cluster.hue))
                                    .frame(width: 8, height: 8)
                                    .accessibilityHidden(true)
                                Text(card.cluster.name)
                            }
                            .font(.subheadline)
                            .foregroundStyle(Theme.textSecondary)
                        }
                        if !card.summary.isEmpty {
                            Text(card.summary)
                                .font(.body)
                                .foregroundStyle(Theme.textSecondary)
                        }
                        if !card.tags.isEmpty {
                            Text(card.tags.joined(separator: " · "))
                                .font(.footnote)
                                .foregroundStyle(Theme.textTertiary)
                        }
                    }
                    if !tile.thought.text.isEmpty {
                        Text(tile.thought.text)
                            .font(.body)
                            .foregroundStyle(Theme.textPrimary)
                            .textSelection(.enabled)
                    }
                    if let link = tile.thought.link, let url = URL(string: link.url) {
                        Link(destination: url) {
                            Label(link.url, systemImage: "link")
                                .font(.subheadline)
                                .lineLimit(2)
                        }
                    }
                    if let audio = tile.thought.audio {
                        Button {
                            guard model.board?.heads[tile.id]?.revisionId == tile.head.revisionId else { releaseAudio(); return }
                            if playback.duration > 0 { playback.toggle(); return }
                            loadingAudio = Task {
                                defer { loadingAudio = nil }
                                do {
                                    let file = try await model.thoughtRecording(tile)
                                    if file.temporary { temporaryAudio = file.url }
                                    guard !Task.isCancelled, !model.isRecording, !model.dictation.isBusy else {
                                        releaseAudio(); return
                                    }
                                    playback.load(file.url)
                                    guard playback.duration > 0 else { releaseAudio(); return }
                                    playback.toggle()
                                } catch {
                                    if !Task.isCancelled { playback.error = error.localizedDescription }
                                }
                            }
                        } label: {
                            Label(playback.playing ? "Pause recording" : "Play recording (\(Self.clock(audio.duration_ms)))",
                                  systemImage: playback.playing ? "pause.fill" : "play.fill")
                        }
                        .disabled(loadingAudio != nil || model.startingRecording || capturing)
                        if let error = playback.error { Text(error).font(.footnote) }
                    }
                    Text(
                        String(
                            format: NSLocalizedString("board.captured", comment: ""),
                            Date(timeIntervalSince1970: Double(tile.thought.captured_at_utc_ms) / 1000)
                                .formatted(date: .abbreviated, time: .shortened)
                        )
                    )
                    .font(.footnote)
                    .foregroundStyle(Theme.textTertiary)
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(.horizontal, Theme.pageInset)
                .padding(.vertical, 8)
            }
            .background(Theme.background)
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button { dismiss() } label: {
                        Label("board.done", systemImage: "xmark")
                    }
                }
                ToolbarItem(placement: .destructiveAction) {
                    Button(role: .destructive) { confirmsDelete = true } label: {
                        Label("board.delete", systemImage: "trash")
                    }
                    .disabled(deleting)
                    .accessibilityIdentifier("thought-delete")
                }
            }
            .confirmationDialog(
                "board.deleteConfirm", isPresented: $confirmsDelete, titleVisibility: .visible
            ) {
                Button("board.delete", role: .destructive) {
                    deleting = true
                    Task {
                        await model.deleteThought(id: tile.id)
                        dismiss()
                    }
                }
            } message: {
                Text("board.deleteDetail")
            }
        }
        .tint(Theme.accent)
        .onDisappear { releaseAudio() }
        .onChange(of: model.board?.heads[tile.id]?.revisionId) { _, current in
            if current != tile.head.revisionId { releaseAudio() }
        }
        .onReceive(model.recorder.$isRecording.combineLatest(model.dictation.$phase)) { recording, phase in
            capturing = recording || phase != .idle
            if capturing { releaseAudio() }
        }
    }

    private func releaseAudio() {
        loadingAudio?.cancel()
        playback.unload(releaseSession: !capturing)
        if let temporaryAudio {
            try? FileManager.default.removeItem(at: temporaryAudio)
            self.temporaryAudio = nil
        }
    }

    private static func clock(_ ms: Int64) -> String {
        let total = Int(ms / 1000)
        return String(format: "%d:%02d", total / 60, total % 60)
    }
}
