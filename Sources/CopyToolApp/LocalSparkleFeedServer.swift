import Darwin
import Foundation

/// Loopback-only (`127.0.0.1`) ephemeral HTTP server that feeds Sparkle our already-downloaded,
/// P-256 + SHA-256 verified macOS update archive so Sparkle never re-downloads from GitHub.
/// Sparkle still performs its full Ed25519 signature and code-signing verification on the archive.
final class LocalSparkleFeedServer: @unchecked Sendable {
    let port: UInt16
    let token: String
    let archiveName: String
    let feedURL: String
    let archiveURL: String

    private let appcastData: Data
    private let archiveFileURL: URL
    private let listenFD: Int32
    private let stateLock = NSLock()
    private var stopped = false

    init(cacheDirectory: URL, archiveName: String = "Shanchuan-macos-arm64.zip", expectedVersion: String) throws {
        let appcastURL = cacheDirectory.appendingPathComponent("appcast.xml")
        let archiveURLOnDisk = cacheDirectory.appendingPathComponent(archiveName)
        guard FileManager.default.isReadableFile(atPath: appcastURL.path),
              FileManager.default.isReadableFile(atPath: archiveURLOnDisk.path) else {
            throw NSError(domain: "LocalSparkleFeedServer", code: 1,
                          userInfo: [NSLocalizedDescriptionKey: "本地更新缓存不完整。"])
        }
        let rawAppcast = try Data(contentsOf: appcastURL)
        let token = UUID().uuidString.replacingOccurrences(of: "-", with: "").lowercased()

        let fd = socket(AF_INET, SOCK_STREAM, 0)
        guard fd >= 0 else {
            throw NSError(domain: "LocalSparkleFeedServer", code: 2,
                          userInfo: [NSLocalizedDescriptionKey: "无法创建本地更新回环套接字。"])
        }
        var reuse: Int32 = 1
        setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &reuse, socklen_t(MemoryLayout<Int32>.size))

        var addr = sockaddr_in()
        addr.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
        addr.sin_family = sa_family_t(AF_INET)
        addr.sin_port = 0
        addr.sin_addr = in_addr(s_addr: INADDR_LOOPBACK.bigEndian)

