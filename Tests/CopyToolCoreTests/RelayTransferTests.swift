import XCTest
import Darwin
@testable import CopyToolCore

final class RelayTransferTests: XCTestCase {
    func testRelayEndpointValidationEnforcesHTTPSAndAllowsLoopback() {
        XCTAssertNil(RelayEndpointValidation.validate("https://relay.example.com"))
        XCTAssertNil(RelayEndpointValidation.validate("https://relay.example.com:8443/"))
        XCTAssertNil(RelayEndpointValidation.validate("http://127.0.0.1:18443"))
        XCTAssertNil(RelayEndpointValidation.validate("http://localhost:18443"))
        XCTAssertNil(RelayEndpointValidation.validate("http://[::1]:18443"))

        XCTAssertNotNil(RelayEndpointValidation.validate(""))
        XCTAssertNotNil(RelayEndpointValidation.validate("http://100.124.157.109:8443"))
        XCTAssertNotNil(RelayEndpointValidation.validate("http://relay.example.com"))
        XCTAssertNotNil(RelayEndpointValidation.validate("ftp://relay.example.com"))
        XCTAssertNotNil(RelayEndpointValidation.validate("https://user:pass@relay.example.com"))
        XCTAssertNotNil(RelayEndpointValidation.validate("https://relay.example.com/path?x=1"))
        XCTAssertEqual(RelayEndpointValidation.normalize("  https://relay.example.com///  "), "https://relay.example.com")
    }

    func testPreferencesBackwardCompatibilityAndModeValidation() throws {
        let legacyJSON = #"{"host":"10.10.18.5","port":21,"username":"tester","directory":"/share"}"#
        let decoded = try JSONDecoder().decode(AppPreferences.self, from: Data(legacyJSON.utf8))
        XCTAssertEqual(decoded.transportMode, .direct)
        XCTAssertEqual(decoded.relayEndpoint, "")
        XCTAssertNil(decoded.validationError)

        // Relay-only mode does not require LAN FTP host/username
        var relayOnly = AppPreferences()
        relayOnly.transportMode = .relay
        relayOnly.directory = "/share"
        relayOnly.relayEndpoint = "https://relay.example.com"
        XCTAssertNil(relayOnly.validationError)

        // Auto mode requires both FTP host/username and valid relay endpoint
        var autoMode = AppPreferences()
        autoMode.transportMode = .auto
        autoMode.host = "10.10.18.5"
        autoMode.username = "tester"
        autoMode.directory = "/share"
        XCTAssertNotNil(autoMode.validationError)
        autoMode.relayEndpoint = "https://relay.example.com"
        XCTAssertNil(autoMode.validationError)
    }

    func testTCPProbeDetectsOpenAndClosedLoopbackPorts() throws {
        let server = try LoopbackRelayHTTPServer(token: "probe-token", allowedPrefix: "/share")
        defer { server.stop() }

        XCTAssertTrue(RelayConnectionProbe.isDirectFTPReachable(host: "127.0.0.1", port: Int(server.port), timeoutSeconds: 1.0))

        // Open and immediately close a socket to obtain a closed local port
        let closedPort = try LoopbackRelayHTTPServer.unusedPort()
        XCTAssertFalse(RelayConnectionProbe.isDirectFTPReachable(host: "127.0.0.1", port: Int(closedPort), timeoutSeconds: 0.5))
    }

