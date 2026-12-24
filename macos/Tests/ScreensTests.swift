import XCTest

/// Page links, and the list of them the app ships for agents.
final class ScreensTests: XCTestCase {
    private struct Screen: Decodable, Equatable {
        let name: String
        let `in`: String?
        let link: String
    }

    private struct Screens: Decodable {
        let screens: [Screen]
        let looks: [String: [String]]
    }

    private func shipped() throws -> Screens {
        let file = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent().deletingLastPathComponent()
            .appendingPathComponent("Sona/screens.json")
        return try JSONDecoder().decode(Screens.self, from: Data(contentsOf: file))
    }

    /// An agent goes to a page by its name in `screens.json`. A page added,
    /// renamed or removed without the list following leaves it a dead name.
    func testScreensJSONListsEveryPageByItsTitle() throws {
        let shipped = try shipped().screens
        let expected = PageLink.all.map { page in
            Screen(name: page.title, in: { if case .settings = page { "Settings" } else { nil } }(), link: page.link)
        }
        XCTAssertEqual(expected.filter { !shipped.contains($0) }.map(\.link), [], "missing from screens.json")
        XCTAssertEqual(shipped.filter { !expected.contains($0) }.map(\.link), [], "no such page in Sona")
        XCTAssertEqual(shipped.map(\.link), expected.map(\.link), "screens.json lists a page twice or in another order")
    }

    /// A harness starts Sona in each look with exactly these arguments.
    func testScreensJSONListsEveryLaunchLook() throws {
        let expected = Dictionary(uniqueKeysWithValues: LaunchLook.allCases.map { ($0.rawValue, $0.arguments) })
        XCTAssertEqual(try shipped().looks, expected)
        XCTAssertEqual(LaunchLook.dark.arguments, ["-SonaAppearance", "dark"])
    }

    func testEveryPageLinkOpensItsPage() {
        for page in PageLink.all {
            XCTAssertEqual(PageLink(page.link), page, page.link)
        }
        XCTAssertEqual(PageLink("sona://settings/import-audio"), .settings(.importing))
        XCTAssertEqual(PageLink("SONA://GO/tasks/"), .place(.tasks))
    }

    /// The links in each list are told apart by where they lead, never by
    /// a name two pages share.
    func testNoTwoPagesShareALink() {
        let links = PageLink.all.map(\.link)
        XCTAssertEqual(Set(links).count, links.count)
    }

    func testAPageSonaDoesNotHaveOpensNothing() {
        XCTAssertEqual(PageLink("sona://go/no-such-page"), .unknown)
        XCTAssertEqual(PageLink("sona://settings/home"), .unknown)
        XCTAssertEqual(PageLink("sona://go/capture"), .unknown)
    }

    /// The same links the engine's route table refuses as malformed.
    func testOtherLinksAreNotPageLinks() {
        for link in ["sona://go", "sona://go/", "sona://settings", "sona://go/tasks/extra",
                     "sona://task/S-1", "sona://search?q=tasks", "https://go/tasks"] {
            XCTAssertNil(PageLink(link), link)
        }
    }
}
