import SwiftUI
import CopyToolCore

/// 使用设置窗口的当前输入，不回退到此前保存的端口或凭据。
struct FTPConnectionTestInput: Equatable, Sendable {
    var host: String
    var portText: String
    var username: String
    var password: String
    var directory: String
    var transportMode: TransportMode = .direct
    var relayEndpoint: String = ""
    var relayToken: String = ""

    func settings() throws -> FTPSettings {
        guard !host.isEmpty,
              !host.unicodeScalars.contains(where: { CharacterSet.whitespacesAndNewlines.contains($0) }) else {
            throw FTPConnectionTestError.invalidSettings(L10n.text("请填写不含空白字符的 FTP 主机名或 IP。"))
        }
        guard !portText.isEmpty,
              portText.utf8.allSatisfy({ (48...57).contains($0) }),
              let port = Int(portText), (1...65535).contains(port) else {
            throw FTPConnectionTestError.invalidSettings(L10n.text("FTP 端口须为 1–65535 的十进制数字。"))
        }
        guard directory.hasPrefix("/") else {
            throw FTPConnectionTestError.invalidSettings(L10n.text("FTP 目标目录须以 / 开头；服务器根目录请填写 /。"))
        }
        return FTPSettings(host: host, port: port, username: username,
                           password: password, directory: directory)
    }

    func relaySettings() throws -> RelaySettings {
        guard directory.hasPrefix("/") else {
            throw FTPConnectionTestError.invalidSettings(L10n.text("FTP 目标目录须以 / 开头；服务器根目录请填写 /。"))
        }
        if let err = RelayEndpointValidation.validate(relayEndpoint) {
            throw FTPConnectionTestError.invalidSettings(err)
        }
        if let err = RelayEndpointValidation.validateToken(relayToken) {
            throw FTPConnectionTestError.invalidSettings(err)
        }
        return RelaySettings(endpoint: relayEndpoint, token: relayToken, directory: directory)
    }
}

protocol FTPConnectionTesting: Sendable {
    func test(settings: FTPSettings) throws
    func cancel()
}

protocol RelayConnectionTesting: Sendable {
    func test(settings: RelaySettings) throws
    func cancel()
}

extension FTPConnectionTest: FTPConnectionTesting {}
extension RelayConnectionTest: RelayConnectionTesting {}

/// 每次点击使用独立测试实例；修改输入或关窗后忽略旧实例的迟到结果。
@MainActor final class FTPConnectionTestStore: ObservableObject {
    enum State: Equatable {
        case idle, testing, success, successRelay(autoFallback: Bool), failed(String)

        var text: String {
            switch self {
            case .idle: return ""
            case .testing: return L10n.text("正在测试 FTP 连接…")
            case .success: return L10n.text("连接成功，已登录且目标目录可访问。")
            case .successRelay(let autoFallback):
                return autoFallback
                    ? L10n.text("直连不可达，已自动通过中继连通目标 FTP 目录。")
                    : L10n.text("连接成功，已通过中继连通目标 FTP 目录。")
            case .failed(let message): return message
            }
        }
    }

    @Published private(set) var state = State.idle {
        didSet {
            if case .failed(let text) = state { failureSource = L10n.capture(text) }
            else { failureSource = nil }
        }
    }
    private var failureSource: L10n.Snapshot?
    var localizedText: String {
        if case .failed(let text) = state { return (failureSource ?? L10n.capture(text)).rendered }
        return state.text
    }
    var isTesting: Bool { state == .testing }

    private var latestInput: FTPConnectionTestInput?
    private var generation = UUID()
    private var activeTest: (any FTPConnectionTesting)?
    private var activeRelayTest: (any RelayConnectionTesting)?
    private let makeTest: @Sendable () -> any FTPConnectionTesting
    private let makeRelayTest: @Sendable () -> any RelayConnectionTesting
    private let probeDirect: @Sendable (String, Int) -> Bool

    init(makeTest: @escaping @Sendable () -> any FTPConnectionTesting = { FTPConnectionTest() },
         makeRelayTest: @escaping @Sendable () -> any RelayConnectionTesting = { RelayConnectionTest() },
         probeDirect: @escaping @Sendable (String, Int) -> Bool = { host, port in
             RelayConnectionProbe.isDirectFTPReachable(host: host, port: port, timeoutSeconds: 2.0)
         }) {
        self.makeTest = makeTest
        self.makeRelayTest = makeRelayTest
        self.probeDirect = probeDirect
    }