    func testUploadViaRelayAndHealthCheckAgainstLoopbackServer() throws {
        let token = "swift-relay-secret-token-2026"
        let server = try LoopbackRelayHTTPServer(token: token, allowedPrefix: "/share")
        defer { server.stop() }
        let endpoint = "http://127.0.0.1:\(server.port)"

        // 1. Health check succeeds with valid token & allowed dir
        let health = RelayConnectionTest()
        try health.test(settings: RelaySettings(endpoint: endpoint, token: token, directory: "/share"))

        // 2. Wrong token -> relayUnauthorized and token not leaked
        do {
            try RelayConnectionTest().test(settings: RelaySettings(endpoint: endpoint, token: "bad-secret-xyz", directory: "/share"))
            XCTFail("Expected unauthorized error")
        } catch let error as FTPConnectionTestError {
            XCTAssertEqual(error, .relayUnauthorized)
            XCTAssertFalse((error.errorDescription ?? "").contains("bad-secret-xyz"))
        }

        // 3. Disallowed directory -> relayForbiddenDirectory
        do {
            try RelayConnectionTest().test(settings: RelaySettings(endpoint: endpoint, token: token, directory: "/other"))
            XCTFail("Expected forbidden directory error")
        } catch let error as FTPConnectionTestError {
            XCTAssertEqual(error, .relayForbiddenDirectory)
        }

        // 4. Streaming upload via curl (including Expect: 100-continue for >1KB payload)
        let tempFile = FileManager.default.temporaryDirectory.appendingPathComponent("relay-swift-\(UUID().uuidString).bin")
        let payload = Data((0..<(96 * 1024)).map { UInt8($0 % 251) })
        try payload.write(to: tempFile)
        defer { try? FileManager.default.removeItem(at: tempFile) }

        let transfer = FTPTransfer()
        final class ProgressBox: @unchecked Sendable {
            private let lock = NSLock()
            private var values: [Double] = []
            func append(_ v: Double) { lock.lock(); values.append(v); lock.unlock() }
            var last: Double? { lock.lock(); defer { lock.unlock() }; return values.last }
        }
        let progressBox = ProgressBox()
        try transfer.uploadViaRelay(
            file: tempFile,
            directory: "/share/system_temp",
            remoteName: "sample_payload",
            relay: RelaySettings(endpoint: endpoint, token: token, directory: "/share")
        ) { value in
            progressBox.append(value)
        }

        XCTAssertEqual(progressBox.last, 1.0)
        XCTAssertEqual(server.uploadedData(for: "/share/system_temp/sample_payload"), payload)
    }
}

private final class LoopbackRelayHTTPServer: @unchecked Sendable {
    let port: UInt16
    private let listenFD: Int32
    private let token: String
    private let allowedPrefix: String
    private let lock = NSLock()
    private var stopped = false
    private var uploads: [String: Data] = [:]

