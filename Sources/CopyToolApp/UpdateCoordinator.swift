import AppKit
import Combine
import CopyToolCore

/// Real `URLSessionDownloadDelegate` wrapper using `URLSession.downloadTask(with:)` because
/// `URLSession.download(for:delegate:)` only forwards `URLSessionTaskDelegate` and never
/// delivers `URLSessionDownloadDelegate.urlSession(_:downloadTask:didWriteData:...)`.
final class StreamingUpdateDownload: NSObject, URLSessionDownloadDelegate, @unchecked Sendable {
    private let maximum: Int64
    private let destination: URL
    private let allowLoopbackHTTP: Bool
    private let progress: (@Sendable (Int64) -> Void)?
    private let lock = NSLock()
    private var lastReport = -Double.infinity
    private var exceededLimit = false
    private var movedFile = false
    private var finalSize: Int64 = 0
    private var moveError: Error?
    private var continuation: CheckedContinuation<(URL, URLResponse), Error>?
    private weak var activeTask: URLSessionDownloadTask?
    private var cancelledBeforeStart = false

    private init(destination: URL, maximum: Int64, allowLoopbackHTTP: Bool, progress: (@Sendable (Int64) -> Void)?) {
        self.destination = destination
        self.maximum = maximum
        self.allowLoopbackHTTP = allowLoopbackHTTP
        self.progress = progress
    }

    static func download(
        request: URLRequest,
        configuration: URLSessionConfiguration,
        destination: URL,
        maximum: Int64,
        allowLoopbackHTTP: Bool = false,
        progress: (@Sendable (Int64) -> Void)? = nil
    ) async throws -> (URL, URLResponse) {
        let delegate = StreamingUpdateDownload(
            destination: destination,
            maximum: maximum,
            allowLoopbackHTTP: allowLoopbackHTTP,
            progress: progress
        )
        let session = URLSession(configuration: configuration, delegate: delegate, delegateQueue: nil)
        return try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { continuation in
                delegate.start(session: session, request: request, continuation: continuation)
            }
        } onCancel: {
            delegate.cancel()
        }
    }

    private func start(
        session: URLSession,
        request: URLRequest,
        continuation: CheckedContinuation<(URL, URLResponse), Error>
    ) {
        lock.lock()
        if cancelledBeforeStart || Task.isCancelled {
            lock.unlock()
            session.invalidateAndCancel()
            continuation.resume(throwing: CancellationError())
            return
        }
        let task = session.downloadTask(with: request)
        self.continuation = continuation
        self.activeTask = task
        lock.unlock()
        task.resume()
    }

    private func cancel() {
        lock.lock()
        cancelledBeforeStart = true
        let task = activeTask
        lock.unlock()
        task?.cancel()
    }

    private func isAllowedURL(_ url: URL?) -> Bool {
        guard let url else { return false }
        if url.scheme == "https" { return true }
        return allowLoopbackHTTP && url.scheme == "http" && url.host == "127.0.0.1"
    }

    func urlSession(
        _ session: URLSession,
        task: URLSessionTask,
        willPerformHTTPRedirection response: HTTPURLResponse,
        newRequest request: URLRequest,
        completionHandler: @escaping (URLRequest?) -> Void
    ) {
        completionHandler(isAllowedURL(request.url) ? request : nil)
    }

    func urlSession(
        _ session: URLSession,
        downloadTask: URLSessionDownloadTask,
        didWriteData bytesWritten: Int64,
        totalBytesWritten: Int64,
        totalBytesExpectedToWrite: Int64
    ) {
        if totalBytesWritten > maximum || (totalBytesExpectedToWrite > 0 && totalBytesExpectedToWrite > maximum) {
            lock.lock()
            exceededLimit = true
            lock.unlock()
            downloadTask.cancel()
            return
        }
        let now = ProcessInfo.processInfo.systemUptime
        var shouldReport = false
        lock.lock()
        if totalBytesWritten >= maximum || now - lastReport >= 0.05 {
            lastReport = now
            shouldReport = true
        }
        lock.unlock()
        if shouldReport {
            progress?(max(0, totalBytesWritten))
        }
    }

    func urlSession(
        _ session: URLSession,
        downloadTask: URLSessionDownloadTask,
        didFinishDownloadingTo location: URL
    ) {
        if let http = downloadTask.response as? HTTPURLResponse, http.statusCode != 200 {
            return
        }
        do {
            let size = (try FileManager.default.attributesOfItem(atPath: location.path)[.size] as? NSNumber)?.int64Value ?? Int64.max
            guard size <= maximum else {
                lock.lock()
                exceededLimit = true
                lock.unlock()
                return
            }
            if FileManager.default.fileExists(atPath: destination.path) {
                try FileManager.default.removeItem(at: destination)
            }
            try FileManager.default.moveItem(at: location, to: destination)
            lock.lock()
            movedFile = true
            finalSize = size
            lock.unlock()
        } catch {
            lock.lock()
            moveError = error
            lock.unlock()
        }
    }

    func urlSession(_ session: URLSession, task: URLSessionTask, didCompleteWithError error: Error?) {
        session.finishTasksAndInvalidate()
        lock.lock()
        let cont = continuation
        continuation = nil
        let didExceed = exceededLimit
        let didMove = movedFile
        let size = finalSize
        let fileMoveError = moveError
        lock.unlock()
        guard let cont else { return }

        if didExceed {
            try? FileManager.default.removeItem(at: destination)
            cont.resume(throwing: UpdateFailure.invalid(L10n.text("更新下载响应或大小无效。")))
            return
        }
        if let error {
            try? FileManager.default.removeItem(at: destination)
            cont.resume(throwing: error)
            return
        }
        guard let http = task.response as? HTTPURLResponse else {
            try? FileManager.default.removeItem(at: destination)
            cont.resume(throwing: UpdateFailure.invalid(L10n.text("更新下载响应或大小无效。")))
            return
        }
        if http.statusCode != 200 {
            try? FileManager.default.removeItem(at: destination)
            cont.resume(throwing: UpdateHTTPFailure.status(http.statusCode))
            return
        }
        if let fileMoveError {
            try? FileManager.default.removeItem(at: destination)
            cont.resume(throwing: fileMoveError)
            return
        }
        guard isAllowedURL(http.url), didMove, size <= maximum else {
            try? FileManager.default.removeItem(at: destination)
            cont.resume(throwing: UpdateFailure.invalid(L10n.text("更新下载响应或大小无效。")))
            return
        }
        progress?(max(0, size))
        cont.resume(returning: (destination, http))
    }
}