    func test(input: FTPConnectionTestInput) {
        guard !isTesting else { return }
        latestInput = input
        let ftpSettings: FTPSettings?
        let relaySettings: RelaySettings?
        do {
            switch input.transportMode {
            case .direct:
                ftpSettings = try input.settings()
                relaySettings = nil
            case .relay:
                ftpSettings = nil
                relaySettings = try input.relaySettings()
            case .auto:
                ftpSettings = try input.settings()
                relaySettings = try input.relaySettings()
            }
        } catch {
            let origin = Self.safeErrorSnapshot(error, secrets: [input.password, input.relayToken])
            state = .failed(origin.rendered); failureSource = origin
            return
        }

        let id = UUID()
        generation = id
        state = .testing
        let secrets = [input.password, input.relayToken]

        switch input.transportMode {
        case .direct:
            let test = makeTest()
            activeTest = test
            let settings = ftpSettings!
            DispatchQueue.global(qos: .utility).async { [weak self] in
                let outcome: Outcome
                do { try test.test(settings: settings); outcome = .success }
                catch FTPConnectionTestError.cancelled { outcome = .cancelled }
                catch { outcome = .failed(Self.safeErrorSnapshot(error, secrets: secrets)) }
                Task { @MainActor [weak self] in
                    self?.complete(outcome, generation: id)
                }
            }
        case .relay:
            let relayTest = makeRelayTest()
            activeRelayTest = relayTest
            let relay = relaySettings!
            DispatchQueue.global(qos: .utility).async { [weak self] in
                let outcome: Outcome
                do { try relayTest.test(settings: relay); outcome = .successRelay(autoFallback: false) }
                catch FTPConnectionTestError.cancelled { outcome = .cancelled }
                catch { outcome = .failed(Self.safeErrorSnapshot(error, secrets: secrets)) }
                Task { @MainActor [weak self] in
                    self?.complete(outcome, generation: id)
                }
            }
        case .auto:
            let directTest = makeTest()
            let relayTest = makeRelayTest()
            let probe = probeDirect
            activeTest = directTest
            activeRelayTest = relayTest
            let ftp = ftpSettings!
            let relay = relaySettings!
            DispatchQueue.global(qos: .utility).async { [weak self] in
                let outcome: Outcome
                if probe(ftp.host, ftp.port) {
                    do { try directTest.test(settings: ftp); outcome = .success }
                    catch FTPConnectionTestError.cancelled { outcome = .cancelled }
                    catch { outcome = .failed(Self.safeErrorSnapshot(error, secrets: secrets)) }
                } else {
                    do { try relayTest.test(settings: relay); outcome = .successRelay(autoFallback: true) }
                    catch FTPConnectionTestError.cancelled { outcome = .cancelled }
                    catch { outcome = .failed(Self.safeErrorSnapshot(error, secrets: secrets)) }
                }
                Task { @MainActor [weak self] in
                    self?.complete(outcome, generation: id)
                }
            }
        }
    }

    func inputChanged(_ input: FTPConnectionTestInput) {
        guard latestInput != input else { return }
        cancel()
        latestInput = input
    }

    func cancel() {
        generation = UUID()
        activeTest?.cancel()
        activeTest = nil
        activeRelayTest?.cancel()
        activeRelayTest = nil
        state = .idle
    }

    private enum Outcome: Sendable {
        case success, successRelay(autoFallback: Bool), cancelled, failed(L10n.Snapshot)
    }

    private func complete(_ outcome: Outcome, generation id: UUID) {
        guard generation == id, isTesting else { return }
        activeTest = nil
        activeRelayTest = nil
        switch outcome {
        case .success: state = .success
        case .successRelay(let autoFallback): state = .successRelay(autoFallback: autoFallback)
        case .cancelled: state = .idle
        case .failed(let origin): state = .failed(origin.rendered); failureSource = origin
        }
    }

    private nonisolated static func safeErrorSnapshot(_ error: Error, secrets: [String]) -> L10n.Snapshot {
        // 仅显示 Core 定义的错误，第三方/系统错误文本可能带出服务器回显或凭据。
        guard let connectionError = error as? FTPConnectionTestError else {
            return L10n.snapshot("FTP 连接测试失败，请检查服务状态和配置。")
        }
        let message = connectionError.errorDescription ?? L10n.text("FTP 连接测试失败。")
        return L10n.capture(message).sanitized(secrets: secrets.filter { !$0.isEmpty },
                                              singleLine: true, maximumLength: 500)
    }

    deinit {
        activeTest?.cancel()
        activeRelayTest?.cancel()
    }
}
