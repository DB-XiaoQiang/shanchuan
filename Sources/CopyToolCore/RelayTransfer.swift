import Foundation
import Darwin

public enum TransportMode: String, Codable, CaseIterable, Equatable, Sendable {
    case direct
    case auto
    case relay

    public var displayName: String {
        switch self {
        case .direct: return L10n.text("直连 FTP（仅公司局域网）")
        case .auto: return L10n.text("自动（优先直连，2 秒不可达切中继）")
        case .relay: return L10n.text("仅通过 HTTPS 中继")
        }
    }
}

public enum TransferRoute: String, Equatable, Sendable {
    case direct
    case relay
}

public struct RelaySettings: Codable, Equatable, Sendable {
    public var endpoint: String
    public var token: String
    public var directory: String

    public init(endpoint: String = "", token: String = "", directory: String = "/") {
        self.endpoint = endpoint
        self.token = token
        self.directory = directory
    }
}

public enum RelayEndpointValidation {
    public static func normalize(_ endpoint: String) -> String {
        var value = endpoint.trimmingCharacters(in: .whitespacesAndNewlines)
        while value.hasSuffix("/") { value.removeLast() }
        return value
    }

    public static func isLoopbackHost(_ host: String) -> Bool {
        let lower = host.lowercased()
        return lower == "127.0.0.1" || lower == "::1" || lower == "localhost"
    }

    public static func validate(_ endpoint: String) -> String? {
        let trimmed = normalize(endpoint)
        guard !trimmed.isEmpty else {
            return L10n.text("请填写中继服务器地址（以 https:// 开头）。")
        }
        guard trimmed.utf8.count <= 512,
              !trimmed.unicodeScalars.contains(where: { CharacterSet.whitespacesAndNewlines.union(.controlCharacters).contains($0) }),
              !trimmed.contains("?"), !trimmed.contains("#"), !trimmed.contains("@"), !trimmed.contains("\\") else {
            return L10n.text("中继地址格式无效，请填写如 https://relay.example.com 的地址。")
        }

        let isHTTP: Bool
        let rest: Substring
        if trimmed.hasPrefix("https://") {
            isHTTP = false
            rest = trimmed.dropFirst("https://".count)
        } else if trimmed.hasPrefix("http://") {
            isHTTP = true
            rest = trimmed.dropFirst("http://".count)
        } else {
            return L10n.text("公网中继地址必须使用 https://（仅本机 127.0.0.1/localhost 测试允许 http://）。")
        }

        let authority = rest.split(separator: "/", maxSplits: 1, omittingEmptySubsequences: false).first.map(String.init) ?? ""
        guard !authority.isEmpty else {
            return L10n.text("中继地址格式无效，请填写如 https://relay.example.com 的地址。")
        }

        let hostPart: String
        if authority.hasPrefix("[") {
            guard let closeIdx = authority.firstIndex(of: "]") else {
                return L10n.text("中继地址格式无效，请填写如 https://relay.example.com 的地址。")
            }
            let v6 = String(authority[authority.index(after: authority.startIndex)..<closeIdx])
            let afterClose = String(authority[authority.index(after: closeIdx)...])
            guard !v6.isEmpty else {
                return L10n.text("中继地址格式无效，请填写如 https://relay.example.com 的地址。")
            }
            if afterClose.hasPrefix(":") {
                let portStr = String(afterClose.dropFirst())
                guard let port = Int(portStr), (1...65535).contains(port) else {
                    return L10n.text("中继地址格式无效，请填写如 https://relay.example.com 的地址。")
                }
            } else if !afterClose.isEmpty {
                return L10n.text("中继地址格式无效，请填写如 https://relay.example.com 的地址。")
            }
            hostPart = v6
        } else {
            if let colon = authority.lastIndex(of: ":") {
                let host = String(authority[..<colon])
                let portStr = String(authority[authority.index(after: colon)...])
                guard !host.isEmpty, !host.contains(":"), let port = Int(portStr), (1...65535).contains(port) else {
                    return L10n.text("中继地址格式无效，请填写如 https://relay.example.com 的地址。")
                }
                hostPart = host
            } else {
                guard !authority.contains(":") else {
                    return L10n.text("中继地址格式无效，请填写如 https://relay.example.com 的地址。")
                }
                hostPart = authority
            }
        }

        if isHTTP && !isLoopbackHost(hostPart) {
            return L10n.text("公网中继地址必须使用 https://（仅本机 127.0.0.1/localhost 测试允许 http://）。")
        }
        return nil
    }