/// Bridges Sparkle's non-interactive installation progress right into `UpdateProgressSheet`
/// so clicking "更新并重启" never pops up a second separate progress window, while still
/// surfacing any Sparkle errors or interactive retry actions cleanly.
@MainActor final class SheetIntegratedUpdatePresenter: UpdateDialogPresenting {
    private weak var coordinator: UpdateCoordinator?
    private let fallback = LocalizedUpdateWindow()

    init(coordinator: UpdateCoordinator) {
        self.coordinator = coordinator
    }

    func show(
        _ presentation: UpdateDialogPresentation,
        activate: Bool,
        primary: (() -> Void)?,
        secondary: (() -> Void)?,
        close: @escaping () -> Void
    ) {
        if primary != nil || !presentation.details.isEmpty {
            coordinator?.updateEmbeddedInstallation(status: nil, progress: nil)
            fallback.show(presentation, activate: activate, primary: primary, secondary: secondary, close: close)
            return
        }
        fallback.close()
        coordinator?.updateEmbeddedInstallation(status: presentation.title, progress: presentation.progress)
    }

    func close() {
        coordinator?.updateEmbeddedInstallation(status: nil, progress: nil)
        fallback.close()
    }

    func focus() {
        fallback.focus()
    }
}

struct UpdatePersistentState: Codable {
    var schedule = UpdateCheckSchedule()
    var candidateVersion: String?
    var candidateIdentity: String?
    var discoveredVersion: String?
    var discoveredIdentity: String?
    var skippedVersion: String?
    var highestVersion: String?
    var relayed: [String] = []
    var relayRetryAfter: Date?
    var relayFailures = 0
    var lastCheckCompletedAt: Date?
}

struct DiscoveredUpdate: Equatable, Sendable {
    let version: String
    let identity: String
    let releaseNotes: String
    let totalBytes: Int64
}

enum UpdateHTTPFailure: LocalizedError {
    case status(Int)
    var errorDescription: String? {
        switch self {
        case .status(401): return L10n.text("更新服务要求访问权限（HTTP 401）。")
        case .status(403): return L10n.text("更新服务拒绝访问（HTTP 403），请稍后重试。")
        case .status(429): return L10n.text("更新检查过于频繁（HTTP 429），请稍后重试。")
        case .status(let code) where code >= 500: return L10n.format("更新服务暂时不可用（HTTP %@），请稍后重试。", String(describing: code))
        case .status(let code): return L10n.format("更新服务返回 HTTP %@。", String(describing: code))
        }
    }
}

private struct GitHubLatestRelease: Decodable {
    let tag_name: String
    let draft: Bool
    let prerelease: Bool
}

/// All automatic work is data-only; Sparkle is not started until the user asks to install.
@MainActor final class UpdateCoordinator: ObservableObject {
    static let repository = "https://github.com/DB-XiaoQiang/shanchuan"
    static let downloadPage = URL(string: repository + "/releases")!
    @Published private var statusSource = L10n.snapshot("等待检查更新")
    private(set) var status: String {
        get { statusSource.rendered }
        set { statusSource = .verbatim(newValue) }
    }
    @Published private var relayStatusSource = L10n.Snapshot.verbatim("")
    private(set) var relayStatus: String {
        get { relayStatusSource.rendered }
        set { relayStatusSource = .verbatim(newValue) }
    }
    @Published private(set) var candidateVersion: String?
    @Published private(set) var availableUpdate: DiscoveredUpdate?
    @Published private(set) var skippedVersion: String?
    @Published private(set) var releaseNotes = ""
    @Published private(set) var isChecking = false
    @Published private(set) var isDownloadingUpdate = false
    @Published private(set) var isBackgroundDownloading = false
    @Published var isUpdateDialogPresented = false
    @Published private(set) var downloadFailureMessage: String?
    @Published private(set) var hasCheckFailed = false
    @Published private(set) var downloadProgress: UpdateDownloadProgress?
    @Published private(set) var isRelaying = false
    @Published private(set) var waitingForInstallation = false
    @Published private(set) var installationStatusText: String?
    @Published private(set) var installationProgress: Double?
    @Published private(set) var lastCheckCompletedAt: Date?
    var currentVersion: String
    var ftpSettings: () -> FTPSettings? = { nil }
    var relayConfig: () -> (TransportMode, RelaySettings)? = { nil }
    var businessIsBusy: () -> Bool = { false }
    var install: ((String) -> Bool)?
    var installationMayBegin: (() -> Void)?
    var writeLog: ((String, Bool) -> Void)?
    var writeLocalizedLog: ((L10n.Snapshot, Bool) -> Void)?
    private func emitLog(_ source: L10n.Snapshot, _ error: Bool) {
        if let writeLocalizedLog { writeLocalizedLog(source, error) }
        else { writeLog?(source.rendered, error) }
    }
    private func failureMessage(_ error: Error) -> L10n.Snapshot {
        // 仅这些应用错误由本地化模板生成；系统/SDK 原文可能含用户内容，不猜测来源。
        if error is UpdateFailure || error is UpdateHTTPFailure { return L10n.capture(error.localizedDescription) }
        return .verbatim(error.localizedDescription)
    }
    private let root: URL
    private let publicKey: String?
    private let channel: UpdateChannel
    private var state: UpdatePersistentState
    private var release: VerifiedRelease?
    private var discoveredRelease: (verified: VerifiedRelease, manifestBytes: Data, signatureBytes: Data)?
    private var downloadTask: Task<Void, Never>?
    private var windowsRelayDownloadTask: Task<Void, Never>?
    private var isDownloadingWindowsForRelay = false
    private let autoDownloadMacAssets: Bool
    private var timer: Timer?
    private var wakeObserver: NSObjectProtocol?
    private var enabled = false
    private let session: URLSession
    private let dataLoader: (@Sendable (URL, Int64) async throws -> Data)?
    private let assetDownloader: (@Sendable (URL, Int64, @escaping @Sendable (Int64) -> Void) async throws -> URL)?
    private var progressID: UUID?
    private let testUpload: (@Sendable (URL, String, FTPSettings) async throws -> Void)?
    private let relayQueue = DispatchQueue(label: "local.copytool.update-relay", qos: .utility)
    private var relayTask: Task<Void, Never>?
    private var lastEndpoint = ""
    private var started = false

