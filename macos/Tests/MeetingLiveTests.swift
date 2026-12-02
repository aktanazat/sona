import XCTest

final class MeetingLiveTests: XCTestCase {
    /// The countdown the core sends when the app a recording is attributed
    /// to lets go of the microphone. The status is read with `try?`, so a
    /// payload this side cannot decode drops the whole status and hides the
    /// countdown while the core still stops the recording.
    func testAHolderEndingDecodesAndNamesTheApp() throws {
        let payload = #"""
        {"sessionId":"6a2e1864-d2e2-459c-8fbf-81e9ca1312be","trigger":"holder_released",\#
        "stopsAtUtcMs":1763316000000,"appName":"Safari"}
        """#
        let autoStop = try Core.decoder.decode(DetectionAutoStop.self, from: Data(payload.utf8))

        XCTAssertEqual(autoStop.trigger, .holderReleased)
        XCTAssertEqual(autoStop.label, "Safari stopped using the microphone.")
    }

    func testAnEndingWithNoAppStillDecodes() throws {
        let payload = #"""
        {"sessionId":"6a2e1864-d2e2-459c-8fbf-81e9ca1312be","trigger":"event_end",\#
        "stopsAtUtcMs":1763316000000,"appName":null}
        """#
        let autoStop = try Core.decoder.decode(DetectionAutoStop.self, from: Data(payload.utf8))

        XCTAssertEqual(autoStop.label, "Meeting time is up.")
    }

    func testLiveReplayMergesLateTurnsAndKeepsIDsOnDuplicateDelivery() throws {
        let reading = MeetingProvisionalReading()
        let stream = "b78bb4c2-a9d6-41d1-b372-5c0949ba6f0c"
        reading.apply(try update("snapshot", stream: stream, next: 2, turns: [
            turn(0, 10, "system_audio"), turn(1, 30, "system_audio"),
        ]))
        let append = try update("append", stream: stream, next: 5, turns: [
            turn(2, 30, "microphone"), turn(3, 20, "microphone"), turn(4, 40, "system_audio"),
        ])
        reading.apply(append)
        reading.apply(append)
        XCTAssertEqual(reading.segments.map(\.id), [0, 3, 1, 2, 4])
        XCTAssertEqual(reading.segments.map(\.text), ["turn 0", "turn 3", "turn 1", "turn 2", "turn 4"])

        let request = try JSONEncoder().encode(MeetingProvisionalRequest(sessionId: "fixture", after: reading.cursor))
        struct Wire: Decodable {
            struct Cursor: Decodable { let stream_id: String; let next_ordinal: Int }
            let after: Cursor
        }
        let after = try JSONDecoder().decode(Wire.self, from: request).after
        XCTAssertEqual(after.stream_id.lowercased(), stream)
        XCTAssertEqual(after.next_ordinal, 5)
    }

    func testReplacementDropsOldWordsAndStopLeavesNoReplayCursor() throws {
        let reading = MeetingProvisionalReading()
        let original = "b78bb4c2-a9d6-41d1-b372-5c0949ba6f0c"
        let replacement = "9b5eb047-2439-4764-aea2-6561352e0ab7"
        reading.apply(try update("snapshot", stream: original, next: 2, turns: [
            turn(0, 10, "microphone"), turn(1, 30, "microphone"),
        ]))
        reading.apply(try update("snapshot", stream: replacement, next: 1, turns: [turn(0, 50, "system_audio")]))
        let old = try update("append", stream: original, next: 3, turns: [turn(2, 60, "microphone")])
        reading.apply(old)
        XCTAssertEqual(reading.segments.map(\.startOffsetNs), [50])
        let terminal = #"{"session_id":"fixture","update":{"kind":"ended"}}"#
        reading.apply(try Core.decoder.decode(MeetingProvisionalTranscript.self, from: Data(terminal.utf8)).update)
        reading.apply(old)
        XCTAssertTrue(reading.segments.isEmpty)
        XCTAssertNil(reading.cursor)
    }

    func testReaderNavigationKeepsAnIdentifiedLineWhenAdditionalMatchesArrive() {
        var reader = TranscriptMatchNavigation()
        reader.replace(with: ["first", "last"])
        XCTAssertEqual(reader.move(forward: false), "last")
        reader.replace(with: ["first", "late match from search", "last"])
        XCTAssertEqual(reader.selected, "last")
        XCTAssertEqual(reader.move(forward: true), "first")
        XCTAssertEqual(reader.move(forward: true), "late match from search")
        reader.replace(with: [])
        XCTAssertNil(reader.move(forward: true))
    }

    private func update(
        _ kind: String, stream: String, next: UInt64, turns: [String]
    ) throws -> MeetingProvisionalTranscript.Update {
        let value = """
        {"session_id":"fixture","update":{"kind":"\(kind)",
        "cursor":{"stream_id":"\(stream)","next_ordinal":\(next)},"segments":[\(turns.joined(separator: ","))]}}
        """
        return try Core.decoder.decode(MeetingProvisionalTranscript.self, from: Data(value.utf8)).update
    }

    private func turn(_ id: UInt64, _ clock: Int, _ source: String) -> String {
        """
        {"segment_id":\(id),"track_id":"\(source)","source_kind":"\(source)",
        "speaker":{"kind":"unknown"},"start_offset_ns":\(clock),"end_offset_ns":\(clock + 1),"text":"turn \(id)"}
        """
    }
}