    public static func validateToken(_ token: String) -> String? {
        guard !token.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            return L10n.text("请填写中继认证令牌。")
        }
        guard !token.unicodeScalars.contains(where: { CharacterSet.whitespacesAndNewlines.union(.controlCharacters).contains($0) }) else {
            return L10n.text("中继认证令牌不能包含空白或控制字符。")
        }
        return nil
    }

    static func percentEncodeQuery(_ value: String) -> String {
        let allowed = CharacterSet(charactersIn: "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789-._~")
        return value.addingPercentEncoding(withAllowedCharacters: allowed) ?? value
    }

    static func allowedCurlProto(for normalizedEndpoint: String) -> String {
        normalizedEndpoint.hasPrefix("https://") ? "=https" : "=http"
    }
}

public enum RelayConnectionProbe {
    /// Non-blocking TCP connect probe used by `TransportMode.auto` before choosing Direct vs Relay.
    public static func isDirectFTPReachable(host: String, port: Int, timeoutSeconds: Double = 2.0) -> Bool {
        let trimmed = host.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, (1...65535).contains(port) else { return false }

        var hints = addrinfo()
        hints.ai_family = AF_UNSPEC
        hints.ai_socktype = SOCK_STREAM
        var result: UnsafeMutablePointer<addrinfo>?
        guard getaddrinfo(trimmed, String(port), &hints, &result) == 0, let first = result else {
            return false
        }
        defer { freeaddrinfo(first) }

        let deadline = Date().addingTimeInterval(max(0.1, timeoutSeconds))
        var cursor: UnsafeMutablePointer<addrinfo>? = first
        while let current = cursor {
            let remaining = deadline.timeIntervalSinceNow
            if remaining <= 0 { break }
            let fd = socket(current.pointee.ai_family, current.pointee.ai_socktype, current.pointee.ai_protocol)
            if fd >= 0 {
                defer { close(fd) }
                let flags = fcntl(fd, F_GETFL, 0)
                if flags >= 0 { _ = fcntl(fd, F_SETFL, flags | O_NONBLOCK) }
                let rc = Darwin.connect(fd, current.pointee.ai_addr, current.pointee.ai_addrlen)
                if rc == 0 { return true }
                if errno == EINPROGRESS {
                    var pfd = pollfd(fd: fd, events: Int16(POLLOUT), revents: 0)
                    let ms = max(1, Int32(remaining * 1000))
                    if poll(&pfd, 1, ms) > 0 && (pfd.revents & Int16(POLLOUT)) != 0 {
                        var soError: Int32 = 0
                        var len = socklen_t(MemoryLayout<Int32>.size)
                        if getsockopt(fd, SOL_SOCKET, SO_ERROR, &soError, &len) == 0 && soError == 0 {
                            return true
                        }
                    }
                }
            }
            cursor = current.pointee.ai_next
        }
        return false
    }
}

/// Read-only end-to-end health check through the HTTPS relay (`GET /v1/health?dir=...`).
public final class RelayConnectionTest: @unchecked Sendable {
    private let lock = NSLock()
    private var process: Process?
    private var cancelled = false

    public init() {}

    public func cancel() {
        lock.lock()
        cancelled = true
        let current = process
        lock.unlock()
        if let current, current.isRunning { current.terminate() }
    }