    init(token: String, allowedPrefix: String) throws {
        self.token = token
        self.allowedPrefix = allowedPrefix
        let fd = socket(AF_INET, SOCK_STREAM, 0)
        guard fd >= 0 else { throw NSError(domain: "LoopbackServer", code: 1) }
        var reuse: Int32 = 1
        setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &reuse, socklen_t(MemoryLayout<Int32>.size))
        var addr = sockaddr_in()
        addr.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
        addr.sin_family = sa_family_t(AF_INET)
        addr.sin_port = 0
        addr.sin_addr = in_addr(s_addr: inet_addr("127.0.0.1"))
        let bindOK = withUnsafePointer(to: &addr) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                Darwin.bind(fd, $0, socklen_t(MemoryLayout<sockaddr_in>.size))
            }
        }
        guard bindOK == 0, Darwin.listen(fd, 16) == 0 else {
            close(fd)
            throw NSError(domain: "LoopbackServer", code: 2)
        }
        var bound = sockaddr_in()
        var len = socklen_t(MemoryLayout<sockaddr_in>.size)
        _ = withUnsafeMutablePointer(to: &bound) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                getsockname(fd, $0, &len)
            }
        }
        self.listenFD = fd
        self.port = UInt16(bigEndian: bound.sin_port)

        DispatchQueue.global(qos: .userInitiated).async { [weak self] in
            self?.acceptLoop()
        }
    }

    static func unusedPort() throws -> UInt16 {
        let fd = socket(AF_INET, SOCK_STREAM, 0)
        guard fd >= 0 else { throw NSError(domain: "LoopbackServer", code: 3) }
        defer { close(fd) }
        var addr = sockaddr_in()
        addr.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
        addr.sin_family = sa_family_t(AF_INET)
        addr.sin_port = 0
        addr.sin_addr = in_addr(s_addr: inet_addr("127.0.0.1"))
        _ = withUnsafePointer(to: &addr) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                Darwin.bind(fd, $0, socklen_t(MemoryLayout<sockaddr_in>.size))
            }
        }
        var bound = sockaddr_in()
        var len = socklen_t(MemoryLayout<sockaddr_in>.size)
        _ = withUnsafeMutablePointer(to: &bound) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                getsockname(fd, $0, &len)
            }
        }
        return UInt16(bigEndian: bound.sin_port)
    }

    func uploadedData(for key: String) -> Data? {
        lock.lock(); defer { lock.unlock() }
        return uploads[key]
    }

    func stop() {
        lock.lock(); stopped = true; lock.unlock()
        Darwin.shutdown(listenFD, SHUT_RDWR)
        close(listenFD)
    }

    private func acceptLoop() {
        while true {
            var clientAddr = sockaddr_in()
            var len = socklen_t(MemoryLayout<sockaddr_in>.size)
            let clientFD = withUnsafeMutablePointer(to: &clientAddr) {
                $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                    Darwin.accept(listenFD, $0, &len)
                }
            }
            if clientFD < 0 { break }
            lock.lock(); let isStopped = stopped; lock.unlock()
            if isStopped { close(clientFD); break }
            DispatchQueue.global(qos: .userInitiated).async { [weak self] in
                self?.handle(fd: clientFD)
            }
        }
    }

    private func handle(fd: Int32) {
        defer { close(fd) }
        var buffer = Data()
        var tmp = [UInt8](repeating: 0, count: 16_384)
        let sep = Data("\r\n\r\n".utf8)
        var headerEnd: Range<Data.Index>?
        while headerEnd == nil {
            let n = Darwin.read(fd, &tmp, tmp.count)
            if n <= 0 { return }
            buffer.append(tmp, count: n)
            headerEnd = buffer.range(of: sep)
        }
        guard let end = headerEnd else { return }
        let headText = String(decoding: buffer[..<end.lowerBound], as: UTF8.self)
        var body = Data(buffer[end.upperBound...])
        let lines = headText.components(separatedBy: "\r\n")
        guard let first = lines.first else { return }
        let parts = first.split(separator: " ")
        guard parts.count >= 2 else { return }
        let method = String(parts[0])
        let target = String(parts[1])
        var headers: [String: String] = [:]
        for line in lines.dropFirst() {
            if let colon = line.firstIndex(of: ":") {
                let k = String(line[..<colon]).trimmingCharacters(in: .whitespaces).lowercased()
                let v = String(line[line.index(after: colon)...]).trimmingCharacters(in: .whitespaces)
                headers[k] = v
            }
        }

        if headers["authorization"] != "Bearer \(token)" {
            writeJSON(fd: fd, status: 401, reason: "Unauthorized", body: #"{"error":"unauthorized"}"#)
            return
        }

        let comps = URLComponents(string: "http://127.0.0.1" + target)
        let path = comps?.path ?? ""
        let dir = comps?.queryItems?.first(where: { $0.name == "dir" })?.value ?? ""
        let name = comps?.queryItems?.first(where: { $0.name == "name" })?.value ?? ""

        let allowed = dir == allowedPrefix || dir.hasPrefix(allowedPrefix + "/")
        if !allowed {
            writeJSON(fd: fd, status: 403, reason: "Forbidden", body: #"{"error":"forbidden_directory"}"#)
            return
        }

        if method == "GET" && path == "/v1/health" {
            writeJSON(fd: fd, status: 200, reason: "OK", body: #"{"status":"ok"}"#)
            return
        }

        if method == "PUT" && path == "/v1/upload" {
            if headers["expect"]?.lowercased().contains("100-continue") == true {
                let cont = Data("HTTP/1.1 100 Continue\r\n\r\n".utf8)
                _ = cont.withUnsafeBytes { Darwin.write(fd, $0.baseAddress, cont.count) }
            }
            let expected = Int(headers["content-length"] ?? "") ?? 0
            while body.count < expected {
                let n = Darwin.read(fd, &tmp, tmp.count)
                if n <= 0 { break }
                body.append(tmp, count: n)
            }
            lock.lock()
            uploads["\(dir)/\(name)"] = body
            lock.unlock()
            writeJSON(fd: fd, status: 200, reason: "OK", body: #"{"status":"ok","bytes":\#(body.count)}"#)
            return
        }

        writeJSON(fd: fd, status: 404, reason: "Not Found", body: #"{"error":"not_found"}"#)
    }

    private func writeJSON(fd: Int32, status: Int, reason: String, body: String) {
        let resp = "HTTP/1.1 \(status) \(reason)\r\nContent-Type: application/json\r\nContent-Length: \(body.utf8.count)\r\nConnection: close\r\n\r\n\(body)"
        let data = Data(resp.utf8)
        _ = data.withUnsafeBytes { Darwin.write(fd, $0.baseAddress, data.count) }
    }
}
