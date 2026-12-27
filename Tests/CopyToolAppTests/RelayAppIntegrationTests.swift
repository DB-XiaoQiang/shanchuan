import XCTest
import CopyToolCore
@testable import CopyToolApp

final class RelayAppIntegrationTests: XCTestCase {
    @MainActor
    func testConnectionStoreAutoFallbackUsesRelayWhenDirectUnreachable() async throws {
        let directWorker = DirectStub()
        let relayWorker = RelayStub()
        let store = FTPConnectionTestStore(
            makeTest: { directWorker },
            makeRelayTest: { relayWorker },
            probeDirect: { _, _ in false }
        )
        let input = FTPConnectionTestInput(
            host: "10.10.18.5",
            portText: "21",
            username: "lanuser",
            password: "secret",
            directory: "/share",
            transportMode: .auto,
            relayEndpoint: "https://relay.example.com",
            relayToken: "tok-12345"
        )
        store.test(input: input)
        let deadline = Date().addingTimeInterval(2)
        while store.isTesting && Date() < deadline {
            try await Task.sleep(nanoseconds: 10_000_000)
        }
        XCTAssertEqual(directWorker.calls, 0)
        XCTAssertEqual(relayWorker.calls, 1)
        XCTAssertEqual(store.state, .successRelay(autoFallback: true))
        XCTAssertEqual(store.localizedText, L10n.text("直连不可达，已自动通过中继连通目标 FTP 目录。"))
    }

    @MainActor
    func testSettingsAutosavePersistsRelayEndpointModeAndToken() {
        var savedPrefs = AppPreferences()
        savedPrefs.host = "10.10.18.5"
        savedPrefs.username = "lanuser"
        savedPrefs.directory = "/share"
        var savedPassword = "ftp-secret"
        var savedToken = ""

        let store = SettingsAutosaveStore(delayNanoseconds: 10_000_000)
        store.connectWithRelay(
            current: { (savedPrefs, savedPassword, savedToken) },
            save: { prefs, password, token in
                savedPrefs = prefs
                savedPassword = password
                savedToken = token
                return nil
            }
        )
        store.draft.transportMode = .auto
        store.draft.relayEndpoint = "https://relay.example.com"
        store.relayToken = "relay-secret-token"
        store.schedule()
        store.flush()

        XCTAssertEqual(store.status, .saved)
        XCTAssertEqual(savedPrefs.transportMode, .auto)
        XCTAssertEqual(savedPrefs.relayEndpoint, "https://relay.example.com")
        XCTAssertEqual(savedToken, "relay-secret-token")
    }
}

private final class DirectStub: FTPConnectionTesting, @unchecked Sendable {
    private let lock = NSLock()
    private var _calls = 0
    var calls: Int { lock.lock(); defer { lock.unlock() }; return _calls }
    func test(settings: FTPSettings) throws { lock.lock(); _calls += 1; lock.unlock() }
    func cancel() {}
}

private final class RelayStub: RelayConnectionTesting, @unchecked Sendable {
    private let lock = NSLock()
    private var _calls = 0
    var calls: Int { lock.lock(); defer { lock.unlock() }; return _calls }
    func test(settings: RelaySettings) throws { lock.lock(); _calls += 1; lock.unlock() }
    func cancel() {}
}
