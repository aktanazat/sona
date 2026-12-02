import XCTest

final class BoardIndexTests: XCTestCase {
    /// The board leads with what is not sorted yet, then clusters by name; inside a
    /// cluster pinned cards lead and the rest run newest first. An archived card hides
    /// its thought, and the newest card within a filing group counts.
    func testSectionsOrderUnsortedFirstThenClustersWithPinnedLeading() {
        var index = BoardIndex(vaultId: "vault")
        index.heads["t-old"] = head(.thought(thought(capturedAt: 10)))
        index.heads["t-new"] = head(.thought(thought(capturedAt: 30)))
        index.heads["t-pinned"] = head(.thought(thought(capturedAt: 20)))
        index.heads["t-waiting"] = head(.thought(thought(capturedAt: 40)))
        index.heads["t-hidden"] = head(.thought(thought(capturedAt: 50)))
        index.heads["t-resorted"] = head(.thought(thought(capturedAt: 60)))
        let ideas = CardManifest.Cluster(key: "ideas", name: "Ideas", hue: 200)
        let admin = CardManifest.Cluster(key: "admin", name: "Admin", hue: 20)
        index.heads["c-old"] = head(.card(card(thought: "t-old", cluster: ideas, at: 100)))
        index.heads["c-new"] = head(.card(card(thought: "t-new", cluster: ideas, at: 100)))
        index.heads["c-pinned"] = head(
            .card(card(thought: "t-pinned", cluster: ideas, at: 100, pinned: true))
        )
        index.heads["c-hidden"] = head(
            .card(card(thought: "t-hidden", cluster: ideas, at: 100, archived: true))
        )
        index.heads["c-first"] = head(.card(card(thought: "t-resorted", cluster: ideas, at: 100)))
        index.heads["c-later"] = head(.card(card(thought: "t-resorted", cluster: admin, at: 200)))
        index.heads["m-bundle"] = head(.other)

        let sections = index.sections()

        XCTAssertEqual(sections.map(\.id), ["", "admin", "ideas"])
        XCTAssertEqual(sections[0].tiles.map(\.id), ["t-waiting"])
        XCTAssertNil(sections[0].tiles[0].card)
        XCTAssertEqual(sections[1].tiles.map(\.id), ["t-resorted"])
        XCTAssertEqual(sections[1].tiles[0].card?.cluster, admin)
        XCTAssertEqual(sections[2].tiles.map(\.id), ["t-pinned", "t-new", "t-old"])
    }

    func testTileTitleIsTheCardTitleElseTheFirstLineOfText() {
        let voice = BoardTile(
            id: "t", head: head(.other), thought: thought(capturedAt: 1, text: ""), card: nil
        )
        XCTAssertNil(voice.title)
        let typed = BoardTile(
            id: "t", head: head(.other),
            thought: thought(capturedAt: 1, text: "  first line \nsecond"), card: nil
        )
        XCTAssertEqual(typed.title, "first line")
        let filed = BoardTile(
            id: "t", head: head(.other), thought: thought(capturedAt: 1, text: "first line"),
            card: card(thought: "t", cluster: .init(key: "k", name: "K", hue: 1), at: 1)
        )
        XCTAssertEqual(filed.title, "Card title")
    }

