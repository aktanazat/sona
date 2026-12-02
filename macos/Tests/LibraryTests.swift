import XCTest

final class LibraryTests: XCTestCase {
    /// The limit can land while the reader has the field focused. Leaving the
    /// field untouched must not save the number it showed before, which would
    /// delete every unsaved dictation past it.
    func testOnlyATypedLimitIsSaved() {
        var draft = LimitDraft()
        draft.follow(0, editing: false)
        draft.follow(100, editing: true)
        XCTAssertEqual(draft.text, "100", "an untouched field shows the limit that landed")
        XCTAssertNil(draft.commit(ceiling: 1000), "leaving it untouched saves nothing")

        draft.text = "25"
        draft.follow(60, editing: true)
        XCTAssertEqual(draft.text, "25", "a limit landing mid-edit leaves the typing alone")
        XCTAssertEqual(draft.commit(ceiling: 1000), 25)
    }

    /// The core reports a history file it cannot open as encrypted with a
    /// reason. Privacy must say it cannot be read: neither that it is
    /// encrypted at rest nor that it is stored unencrypted.
    func testLockedHistoryReadsAsUnreadable() throws {
        for reason in ["key_rejected", "key_unavailable", "encryption_unavailable"] {
            let status = try storage(encrypted: true, reason: reason)
            XCTAssertEqual(status.word, "Locked")
            XCTAssertTrue(status.sentence?.hasSuffix("so history cannot be read.") == true, status.sentence ?? "")
        }
        XCTAssertEqual(try storage(encrypted: true, reason: nil).word, "Encrypted at rest")
        let plain = try storage(encrypted: false, reason: "key_unavailable")
        XCTAssertEqual(plain.word, "Not encrypted")
        XCTAssertTrue(plain.sentence?.hasSuffix("so history is stored unencrypted.") == true, plain.sentence ?? "")
    }

    /// Imports bring dictations from earlier years. Their day heading names
    /// the year, so one is never read as a day of this year.
    func testADayFromAnEarlierYearShowsItsYear() throws {
        let lastYear = try XCTUnwrap(Calendar.current.date(byAdding: .year, value: -1, to: .now))
        let year = Calendar.current.component(.year, from: lastYear)
        XCTAssertTrue(lastYear.relativeDay.hasSuffix(" \(year)"), lastYear.relativeDay)
    }

    /// One read of a history event gives the page both the change and the
    /// row it carries; a change without an entry still arrives.
    func testAHistoryEventIsReadOnceAsChangeAndRow() throws {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let added = #"{"action":"added","entry":{"id":5,"timestamp":1,"saved":false,"title":"t","#
            + #""transcription_text":" heard ","post_processed_text":null,"parent_id":2}}"#
        let event = try decoder.decode(HistoryRowUpdate.self, from: Data(added.utf8))
        guard case .added(let entry) = event.update else { return XCTFail("\(event.update)") }
        XCTAssertEqual(entry.id, 5)
        XCTAssertEqual(event.entry?.spokenText, "heard")
        XCTAssertEqual(event.entry?.parentId, 2)

        let deleted = try decoder.decode(HistoryRowUpdate.self, from: Data(#"{"action":"deleted","id":5}"#.utf8))
        guard case .deleted(5) = deleted.update else { return XCTFail("\(deleted.update)") }
        XCTAssertNil(deleted.entry)
    }

    func testLaterSearchPageJoinsAnEarlierDayWithoutMovingOrDuplicatingIt() throws {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        func row(_ id: Int, _ time: Int, _ text: String) throws -> HistoryRow {
            let data = Data(#"{"id":\#(id),"timestamp":\#(time),"saved":false,"title":"Dictation","transcription_text":"\#(text)"}"#.utf8)
            return try decoder.decode(HistoryRow.self, from: data)
        }
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = try XCTUnwrap(TimeZone(secondsFromGMT: 0))
        var groups = HistoryDays()
        groups.append([
            try row(7, 180_000, "first result"),
            try row(6, 90_000, "second result"),
        ], kept: [5], calendar: calendar)
        groups.append([
            try row(5, 178_000, ""),
            try row(4, 176_000, "later result"),
            try row(3, 10_000, ""),
        ], kept: [5], calendar: calendar)

        XCTAssertEqual(groups.entries.map(\.id.timeIntervalSince1970), [172_800, 86_400, 0])
        XCTAssertEqual(groups.entries.map { $0.spoken.map(\.id) }, [[7, 4], [6], []])
        XCTAssertEqual(groups.entries.map { $0.silent.map(\.id) }, [[], [], [3]])
    }

    func testCaptureTimingKeepsMillisecondsAndDoesNotInventMissingStages() throws {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let oldMode = #"{"settings_revision":1,"mode_id":"message","context_policy":"none","prompt_preset":"minimalist_cleanup"}"#
        XCTAssertNil(try decoder.decode(ReceiptMode.self, from: Data(oldMode.utf8)).captureTiming)
        let timing = #","capture_timing":{"start_to_first_sample_ms":0,"stop_to_final_recognition_ms":237}"#
        let mode = try decoder.decode(ReceiptMode.self, from: Data((oldMode.dropLast() + timing + "}").utf8))
        let measured = try XCTUnwrap(mode.captureTiming)
        XCTAssertEqual(LibraryClock.latency(try XCTUnwrap(measured.startToFirstSampleMs)), "0 ms")
        XCTAssertEqual(LibraryClock.latency(try XCTUnwrap(measured.stopToFinalRecognitionMs)), "237 ms")
        XCTAssertNil(measured.startToFirstPartialMs)
        XCTAssertNil(measured.cleanupAttemptMs)
    }

    func testDeliveryTimingDoesNotChangeTheUnconfirmedOutcome() throws {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let oldDelivery = #"{"method":"clipboard_paste","outcome":"dispatched_but_unconfirmed"}"#
        XCTAssertNil(try decoder.decode(ReceiptDelivery.self, from: Data(oldDelivery.utf8)).observationMs)
        let current = oldDelivery.dropLast() + #","observation_ms":17}"#
        let delivery = try decoder.decode(ReceiptDelivery.self, from: Data(current.utf8))
        XCTAssertEqual(delivery.outcome, .dispatchedButUnconfirmed)
        XCTAssertEqual(LibraryClock.latency(try XCTUnwrap(delivery.observationMs)), "17 ms")
    }

    func testSavedTranscriptOffersOnlyModesWithCleanup() throws {
        let payload = """
        {"active_mode_id":"raw","modes":[
          {"id":"raw","name":"Raw","llm":{"enabled":false}},
          {"id":"none","name":"No cleanup","llm":{"enabled":true,"cleanup_level":"none"}},
          {"id":"legacy","name":"Original preset","llm":{"enabled":true}},
          {"id":"light","name":"Light cleanup","llm":{"enabled":true,"cleanup_level":"light"}}
        ]}
        """
        let result = try Core.decoder.decode(ReprocessModeList.self, from: Data(payload.utf8))
        XCTAssertEqual(result.modes.filter(\.offersCleanup).map(\.id), ["legacy", "light"])
    }

    private func storage(encrypted: Bool, reason: String?) throws -> StorageStatus {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let reason = reason.map { "\"\($0)\"" } ?? "null"
        let json = #"{"encrypted":\#(encrypted),"migrated_at":null,"reason":\#(reason)}"#
        return try decoder.decode(StorageStatus.self, from: Data(json.utf8))
    }
}