    init(root: URL? = nil, currentVersion: String? = nil, publicKey: String? = nil, session: URLSession? = nil,
         channel: UpdateChannel = .production,
         autoDownloadMacAssets: Bool = true,
         dataLoader: (@Sendable (URL, Int64) async throws -> Data)? = nil,
         assetDownloader: (@Sendable (URL, Int64, @escaping @Sendable (Int64) -> Void) async throws -> URL)? = nil,
         upload: (@Sendable (URL, String, FTPSettings) async throws -> Void)? = nil) {
        self.root = (root ?? FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
            .appendingPathComponent("CopyToolIndependent")).appendingPathComponent("Updates", isDirectory: true)
        self.currentVersion = currentVersion ?? Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? "0.0.0"
        self.channel = channel
        self.autoDownloadMacAssets = autoDownloadMacAssets
        self.publicKey = publicKey ?? Bundle.main.url(forResource: "update-public-key", withExtension: "pem").flatMap { try? String(contentsOf: $0, encoding: .utf8) }
        self.session = session ?? URLSession(configuration: .ephemeral)
        self.dataLoader = dataLoader; self.assetDownloader = assetDownloader; self.testUpload = upload
        state = (try? Data(contentsOf: self.root.appendingPathComponent("state.json")))
            .flatMap { try? JSONDecoder().decode(UpdatePersistentState.self, from: $0) } ?? UpdatePersistentState()
        lastCheckCompletedAt = state.lastCheckCompletedAt
        skippedVersion = state.skippedVersion
        candidateVersion = nil
        if self.publicKey == nil { statusSource = L10n.snapshot("此构建未配置更新验签公钥") }
        if channel.isTest { relayStatusSource = L10n.snapshot("独立测试通道：仅更新测试应用，不转发 FTP") }
        if let error = channel.configurationError { statusSource = L10n.capture(error) }
    }
    deinit {
        timer?.invalidate()
        if let wakeObserver { NSWorkspace.shared.notificationCenter.removeObserver(wakeObserver) }
        downloadTask?.cancel()
        windowsRelayDownloadTask?.cancel()
        relayTask?.cancel()
    }
    var displayedVersion: String { currentVersion == "0.0.0" ? L10n.text("开发构建") : currentVersion }
    var candidateCacheDirectory: URL? {
        guard let version = candidateVersion, let verified = release, verified.manifest.version == version else { return nil }
        return cacheDirectory(version: version, identity: verified.identity)
    }
    func makeInstallationPresenter() -> UpdateDialogPresenting {
        SheetIntegratedUpdatePresenter(coordinator: self)
    }
    func updateEmbeddedInstallation(status: String?, progress: Double?) {
        installationStatusText = status
        installationProgress = progress
    }
    var hasNewVersion: Bool { availableUpdate != nil || candidateVersion != nil }
    var activeNewVersion: String? { availableUpdate?.version ?? candidateVersion }
    var activeReleaseNotes: String {
        let notes = availableUpdate?.releaseNotes ?? releaseNotes
        return notes.trimmingCharacters(in: .whitespacesAndNewlines)
    }
    var isCurrentUpdateSkipped: Bool {
        guard let version = activeNewVersion else { return false }
        return skippedVersion == version
    }
    var shouldShowTopBanner: Bool {
        hasNewVersion && !isUpdateDialogPresented && !isCurrentUpdateSkipped
    }
    var canInstall: Bool { candidateVersion != nil && !isChecking && !isDownloadingUpdate && !waitingForInstallation }
    var checkButtonTitle: String { (isChecking || isDownloadingUpdate) ? L10n.text(downloadProgress == nil ? "检查中…" : "下载中…") : L10n.text("检查更新") }
    var canCheck: Bool { !isChecking && !isDownloadingUpdate && !waitingForInstallation && publicKey != nil && channel.configurationError == nil }
    var isBusy: Bool { isRelaying || isDownloadingUpdate || waitingForInstallation }