    /// After a snapshot rebuild the reader resumes the change feed with a cursor in the
    /// Worker's own encoding, built from the sequence the snapshot's high water names.
    func testChangeCursorAfterSnapshotUsesTheWorkerEncoding() {
        let highWater = "h." + Base64URL.encode(Data(#"{"v":1,"w":42}"#.utf8))
        XCTAssertEqual(VaultReader.snapshotSequence(highWater), 42)
        XCTAssertEqual(
            VaultReader.changeCursor(after: 42),
            "c." + Base64URL.encode(Data(#"{"v":1,"a":42}"#.utf8))
        )
        XCTAssertNil(VaultReader.snapshotSequence("c." + Base64URL.encode(Data(#"{"v":1,"a":42}"#.utf8))))
    }

    func testNewerLegacyUnsortedPlaceholderDoesNotHideAClassifiedCard() {
        var index = BoardIndex(vaultId: "vault")
        index.heads["thought"] = head(.thought(thought(capturedAt: 10, text: "")))
        let garden = CardManifest.Cluster(key: "garden", name: "Garden", hue: 200)
        let unsorted = CardManifest.Cluster(key: "unsorted", name: "Unsorted", hue: 20)
        var classified = card(thought: "thought", cluster: garden, at: 100)
        classified.sorter = CardManifest.Sorter(model: "local-notes", prompt_version: 1)
        index.heads["mac-card"] = head(.card(classified))
        index.heads["legacy-server-card"] = head(.card(card(
            thought: "thought", cluster: unsorted, at: 200)))

        XCTAssertEqual(index.sections().map(\.id), ["garden"])
        XCTAssertEqual(index.sections()[0].tiles[0].card, classified)
    }

    func testUserFilingBeatsNewerModelAndPlaceholderCards() {
        var index = BoardIndex(vaultId: "vault")
        index.heads["thought"] = head(.thought(thought(capturedAt: 10)))
        let chosen = CardManifest.Cluster(key: "chosen", name: "Chosen", hue: 100)
        let model = CardManifest.Cluster(key: "model", name: "Model", hue: 200)
        let unsorted = CardManifest.Cluster(key: "unsorted", name: "Unsorted", hue: 20)
        var user = card(thought: "thought", cluster: chosen, at: 100, pinned: true)
        user.writer = CardManifest.Writer(device_id: "phone", role: "user")
        var classified = card(thought: "thought", cluster: model, at: 200)
        classified.sorter = CardManifest.Sorter(model: "local-notes", prompt_version: 1)
        index.heads["user-card"] = head(.card(user))
        index.heads["mac-card"] = head(.card(classified))
        index.heads["legacy-server-card"] = head(.card(card(
            thought: "thought", cluster: unsorted, at: 300)))

        XCTAssertEqual(index.sections().map(\.id), ["chosen"])
        XCTAssertEqual(index.sections()[0].tiles[0].card, user)
    }

    func testRetryExposesDurableProfileWithoutPublishingPartialBoard() async throws {
        let root = FileManager.default.temporaryDirectory.appending(path: "board-\(UUID())")
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: root) }
        let vaultId = "vault_board"
        let vaultRoot = Data(repeating: 7, count: 32)
        let indexFile = root.appending(path: "index.json")
        var initial = BoardIndex(vaultId: vaultId, cursor: "cursor_before")
        initial.heads["t-visible"] = head(.thought(thought(capturedAt: 123)))
        initial.heads["profile"] = head(.dictationProfile(.empty))
        try JSONEncoder().encode(initial).write(to: indexFile)

        var profile = DictationProfile.empty
        profile.vocabulary = [.init(spoken: "project east", written: "Project EAST")]
        let plaintext = try JSONEncoder().encode(profile)
        func seal(_ bytes: Data, as kind: ObjectContentKind) throws -> Data {
            try sealObjectRevisionPayload(
                vaultRoot: vaultRoot,
                context: ObjectRevisionCryptoContext(
                    vaultId: vaultId, objectId: "profile", revisionId: "rev_new",
                    index: 0, total: 1, contentKind: kind, sourceFormat: DictationProfile.sourceFormat
                ),
                nonce: Data(repeating: 0, count: 12),
                plaintext: bytes
            )
        }
        let chunk = try seal(plaintext, as: .chunk)
        let manifest = try seal(JSONSerialization.data(withJSONObject: [
            "version": 1, "source_format": DictationProfile.sourceFormat, "chunk_count": 1,
            "plaintext_bytes": plaintext.count, "plaintext_sha256": sha256Base64URL(plaintext),
        ]), as: .manifest)
        let manifestResponse = try JSONSerialization.data(withJSONObject: [
            "manifest": Base64URL.encode(manifest),
            "envelope": [
                "object_id": "profile", "revision_id": "rev_new", "chunk_count": 1,
                "crypto_version": 1, "manifest_sha256": sha256Base64URL(manifest),
                "total_bytes": chunk.count, "writer_device_id": "fixture_mac",
            ],
        ])
        let page = Data("""
            {"changes":[
              {"object_id":"profile","revision_id":"rev_new","sequence":1,"tombstone":false},
              {"object_id":"t-visible","revision_id":"rev_deleted","sequence":2,"tombstone":true}
            ],"has_more":true,"next_cursor":"cursor_partial"}
            """.utf8)
        let worker = try await FakeWorker.start { target in
            switch target {
            case "/v1/objects/profile/revisions/rev_new/manifest": return (200, manifestResponse)
            case "/v1/objects/profile/revisions/rev_new/chunks/0": return (200, chunk)
            default:
                if target.hasPrefix("/v1/changes?"), target.contains("cursor=cursor_before") { return (200, page) }
                if target.hasPrefix("/v1/changes?"), target.contains("cursor=cursor_partial") {
                    return (503, Data(#"{"code":"dependency_unavailable"}"#.utf8))
                }
                return (404, Data(#"{"code":"not_found"}"#.utf8))
            }
        }
        defer { worker.stop() }
        let credentials = VaultCredentials(
            endpoint: "http://127.0.0.1:\(worker.port)",
            vaultId: vaultId,
            vaultRootBase64URL: Base64URL.encode(vaultRoot)
        )
        let reader = VaultReader(root: root, identity: .mint(), credentials: credentials)
        await assertNextPageUnavailable(reader)
        let durable = try JSONDecoder().decode(BoardIndex.self, from: Data(contentsOf: indexFile))
        XCTAssertEqual(durable.cursor, "cursor_partial")
        XCTAssertEqual(durable.dictationProfile, profile)
        let retry = await reader.resumeState()
        XCTAssertEqual(retry.profile?.apply(to: "project east"), "Project EAST")
        XCTAssertEqual(retry.board?.sections().flatMap(\.tiles).map(\.id), ["t-visible"])
        await assertNextPageUnavailable(reader)
        let board = await reader.current()
        XCTAssertEqual(board?.sections().flatMap(\.tiles).map(\.id), ["t-visible"])
    }

    private func assertNextPageUnavailable(
        _ reader: VaultReader, file: StaticString = #filePath, line: UInt = #line
    ) async {
        do {
            _ = try await reader.sync()
            XCTFail("The next page should fail", file: file, line: line)
        } catch {
            XCTAssertEqual(error as? CompanionError, .api(code: "dependency_unavailable", status: 503),
                           file: file, line: line)
        }
    }

    // MARK: - Fixtures

    private func head(_ object: BoardObject) -> BoardHead {
        BoardHead(revisionId: "rev", chunkCount: 1, object: object)
    }

    private func thought(capturedAt: Int64, text: String = "words") -> ThoughtManifest {
        ThoughtObject.manifest(
            deviceId: "phone", capturedAtUtcMs: capturedAt, origin: .typed, text: text,
            link: nil, attachments: []
        )
    }

    private func card(
        thought: String, cluster: CardManifest.Cluster, at writtenAt: Int64,
        pinned: Bool = false, archived: Bool = false
    ) -> CardManifest {
        CardManifest(
            format_version: 1,
            kind: CardObject.kind,
            thought_id: thought,
            thought_revision_id: "rev",
            title: "Card title",
            summary: "",
            tags: [],
            cluster: cluster,
            written_at_utc_ms: writtenAt,
            writer: CardManifest.Writer(device_id: "sorter", role: "sorter"),
            sorter: nil,
            pinned: pinned,
            archived: archived
        )
    }
}