    public func test(settings: RelaySettings) throws {
        lock.lock(); let wasCancelled = cancelled; lock.unlock()
        if wasCancelled { throw FTPConnectionTestError.cancelled }

        if let err = RelayEndpointValidation.validate(settings.endpoint) {
            throw FTPConnectionTestError.invalidSettings(err)
        }
        if let err = RelayEndpointValidation.validateToken(settings.token) {
            throw FTPConnectionTestError.invalidSettings(err)
        }
        let segments = settings.directory.split(separator: "/").map(String.init)
        guard settings.directory.hasPrefix("/"),
              !settings.directory.unicodeScalars.contains(where: { CharacterSet.controlCharacters.contains($0) }),
              !settings.directory.contains("\\"),
              !segments.contains("..") else {
            throw FTPConnectionTestError.invalidSettings(L10n.text("FTP 目录不能包含控制字符、反斜杠或上级目录路径。"))
        }

        let normalized = RelayEndpointValidation.normalize(settings.endpoint)
        let proto = RelayEndpointValidation.allowedCurlProto(for: normalized)
        let dirParam = RelayEndpointValidation.percentEncodeQuery(settings.directory)
        let url = "\(normalized)/v1/health?dir=\(dirParam)"
        let config = "url = \(FTPTransfer.quote(url))\nheader = \(FTPTransfer.quote("Authorization: Bearer " + settings.token))\n"

        let task = Process()
        task.executableURL = URL(fileURLWithPath: "/usr/bin/curl")
        task.arguments = [
            "--disable", "--config", "-", "--noproxy", "127.0.0.1,localhost,::1",
            "--proto", proto, "--max-redirs", "0",
            "--connect-timeout", "8", "--max-time", "15",
            "--silent", "--show-error",
            "--write-out", "\n__SHANCHUAN_HTTP_STATUS__:%{http_code}"
        ]
        let input = Pipe(), stdoutPipe = Pipe()
        task.standardInput = input
        task.standardOutput = stdoutPipe
        task.standardError = FileHandle.nullDevice

        lock.lock()
        guard !cancelled else { lock.unlock(); throw FTPConnectionTestError.cancelled }
        guard process == nil else { lock.unlock(); throw FTPConnectionTestError.alreadyRunning }
        process = task
        do { try task.run() }
        catch { process = nil; lock.unlock(); throw FTPConnectionTestError.relayUnavailable }
        lock.unlock()
        defer {
            try? input.fileHandleForWriting.close()
            lock.lock(); process = nil; lock.unlock()
        }

        do {
            try input.fileHandleForWriting.write(contentsOf: Data(config.utf8))
            try input.fileHandleForWriting.close()
        } catch {
            if task.isRunning { task.terminate() }
            task.waitUntilExit()
            lock.lock(); let stopped = cancelled; lock.unlock()
            if stopped { throw FTPConnectionTestError.cancelled }
            throw FTPConnectionTestError.relayUnavailable
        }

        let rawOutput = stdoutPipe.fileHandleForReading.readDataToEndOfFile()
        task.waitUntilExit()
        lock.lock(); let stopped = cancelled; lock.unlock()
        if stopped { throw FTPConnectionTestError.cancelled }

        if task.terminationStatus != 0 {
            switch task.terminationStatus {
            case 28: throw FTPConnectionTestError.relayTimedOut
            default: throw FTPConnectionTestError.relayUnavailable
            }
        }

        let (statusCode, errorCode) = Self.parseResponse(rawOutput)
        switch statusCode {
        case 200: return
        case 401: throw FTPConnectionTestError.relayUnauthorized
        case 403: throw FTPConnectionTestError.relayForbiddenDirectory
        case 502, 503, 504:
            switch errorCode {
            case "ftp_auth_failed": throw FTPConnectionTestError.relayUpstreamAuthFailed
            case "ftp_directory_unavailable": throw FTPConnectionTestError.relayUpstreamDirectoryUnavailable
            case "ftp_unavailable": throw FTPConnectionTestError.relayUpstreamUnavailable
            default: throw FTPConnectionTestError.relayHttpFailed(statusCode)
            }
        default:
            throw FTPConnectionTestError.relayHttpFailed(statusCode)
        }
    }

    static func parseResponse(_ data: Data) -> (Int, String?) {
        let text = String(decoding: data, as: UTF8.self)
        let marker = "\n__SHANCHUAN_HTTP_STATUS__:"
        guard let range = text.range(of: marker, options: .backwards) else {
            return (0, nil)
        }
        let bodyPart = String(text[..<range.lowerBound])
        let codePart = String(text[range.upperBound...]).trimmingCharacters(in: .whitespacesAndNewlines)
        let code = Int(codePart) ?? 0
        var errorCode: String?
        if let bodyData = bodyPart.data(using: .utf8),
           let obj = try? JSONSerialization.jsonObject(with: bodyData) as? [String: Any],
           let err = obj["error"] as? String {
            errorCode = err
        }
        return (code, errorCode)
    }
}