    func start() {
        guard !started else { return }; started = true
        guard publicKey != nil, channel.configurationError == nil else { return }
        enabled = true
        do { try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700]) }
        catch { statusSource = L10n.snapshotCompose("更新缓存不可用：%@", .snapshot(failureMessage(error))); return }
        // Remove only our abandoned scratch downloads; verified version caches remain separate.
        if let files = try? FileManager.default.contentsOfDirectory(at: root, includingPropertiesForKeys: nil) {
            for file in files where file.pathExtension == "download" && UUID(uuidString: file.deletingPathExtension().lastPathComponent) != nil {
                try? FileManager.default.removeItem(at: file)
            }
        }
        restoreCandidate()
        timer = Timer.scheduledTimer(withTimeInterval: 30, repeats: true) { [weak self] _ in
            Task { @MainActor in self?.tick() }
        }
        wakeObserver = NSWorkspace.shared.notificationCenter.addObserver(forName: NSWorkspace.didWakeNotification, object: nil, queue: .main) { [weak self] _ in
            Task { @MainActor in self?.tick() }
        }
        tick()
    }
    func check() { guard canCheck else { return }; Task { await checkNow() } }
    func checkNow() async { await performCheck(manual: true) }
    func tick(now: Date = Date()) {
        guard enabled, !waitingForInstallation else { return }
        if state.schedule.isDue(at: now) && !isChecking { Task { await performCheck() } }
        guard channel.allowsRelay else { return }
        let endpoint = ftpSettings().map(Self.endpointIdentity) ?? ""
        let changed = endpoint != lastEndpoint
        if changed { lastEndpoint = endpoint; state.relayRetryAfter = nil }
        if !isChecking && !isRelaying && (state.relayRetryAfter == nil || now >= state.relayRetryAfter!) { beginRelay() }
    }
    func retry() {
        state.relayRetryAfter = nil; state.relayFailures = 0
        check()
        if channel.allowsRelay && !isRelaying { beginRelay() }
    }
    private func save() throws {
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])
        let file = root.appendingPathComponent("state.json")
        try JSONEncoder().encode(state).write(to: file, options: .atomic)
        try FileManager.default.setAttributes([.posixPermissions: 0o600], ofItemAtPath: file.path)
    }
    func skipCurrentUpdate() {
        guard let version = activeNewVersion else { return }
        skippedVersion = version
        state.skippedVersion = version
        isUpdateDialogPresented = false
        isBackgroundDownloading = false
        try? save()
    }

    func openUpdateModal() {
        guard hasNewVersion else { return }
        isBackgroundDownloading = false
        isUpdateDialogPresented = true
    }

    func moveDownloadToBackground() {
        isUpdateDialogPresented = false
        if isDownloadingUpdate {
            isBackgroundDownloading = true
        }
    }

    func startUpdateDownload() {
        guard let targetVersion = activeNewVersion else { return }
        if skippedVersion == targetVersion {
            skippedVersion = nil
            state.skippedVersion = nil
            try? save()
        }
        downloadFailureMessage = nil
        isBackgroundDownloading = false
        isUpdateDialogPresented = true
        if canInstall && candidateVersion == targetVersion {
            return
        }
        if isDownloadingUpdate {
            return
        }
        downloadTask = Task { await performDownloadOfDiscoveredUpdate() }
    }

    func startUpdateDownloadAndWait() async {
        guard let targetVersion = activeNewVersion else { return }
        if skippedVersion == targetVersion {
            skippedVersion = nil
            state.skippedVersion = nil
            try? save()
        }
        downloadFailureMessage = nil
        isBackgroundDownloading = false
        isUpdateDialogPresented = true
        if canInstall && candidateVersion == targetVersion {
            return
        }
        await performDownloadOfDiscoveredUpdate()
    }

    private func restoreCandidate() {
        guard let publicKey else { return }
        if let version = state.candidateVersion, let identity = state.candidateIdentity {
            do {
                let directory = cacheDirectory(version: version, identity: identity)
                let manifestBytes = try Data(contentsOf: directory.appendingPathComponent("update-manifest.json"))
                let signatureBytes = try Data(contentsOf: directory.appendingPathComponent("update-manifest.sig"))
                let verified = try UpdateVerifier.verify(manifest: manifestBytes,
                    signature: signatureBytes, publicKeyPEM: publicKey,
                    expectedChannel: channel.expectedManifestChannel)
                try channel.validateManifestVersion(verified.manifest.version)
                guard verified.identity == identity, verified.manifest.version == version else { return }
                let target = try ReleaseVersion(version)
                guard target >= (try ReleaseVersion(currentVersion)) else { return }
                if let highest = state.highestVersion, target < (try ReleaseVersion(highest)) { return }
                for asset in selectedMacAssets(verified) { try UpdateVerifier.verify(file: directory.appendingPathComponent(asset.name), asset: asset) }
                if autoDownloadMacAssets {
                    for asset in selectedAssets(verified) { try UpdateVerifier.verify(file: directory.appendingPathComponent(asset.name), asset: asset) }
                    if channel.requiresWindowsAssets { try UpdateVerifier.verifyWindowsFeed(verified, directory: directory) }
                }
                release = verified
                discoveredRelease = (verified, manifestBytes, signatureBytes)
                showCandidate(verified)
                return
            } catch { statusSource = L10n.snapshot("上次更新缓存需要重新下载") }
        }
        if let version = state.discoveredVersion, let identity = state.discoveredIdentity {
            do {
                let directory = cacheDirectory(version: version, identity: identity)
                let manifestBytes = try Data(contentsOf: directory.appendingPathComponent("update-manifest.json"))
                let signatureBytes = try Data(contentsOf: directory.appendingPathComponent("update-manifest.sig"))
                let verified = try UpdateVerifier.verify(manifest: manifestBytes,
                    signature: signatureBytes, publicKeyPEM: publicKey,
                    expectedChannel: channel.expectedManifestChannel)
                try channel.validateManifestVersion(verified.manifest.version)
                guard verified.identity == identity, verified.manifest.version == version else { return }
                let target = try ReleaseVersion(version)
                guard target > (try ReleaseVersion(currentVersion)) else { return }
                if let highest = state.highestVersion, target < (try ReleaseVersion(highest)) { return }
                discoveredRelease = (verified, manifestBytes, signatureBytes)
                setAvailableUpdate(verified)
            } catch {}
        }
    }
    private func selectedAssets(_ release: VerifiedRelease) -> [ReleaseAsset] {
        release.manifest.assets.filter {
            (channel.requiresWindowsAssets && $0.platform == "windows" && $0.arch == "x64" && ["velopack-full", "velopack-feed", "rust-zip"].contains($0.kind)) ||
            ($0.platform == "macos" && $0.arch == "arm64" && ["sparkle-zip", "appcast"].contains($0.kind))
        }
    }
    private func selectedMacAssets(_ release: VerifiedRelease) -> [ReleaseAsset] {
        release.manifest.assets.filter {
            $0.platform == "macos" && $0.arch == "arm64" && ["sparkle-zip", "appcast"].contains($0.kind)
        }
    }
    private func selectedWindowsAssets(_ release: VerifiedRelease) -> [ReleaseAsset] {
        guard channel.requiresWindowsAssets else { return [] }
        return release.manifest.assets.filter {
            $0.platform == "windows" && $0.arch == "x64" && ["velopack-full", "velopack-feed", "rust-zip"].contains($0.kind)
        }
    }
    private func cacheDirectory(version: String, identity: String) -> URL {
        root.appendingPathComponent("cache", isDirectory: true).appendingPathComponent(version, isDirectory: true).appendingPathComponent(identity, isDirectory: true)
    }
    private func setAvailableUpdate(_ verified: VerifiedRelease) {
        if let current = try? ReleaseVersion(currentVersion), let latest = try? ReleaseVersion(verified.manifest.version), latest > current,
           verified.manifest.asset(platform: "macos", arch: "arm64", kind: "sparkle-zip") != nil,
           verified.manifest.asset(platform: "macos", arch: "arm64", kind: "appcast") != nil {
            let macTotal = selectedMacAssets(verified).reduce(Int64(0)) { $0 + $1.size }
            availableUpdate = DiscoveredUpdate(
                version: verified.manifest.version,
                identity: verified.identity,
                releaseNotes: verified.manifest.releaseNotes,
                totalBytes: macTotal
            )
            releaseNotes = verified.manifest.releaseNotes
            if candidateVersion != verified.manifest.version {
                statusSource = L10n.snapshotFormat("发现新版本 %@", String(describing: verified.manifest.version))
            }
        } else {
            availableUpdate = nil
        }
    }
    private func showCandidate(_ verified: VerifiedRelease) {
        if let current = try? ReleaseVersion(currentVersion), let latest = try? ReleaseVersion(verified.manifest.version), latest > current,
           verified.manifest.asset(platform: "macos", arch: "arm64", kind: "sparkle-zip") != nil,
           verified.manifest.asset(platform: "macos", arch: "arm64", kind: "appcast") != nil {
            let macTotal = selectedMacAssets(verified).reduce(Int64(0)) { $0 + $1.size }
            availableUpdate = DiscoveredUpdate(
                version: verified.manifest.version,
                identity: verified.identity,
                releaseNotes: verified.manifest.releaseNotes,
                totalBytes: macTotal
            )
            candidateVersion = verified.manifest.version; releaseNotes = verified.manifest.releaseNotes
            statusSource = L10n.snapshotFormat("新版本 %@ 已下载，可安装", String(describing: verified.manifest.version))
        } else { availableUpdate = nil; candidateVersion = nil; statusSource = L10n.snapshot("当前已是最新版本") }
    }
    private func performCheck(manual: Bool = false) async {
        guard !isChecking, !waitingForInstallation, let publicKey, channel.configurationError == nil else { return }
        isChecking = true; hasCheckFailed = false; statusSource = L10n.snapshot("正在检查更新…")
        if manual { emitLog(channel.isTest ? L10n.snapshot("开始手动检查独立测试更新") : L10n.snapshot("开始手动检查正式更新"), false) }
        var failed = false
        defer {
            progressID = nil; downloadProgress = nil
            let completedAt = Date()
            lastCheckCompletedAt = completedAt
            state.lastCheckCompletedAt = completedAt
            try? save()
            isChecking = false
            if manual { emitLog(L10n.snapshot("手动检查完成：").appending(statusSource), failed) }
        }
        do {
            try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])
            let metadataBytes: Data
            do {
                metadataBytes = try await fetch(channel.metadataURL, maximum: 2 * 1024 * 1024)
            } catch UpdateHTTPFailure.status(404) {
                state.schedule.succeeded(at: Date()); try save()
                if let release { showCandidate(release) } else { statusSource = L10n.capture(channel.noReleaseStatus) }
                return
            }
            let metadata = try JSONDecoder().decode(GitHubLatestRelease.self, from: metadataBytes)
            let version = try channel.version(fromTag: metadata.tag_name, draft: metadata.draft, prerelease: metadata.prerelease)
            let latest = try ReleaseVersion(version)
            if let highest = state.highestVersion, latest < (try ReleaseVersion(highest)) { throw UpdateFailure.invalid(L10n.text("拒绝回放旧版本更新。")) }
            guard latest >= (try ReleaseVersion(currentVersion)) else { throw UpdateFailure.invalid(L10n.text("拒绝低于当前安装版本的发行包。")) }
            let base = channel.assetBase(version: version)
            let bytes = try await fetch(base.appendingPathComponent("update-manifest.json"), maximum: Int64(UpdateVerifier.maximumManifestBytes))
            let signature = try await fetch(base.appendingPathComponent("update-manifest.sig"), maximum: 256)
            let verified = try UpdateVerifier.verify(manifest: bytes, signature: signature, publicKeyPEM: publicKey,
                expectedChannel: channel.expectedManifestChannel)
            guard verified.manifest.version == version else { throw UpdateFailure.invalid(L10n.text("GitHub 标签与签名清单版本不一致。")) }
            try channel.validateManifestVersion(verified.manifest.version)
            guard (!channel.requiresWindowsAssets ||
                    (verified.manifest.asset(platform: "windows", arch: "x64", kind: "velopack-full") != nil &&
                     verified.manifest.asset(platform: "windows", arch: "x64", kind: "velopack-feed") != nil)),
                  verified.manifest.asset(platform: "macos", arch: "arm64", kind: "sparkle-zip") != nil,
                  verified.manifest.asset(platform: "macos", arch: "arm64", kind: "appcast") != nil else {
                throw UpdateFailure.invalid(L10n.text("正式发行版缺少平台更新附件。"))
            }
            let directory = cacheDirectory(version: version, identity: verified.identity)
            try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])
            try bytes.write(to: directory.appendingPathComponent("update-manifest.json"), options: .atomic)
            try signature.write(to: directory.appendingPathComponent("update-manifest.sig"), options: .atomic)
            discoveredRelease = (verified, bytes, signature)
            state.discoveredVersion = version
            state.discoveredIdentity = verified.identity

            let macAlreadyCached: Bool = {
                for asset in selectedMacAssets(verified) {
                    if (try? UpdateVerifier.verify(file: directory.appendingPathComponent(asset.name), asset: asset)) == nil {
                        return false
                    }
                }
                return true
            }()

            let current = try ReleaseVersion(currentVersion)
            if !autoDownloadMacAssets && latest == current {
                availableUpdate = nil
                candidateVersion = nil
                statusSource = L10n.snapshot("当前已是最新版本")
                state.schedule.succeeded(at: Date()); try save()
                if channel.allowsRelay {
                    scheduleWindowsRelayDownload(verified: verified, base: base, directory: directory)
                }
                return
            }

            if !autoDownloadMacAssets && latest > current && !macAlreadyCached {
                // Two-stage GUI flow: announce the verified new version immediately (green dot + top banner)
                // and download the macOS archive only after the user clicks "更新".
                setAvailableUpdate(verified)
                if manual && state.skippedVersion == version {
                    skippedVersion = nil
                    state.skippedVersion = nil
                }
                state.schedule.succeeded(at: Date()); try save()
                if !manual { emitLog(L10n.snapshotFormat("发现新版本 %@", String(describing: version)), false) }
                if channel.allowsRelay {
                    scheduleWindowsRelayDownload(verified: verified, base: base, directory: directory)
                }
                return
            }

            let assets = selectedAssets(verified)
            try await downloadAndVerifyAssets(assets, verified: verified, base: base, directory: directory, reportProgress: true)
            if channel.requiresWindowsAssets {
                try await Task.detached(priority: .utility) { try UpdateVerifier.verifyWindowsFeed(verified, directory: directory) }.value
            }
            if manual && state.skippedVersion == version {
                skippedVersion = nil
                state.skippedVersion = nil
            }
            release = verified; state.candidateVersion = version; state.candidateIdentity = verified.identity; state.highestVersion = version
            state.schedule.succeeded(at: Date()); try save()
            showCandidate(verified)
            if !manual { emitLog(L10n.snapshotFormat("已验证发行版 %@，更新已缓存", String(describing: version)), false) }
            beginRelay()
        } catch {
            failed = true; hasCheckFailed = true
            statusSource = L10n.snapshotCompose("检查或下载更新失败：%@", .snapshot(failureMessage(error)))
            state.schedule.failed(at: Date()); try? save()
            if !manual { emitLog(statusSource, true) }
        }
    }

    private func downloadAndVerifyAssets(
        _ assets: [ReleaseAsset],
        verified: VerifiedRelease,
        base: URL,
        directory: URL,
        reportProgress: Bool
    ) async throws {
        let version = verified.manifest.version
        let totalBytes = assets.reduce(Int64(0)) { $0 + $1.size }
        var completedBytes: Int64 = 0
        for asset in assets {
            let destination = directory.appendingPathComponent(asset.name)
            if reportProgress {
                statusSource = L10n.snapshotFormat("正在校验更新：%@", asset.name)
                downloadProgress = UpdateDownloadProgress(version: version, assetName: asset.name,
                    downloadedBytes: completedBytes, totalBytes: totalBytes, isVerifying: true)
            }
            if (try? await Self.verifyAsset(destination, asset: asset)) != nil {
                completedBytes += asset.size
                if reportProgress {
                    downloadProgress = UpdateDownloadProgress(version: version, assetName: asset.name,
                        downloadedBytes: completedBytes, totalBytes: totalBytes, isVerifying: true)
                }
                continue
            }
            if reportProgress {
                statusSource = L10n.snapshotFormat("正在下载更新：%@", String(describing: asset.name))
                downloadProgress = UpdateDownloadProgress(version: version, assetName: asset.name,
                    downloadedBytes: completedBytes, totalBytes: totalBytes, isVerifying: false)
            }
            let id = UUID(), finished = completedBytes
            if reportProgress { progressID = id }
            let temporary = try await download(base.appendingPathComponent(asset.name), maximum: asset.size,
                progress: { [weak self] received in
                    guard reportProgress else { return }
                    Task { @MainActor in
                        guard let self, self.progressID == id else { return }
                        let count = max(self.downloadProgress?.downloadedBytes ?? finished,
                                        finished + min(asset.size, max(0, received)))
                        self.downloadProgress = UpdateDownloadProgress(version: version, assetName: asset.name,
                            downloadedBytes: count, totalBytes: totalBytes, isVerifying: false)
                    }
                })
            if reportProgress { progressID = nil }
            defer { try? FileManager.default.removeItem(at: temporary) }
            if reportProgress {
                statusSource = L10n.snapshotFormat("正在校验更新：%@", asset.name)
                downloadProgress = UpdateDownloadProgress(version: version, assetName: asset.name,
                    downloadedBytes: completedBytes + asset.size, totalBytes: totalBytes, isVerifying: true)
            }
            try await Self.verifyAsset(temporary, asset: asset)
            if FileManager.default.fileExists(atPath: destination.path) { try FileManager.default.removeItem(at: destination) }
            try FileManager.default.moveItem(at: temporary, to: destination)
            completedBytes += asset.size
        }
    }

    private func hasAllWindowsAssets(for verified: VerifiedRelease, in directory: URL) -> Bool {
        let winAssets = selectedWindowsAssets(verified)
        return winAssets.allSatisfy { FileManager.default.isReadableFile(atPath: directory.appendingPathComponent($0.name).path) }
    }

    private func scheduleWindowsRelayDownload(verified: VerifiedRelease, base: URL, directory: URL) {
        guard channel.allowsRelay, !isDownloadingWindowsForRelay, !waitingForInstallation else { return }
        let winAssets = selectedWindowsAssets(verified)
        guard !winAssets.isEmpty else { return }
        isDownloadingWindowsForRelay = true
        windowsRelayDownloadTask = Task {
            defer {
                isDownloadingWindowsForRelay = false
                windowsRelayDownloadTask = nil
            }
            do {
                try await downloadAndVerifyAssets(winAssets, verified: verified, base: base, directory: directory, reportProgress: false)
                try await Task.detached(priority: .utility) { try UpdateVerifier.verifyWindowsFeed(verified, directory: directory) }.value
                if release == nil { release = verified }
                beginRelay()
            } catch {}
        }
    }

    private func performDownloadOfDiscoveredUpdate() async {
        guard !isDownloadingUpdate, !waitingForInstallation, let discovered = discoveredRelease else { return }
        let verified = discovered.verified
        let version = verified.manifest.version
        isDownloadingUpdate = true
        downloadFailureMessage = nil
        defer {
            progressID = nil
            downloadProgress = nil
            isDownloadingUpdate = false
            downloadTask = nil
        }
        do {
            let directory = cacheDirectory(version: version, identity: verified.identity)
            try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])
            let base = channel.assetBase(version: version)
            let macAssets = selectedMacAssets(verified)
            try await downloadAndVerifyAssets(macAssets, verified: verified, base: base, directory: directory, reportProgress: true)
            try discovered.manifestBytes.write(to: directory.appendingPathComponent("update-manifest.json"), options: .atomic)
            try discovered.signatureBytes.write(to: directory.appendingPathComponent("update-manifest.sig"), options: .atomic)
            release = verified
            state.candidateVersion = version
            state.candidateIdentity = verified.identity
            state.highestVersion = version
            try save()
            showCandidate(verified)
            isBackgroundDownloading = false
            emitLog(L10n.snapshotFormat("已验证发行版 %@，更新已缓存", String(describing: version)), false)
            if channel.allowsRelay {
                if hasAllWindowsAssets(for: verified, in: directory) {
                    beginRelay()
                } else {
                    scheduleWindowsRelayDownload(verified: verified, base: base, directory: directory)
                }
            }
        } catch {
            let msg = failureMessage(error).rendered
            downloadFailureMessage = msg
            statusSource = L10n.snapshotCompose("检查或下载更新失败：%@", .snapshot(failureMessage(error)))
            emitLog(statusSource, true)
        }
    }
    private nonisolated static func verifyAsset(_ file: URL, asset: ReleaseAsset) async throws {
        try await Task.detached(priority: .utility) { try UpdateVerifier.verify(file: file, asset: asset) }.value
    }
    private func fetch(_ url: URL, maximum: Int64) async throws -> Data {
        let file = try await download(url, maximum: maximum); defer { try? FileManager.default.removeItem(at: file) }
        return try Data(contentsOf: file)
    }
    private func download(_ url: URL, maximum: Int64, progress: (@Sendable (Int64) -> Void)? = nil) async throws -> URL {
        if let progress, let assetDownloader { return try await assetDownloader(url, maximum, progress) }
        if let dataLoader {
            let bytes = try await dataLoader(url, maximum)
            guard bytes.count <= maximum else { throw UpdateFailure.invalid(L10n.text("更新响应超过大小上限。")) }
            let temporary = root.appendingPathComponent(UUID().uuidString + ".download")
            try bytes.write(to: temporary, options: .atomic)
            progress?(Int64(bytes.count))
            return temporary
        }
        var request = URLRequest(url: url, cachePolicy: .reloadIgnoringLocalCacheData, timeoutInterval: 120)
        request.setValue("Shanchuan-Updater", forHTTPHeaderField: "User-Agent")
        let temporary = root.appendingPathComponent(UUID().uuidString + ".download")
        let (file, _) = try await StreamingUpdateDownload.download(
            request: request,
            configuration: session.configuration,
            destination: temporary,
            maximum: maximum,
            progress: progress
        )
        return file
    }
    private static func endpointIdentity(_ settings: FTPSettings) -> String {
        UpdateVerifier.sha256(Data("\(settings.host.lowercased()):\(settings.port)/\(settings.username)/\(settings.directory)".utf8))
    }
    private func beginRelay() {
        guard channel.allowsRelay else { return }
        guard !isRelaying, !waitingForInstallation, !isDownloadingWindowsForRelay, let verified = release else { return }
        let directory = cacheDirectory(version: verified.manifest.version, identity: verified.identity)
        if channel.requiresWindowsAssets && !hasAllWindowsAssets(for: verified, in: directory) {
            scheduleWindowsRelayDownload(verified: verified, base: channel.assetBase(version: verified.manifest.version), directory: directory)
            return
        }
        let relayChoice = relayConfig()
        let settings = ftpSettings()
        let hasDirect = settings.map { !$0.host.isEmpty } ?? false
        let hasRelay: Bool = {
            guard let (mode, relay) = relayChoice, mode != .direct else { return false }
            return RelayEndpointValidation.validate(relay.endpoint) == nil
                && RelayEndpointValidation.validateToken(relay.token) == nil
        }()
        guard hasDirect || hasRelay, let baseSettings = settings else {
            relayStatusSource = L10n.snapshot("等待配置 FTP 后转发更新"); return
        }
        let identitySeed: String
        if let (mode, relay) = relayChoice, mode == .relay {
            identitySeed = UpdateVerifier.sha256(Data("relay:\(RelayEndpointValidation.normalize(relay.endpoint))|\(baseSettings.directory)".utf8))
        } else {
            identitySeed = Self.endpointIdentity(baseSettings)
        }
        let identity = identitySeed + ":" + verified.manifest.version + ":" + verified.identity
        guard !state.relayed.contains(identity) else { relayStatusSource = L10n.snapshot("Windows 更新已投递（不代表内网已安装）"); return }
        isRelaying = true; relayStatusSource = L10n.snapshot("等待空闲后转发 Windows 更新")
        relayTask = Task {
            defer { isRelaying = false; relayTask = nil }
            do {
                while businessIsBusy() { try await Task.sleep(nanoseconds: 500_000_000) }
                let directory = cacheDirectory(version: verified.manifest.version, identity: verified.identity)
                try await Task.detached(priority: .utility) { try UpdateVerifier.verifyWindowsFeed(verified, directory: directory) }.value
                let baseDir = baseSettings.directory.trimmingCharacters(in: CharacterSet(charactersIn: "/"))
                let rootPrefix = "/" + baseDir + (baseDir.isEmpty ? "" : "/")

                // Build relay targets: legacy Velopack (win-x64) + optional Rust native (win-rust-x64).
                var targets: [(subpath: String, names: [String])] = []
                let velopackAssets = verified.manifest.assets.filter { $0.platform == "windows" && $0.arch == "x64" && ["velopack-full", "velopack-feed"].contains($0.kind) }
                if !velopackAssets.isEmpty {
                    let batch = UUID().uuidString.replacingOccurrences(of: "-", with: "").lowercased()
                    targets.append((rootPrefix + "shanchuan_updates/stable/win-x64/\(verified.manifest.version)/\(batch)",
                                    velopackAssets.map(\.name) + ["update-manifest.json", "update-manifest.sig"]))
                }
                if let rustAsset = verified.manifest.asset(platform: "windows", arch: "x64", kind: "rust-zip") {
                    try await Self.verifyAsset(directory.appendingPathComponent(rustAsset.name), asset: rustAsset)
                    let batch = UUID().uuidString.replacingOccurrences(of: "-", with: "").lowercased()
                    targets.append((rootPrefix + "shanchuan_updates/stable/win-rust-x64/\(verified.manifest.version)/\(batch)",
                                    [rustAsset.name, "update-manifest.json", "update-manifest.sig"]))
                }

                let useRelay: Bool = {
                    guard testUpload == nil, let (mode, _) = relayChoice else { return false }
                    switch mode {
                    case .direct: return false
                    case .relay: return hasRelay
                    case .auto:
                        guard hasRelay else { return false }
                        return !RelayConnectionProbe.isDirectFTPReachable(host: baseSettings.host, port: baseSettings.port, timeoutSeconds: 2.0)
                    }
                }()

                for target in targets {
                    var destination = baseSettings
                    destination.directory = target.subpath
                    for name in target.names {
                        try Task.checkCancellation()
                        while businessIsBusy() { try await Task.sleep(nanoseconds: 500_000_000) }
                        relayStatusSource = L10n.snapshotFormat("正在转发 Windows 更新：%@", String(describing: name))
                        let file = directory.appendingPathComponent(name)
                        let frozenDestination = destination
                        if let testUpload { try await testUpload(file, name, frozenDestination); continue }
                        let frozenRelay = relayChoice?.1
                        try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<Void, Error>) in
                            relayQueue.async {
                                UpdateTransferGate.shared.beginUpdate(); defer { UpdateTransferGate.shared.end() }
                                do {
                                    if useRelay, let relay = frozenRelay {
                                        try FTPTransfer().uploadViaRelay(file: file, directory: frozenDestination.directory, remoteName: name, relay: relay, progress: { _ in })
                                    } else {
                                        try FTPTransfer().upload(file: file, remoteName: name, settings: frozenDestination, progress: { _ in })
                                    }
                                    continuation.resume()
                                } catch { continuation.resume(throwing: error) }
                            }
                        }
                    }
                }
                state.relayed.append(identity); state.relayed = Array(state.relayed.suffix(128)); state.relayRetryAfter = nil; state.relayFailures = 0
                try save(); relayStatusSource = L10n.snapshot("Windows 更新已投递（不代表内网已安装）")
                emitLog(L10n.snapshotFormat("Windows %@ 更新包已投递", String(describing: verified.manifest.version)), false)
            } catch {
                let minutes = [1, 5, 15, 60][min(state.relayFailures, 3)]
                state.relayFailures += 1; state.relayRetryAfter = Date().addingTimeInterval(Double(minutes * 60)); try? save()
                relayStatusSource = L10n.snapshotCompose("更新转发失败，将重试：%@", .snapshot(failureMessage(error))); emitLog(relayStatusSource, true)
            }
        }
    }
    func installationCycleFinished(error: String? = nil) {
        waitingForInstallation = false
        installationStatusText = nil
        installationProgress = nil
        if let error {
            downloadFailureMessage = error
            statusSource = L10n.snapshotCompose("更新安装已停止：%@", .literal(error))
        } else if let release {
            showCandidate(release)
        }
    }
    func requestInstall() {
        // The explicit “Update and restart” click is approval for this exact
        // verified version and identity, never for a later discovered release.
        guard canInstall, let version = candidateVersion, let verified = release,
              verified.manifest.version == version else { return }
        windowsRelayDownloadTask?.cancel()
        waitingForInstallation = true
        downloadFailureMessage = nil
        installationStatusText = nil
        installationProgress = nil
        statusSource = L10n.snapshot("已确认，等待当前传输完成后更新并重启…")
        Task {
            while businessIsBusy() || isRelaying || isChecking { try? await Task.sleep(nanoseconds: 500_000_000) }
            do {
                let directory = cacheDirectory(version: version, identity: verified.identity)
                for asset in selectedMacAssets(verified) { try await Self.verifyAsset(directory.appendingPathComponent(asset.name), asset: asset) }
                // Transfers may have started while checksums ran off the UI thread.
                while businessIsBusy() || isRelaying || isChecking { try await Task.sleep(nanoseconds: 500_000_000) }
                installationMayBegin?()
                if install?(version) != true {
                    waitingForInstallation = false
                    installationStatusText = nil
                    installationProgress = nil
                }
            } catch {
                downloadFailureMessage = failureMessage(error).rendered
                statusSource = L10n.snapshotCompose("安装前验证失败：%@", .snapshot(failureMessage(error)))
                waitingForInstallation = false
                installationStatusText = nil
                installationProgress = nil
            }
        }
    }
}