        let bindResult = withUnsafePointer(to: &addr) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                bind(fd, $0, socklen_t(MemoryLayout<sockaddr_in>.size))
            }
        }
        guard bindResult == 0, listen(fd, 8) == 0 else {
            close(fd)
            throw NSError(domain: "LocalSparkleFeedServer", code: 3,
                          userInfo: [NSLocalizedDescriptionKey: "无法监听本地回环端口。"])
        }

        var boundAddr = sockaddr_in()
        var boundLen = socklen_t(MemoryLayout<sockaddr_in>.size)
        let nameResult = withUnsafeMutablePointer(to: &boundAddr) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                getsockname(fd, $0, &boundLen)
            }
        }
        guard nameResult == 0 else {
            close(fd)
            throw NSError(domain: "LocalSparkleFeedServer", code: 4,
                          userInfo: [NSLocalizedDescriptionKey: "无法获取本地回环端口。"])
        }

        let port = UInt16(bigEndian: boundAddr.sin_port)
        let localArchiveURL = "http://127.0.0.1:\(port)/\(token)/\(archiveName)"
        let rewrittenAppcast = try Self.rewriteAppcastEnclosureURL(
            rawAppcast,
            expectedVersion: expectedVersion,
            localArchiveURL: localArchiveURL
        )

        self.port = port
        self.token = token
        self.archiveName = archiveName
        self.feedURL = "http://127.0.0.1:\(port)/\(token)/appcast.xml"
        self.archiveURL = localArchiveURL
        self.appcastData = rewrittenAppcast
        self.archiveFileURL = archiveURLOnDisk
        self.listenFD = fd

        DispatchQueue.global(qos: .userInitiated).async { [weak self] in
            self?.acceptLoop()
        }
    }

    deinit {
        stop()
    }

    func stop() {
        stateLock.lock()
        if stopped {
            stateLock.unlock()
            return
        }
        stopped = true
        let fd = listenFD
        let port = self.port
        stateLock.unlock()

        shutdown(fd, SHUT_RDWR)
        close(fd)

        // Poke loopback accept() in case it is blocked on Darwin.
        let wakeFD = socket(AF_INET, SOCK_STREAM, 0)
        if wakeFD >= 0 {
            var addr = sockaddr_in()
            addr.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
            addr.sin_family = sa_family_t(AF_INET)
            addr.sin_port = port.bigEndian
            addr.sin_addr = in_addr(s_addr: INADDR_LOOPBACK.bigEndian)
            _ = withUnsafePointer(to: &addr) {
                $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                    connect(wakeFD, $0, socklen_t(MemoryLayout<sockaddr_in>.size))
                }
            }
            close(wakeFD)
        }
    }

    private func isStopped() -> Bool {
        stateLock.lock()
        defer { stateLock.unlock() }
        return stopped
    }

    private func acceptLoop() {
        while !isStopped() {
            var clientAddr = sockaddr_in()
            var clientLen = socklen_t(MemoryLayout<sockaddr_in>.size)
            let clientFD = withUnsafeMutablePointer(to: &clientAddr) {
                $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                    accept(listenFD, $0, &clientLen)
                }
            }
            if clientFD < 0 {
                if isStopped() { break }
                if errno == EINTR { continue }
                break
            }
            if isStopped() {
                close(clientFD)
                break
            }
            DispatchQueue.global(qos: .userInitiated).async { [weak self] in
                self?.handleClient(clientFD)
            }
        }
    }

    private func handleClient(_ fd: Int32) {
        defer { close(fd) }
        var nosigpipe: Int32 = 1
        setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &nosigpipe, socklen_t(MemoryLayout<Int32>.size))
        var tv = timeval(tv_sec: 15, tv_usec: 0)
        setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, socklen_t(MemoryLayout<timeval>.size))
        setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &tv, socklen_t(MemoryLayout<timeval>.size))

        var buffer = [UInt8](repeating: 0, count: 8192)
        var requestData = Data()
        while requestData.count < 16384 {
            let n = recv(fd, &buffer, buffer.count, 0)
            if n <= 0 { break }
            requestData.append(buffer, count: n)
            if requestData.range(of: Data("\r\n\r\n".utf8)) != nil { break }
        }
        guard let requestText = String(data: requestData, encoding: .utf8),
              let firstLine = requestText.components(separatedBy: "\r\n").first else {
            return
        }
        let parts = firstLine.split(separator: " ")
        guard parts.count >= 2 else { return }
        let method = String(parts[0]).uppercased()
        let rawPath = String(parts[1]).split(separator: "?", maxSplits: 1).first.map(String.init) ?? ""
        guard method == "GET" || method == "HEAD" else {
            sendSimple(fd, status: "405 Method Not Allowed", body: Data())
            return
        }

        let appcastPath = "/\(token)/appcast.xml"
        let archivePath = "/\(token)/\(archiveName)"
        if rawPath == appcastPath {
            let header = "HTTP/1.1 200 OK\r\nContent-Type: application/xml; charset=utf-8\r\nContent-Length: \(appcastData.count)\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n"
            sendAll(fd, Data(header.utf8))
            if method == "GET" { sendAll(fd, appcastData) }
            return
        }
        if rawPath == archivePath {
            guard let attrs = try? FileManager.default.attributesOfItem(atPath: archiveFileURL.path),
                  let fileSize = (attrs[.size] as? NSNumber)?.int64Value,
                  let handle = try? FileHandle(forReadingFrom: archiveFileURL) else {
                sendSimple(fd, status: "404 Not Found", body: Data())
                return
            }
            defer { try? handle.close() }
            let header = "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: \(fileSize)\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n"
            guard sendAll(fd, Data(header.utf8)) else { return }
            if method == "GET" {
                while !isStopped() {
                    let chunk = (try? handle.read(upToCount: 256 * 1024)) ?? Data()
                    if chunk.isEmpty { break }
                    if !sendAll(fd, chunk) { break }
                }
            }
            return
        }

        sendSimple(fd, status: "404 Not Found", body: Data())
    }

    private func sendSimple(_ fd: Int32, status: String, body: Data) {
        let header = "HTTP/1.1 \(status)\r\nContent-Length: \(body.count)\r\nConnection: close\r\n\r\n"
        _ = sendAll(fd, Data(header.utf8))
        if !body.isEmpty { _ = sendAll(fd, body) }
    }

    @discardableResult
    private func sendAll(_ fd: Int32, _ data: Data) -> Bool {
        data.withUnsafeBytes { raw in
            guard let base = raw.baseAddress else { return true }
            var sent = 0
            while sent < data.count {
                let n = Darwin.send(fd, base.advanced(by: sent), data.count - sent, 0)
                if n <= 0 {
                    if n < 0 && errno == EINTR { continue }
                    return false
                }
                sent += n
            }
            return true
        }
    }

    /// Rewrites only the `<enclosure url="...">` attribute in our already-verified appcast XML
    /// to point to the loopback server while preserving every Sparkle signature & version field.
    static func rewriteAppcastEnclosureURL(
        _ data: Data,
        expectedVersion: String,
        localArchiveURL: String
    ) throws -> Data {
        let document = try XMLDocument(data: data, options: [])
        let items = try document.nodes(forXPath: "//channel/item")
        guard items.count == 1, let item = items.first as? XMLElement else {
            throw NSError(domain: "LocalSparkleFeedServer", code: 10,
                          userInfo: [NSLocalizedDescriptionKey: "本地 appcast 条目无效。"])
        }
        let shortVersion = item.elements(forName: "sparkle:shortVersionString").first?.stringValue
            ?? item.children?.first(where: { $0.localName == "shortVersionString" })?.stringValue
        guard shortVersion == expectedVersion else {
            throw NSError(domain: "LocalSparkleFeedServer", code: 11,
                          userInfo: [NSLocalizedDescriptionKey: "本地 appcast 版本与已确认版本不一致。"])
        }
        guard let enclosure = item.elements(forName: "enclosure").first,
              let urlAttr = enclosure.attribute(forName: "url") else {
            throw NSError(domain: "LocalSparkleFeedServer", code: 12,
                          userInfo: [NSLocalizedDescriptionKey: "本地 appcast 缺少更新包地址。"])
        }
        urlAttr.stringValue = localArchiveURL
        return document.xmlData(options: .nodePreserveAll)
    }
}