extension FTPTransfer {
    public func uploadViaRelay(file: URL, directory: String, remoteName: String, relay: RelaySettings, progress: @escaping @Sendable (Double) -> Void) throws {
        let values = try file.resourceValues(forKeys: [.isRegularFileKey, .isReadableKey])
        guard values.isRegularFile == true, values.isReadable == true else { throw FTPTransferError.invalidFile }
        if let err = RelayEndpointValidation.validate(relay.endpoint) {
            throw FTPTransferError.invalidSettings(err)
        }
        if let err = RelayEndpointValidation.validateToken(relay.token) {
            throw FTPTransferError.invalidSettings(err)
        }
        guard !remoteName.isEmpty, remoteName != ".", remoteName != "..", !remoteName.contains("/"), !remoteName.contains("\\"), !remoteName.contains("\0") else {
            throw FTPTransferError.invalidSettings(L10n.text("远端文件名必须是单个有效文件名。"))
        }
        let segments = directory.split(separator: "/").map(String.init)
        guard directory.hasPrefix("/"), !segments.contains(".."), !directory.contains("\0"), !directory.contains("\\") else {
            throw FTPTransferError.invalidSettings(L10n.text("远端目录不能包含上级目录路径。"))
        }
        let fileSize = (try? file.resourceValues(forKeys: [.fileSizeKey]).fileSize) ?? 0
        let initialStall: TimeInterval = fileSize < 50_000_000 ? 15.0 : 25.0
        let normalized = RelayEndpointValidation.normalize(relay.endpoint)
        let proto = RelayEndpointValidation.allowedCurlProto(for: normalized)
        let url = "\(normalized)/v1/upload?dir=\(RelayEndpointValidation.percentEncodeQuery(directory))&name=\(RelayEndpointValidation.percentEncodeQuery(remoteName))"
        let config = "url = \(Self.quote(url))\nheader = \(Self.quote("Authorization: Bearer " + relay.token))\nheader = \"Content-Type: application/octet-stream\"\n"
        progress(0)
        let arguments = [
            "--disable", "--config", "-", "--noproxy", "127.0.0.1,localhost,::1",
            "--proto", proto, "--max-redirs", "0",
            "--connect-timeout", "10", "--speed-time", "30", "--speed-limit", "1",
            "--show-error", "--progress-bar",
            "--write-out", "\n__SHANCHUAN_HTTP_STATUS__:%{http_code}",
            "--upload-file", file.path
        ]
        let transientCurlCodes: Set<Int32> = [7, 18, 28, 52, 55, 56]
        let maxAttempts = 2
        var lastError: Error?
        for attempt in 1...maxAttempts {
            try checkCancellation()
            let stdoutData: Data
            do {
                stdoutData = try runCapturingStdout(
                    executable: "/usr/bin/curl",
                    arguments: arguments,
                    stdin: Data(config.utf8),
                    progress: progress,
                    secrets: [relay.token],
                    initialStallTimeout: initialStall,
                    activeStallTimeout: 45.0
                )
            } catch let error as FTPTransferError {
                if case .failed(let status, _) = error,
                   transientCurlCodes.contains(status),
                   attempt < maxAttempts {
                    lastError = error
                    for _ in 0..<8 {
                        try checkCancellation()
                        Thread.sleep(forTimeInterval: 0.05)
                    }
                    continue
                }
                throw error
            }
            let (statusCode, errorCode) = RelayConnectionTest.parseResponse(stdoutData)
            if statusCode == 200 {
                progress(1)
                return
            }
            let reason: String
            let retryableUpstream = (statusCode == 502 || statusCode == 503 || statusCode == 504) && errorCode != "ftp_auth_failed" && errorCode != "ftp_directory_unavailable"
            switch statusCode {
            case 401: reason = L10n.text("中继认证失败（401），请检查中继令牌是否与 56 节点一致。")
            case 403: reason = L10n.text("中继节点拒绝写入该目录（403），请检查 56 节点的允许目录白名单。")
            case 502, 503, 504:
                switch errorCode {
                case "ftp_auth_failed": reason = L10n.text("56 中继节点登录公司 FTP 失败，请检查 56 节点配置的 FTP 账号密码。")
                case "ftp_directory_unavailable": reason = L10n.text("56 中继节点无法进入公司 FTP 目标目录，请检查目录是否存在及权限。")
                case "ftp_unavailable": reason = L10n.text("56 中继节点无法连接公司 FTP 服务器，请检查 56 到内网 FTP 的网络。")
                default: reason = L10n.format("中继服务器返回异常状态码（HTTP %@）。", String(statusCode))
                }
            default:
                reason = L10n.format("中继服务器返回异常状态码（HTTP %@）。", String(statusCode))
            }
            let err = FTPTransferError.failed(Int32(statusCode), reason)
            if retryableUpstream && attempt < maxAttempts {
                lastError = err
                for _ in 0..<8 {
                    try checkCancellation()
                    Thread.sleep(forTimeInterval: 0.05)
                }
                continue
            }
            throw err
        }
        if let lastError { throw lastError }
        progress(1)
    }
}
