import CopyToolCore
import SwiftUI
import AppKit

/// 在 SwiftUI/AppKit 创建窗口及读取框架翻译之前确定应用语言。
@main enum CopyToolLauncher {
    @MainActor static func main() {
        L10n.configureProcessLanguage()
        CopyToolApp.main()
    }
}

struct CopyToolApp: App {
    @StateObject private var appLanguage = AppLanguageStore.shared
    @NSApplicationDelegateAdaptor(AppDelegate.self) var delegate
    private let runtimeProfile: AppRuntimeProfile
    @StateObject private var model: AppModel
    @StateObject private var updater: AppUpdater
    @StateObject private var updates: UpdateCoordinator
    @StateObject private var navigation = AppNavigation()
    @StateObject private var settings = SettingsPageSession()
    init() {
        let profile = AppRuntimeProfile.current
        runtimeProfile = profile
        _model = StateObject(wrappedValue: AppModel(runtimeProfile: profile))
        _updater = StateObject(wrappedValue: AppUpdater(channel: profile.updateChannel))
        _updates = StateObject(wrappedValue: UpdateCoordinator(root: profile.isUpdateTest ? profile.dataRoot : nil,
            channel: profile.updateChannel, autoDownloadMacAssets: false))
    }
    var body: some Scene {
        Window(runtimeProfile.applicationName, id: "main") {
            RootView(model: model, updates: updates, navigation: navigation, settings: settings)
                .environment(\.locale, appLanguage.language.locale)
                .frame(minWidth: 820, minHeight: 560)
                .onAppear {
                    if model.allowsBusinessTransfers { delegate.connectTransferProgress(model) }
                    delegate.navigation = navigation
                    settings.connect(model: model)
                    navigation.prepareToLeaveSettings = { [weak pageSession = settings] in pageSession?.prepareToLeave() ?? true }
                    updates.businessIsBusy = { model.transferSnapshot.isActive || model.queued > 0 }
                    updates.ftpSettings = {
                        guard model.allowsBusinessTransfers, model.preferences.validationError == nil else { return nil }
                        return .init(host: model.preferences.host, port: model.preferences.port,
                            username: model.preferences.username, password: model.password, directory: model.preferences.directory)
                    }
                    updates.relayConfig = {
                        guard model.allowsBusinessTransfers, model.preferences.validationError == nil else { return nil }
                        return (model.preferences.transportMode, RelaySettings(endpoint: model.preferences.relayEndpoint,
                            token: model.relayToken, directory: model.preferences.directory))
                    }
                    updates.install = {
                        runtimeProfile.updatesEnabled && updater.install(
                            version: $0,
                            cachedDirectory: updates.candidateCacheDirectory,
                            presenter: updates.makeInstallationPresenter()
                        )
                    }
                    updates.writeLocalizedLog = { source, error in model.logLocalized(source, level: error ? .warning : .info) }
                    updater.isTransferActive = { model.transferSnapshot.isActive || model.queued > 0 || updates.isRelaying }
                    updater.prepareForRelaunch = { updates.isUpdateDialogPresented = false }
                    updater.setInstallationCommitting = { model.updateInstallationIsCommitting = $0 }
                    updater.cycleFinished = { updates.installationCycleFinished(error: $0) }
                    updater.report = { model.log($0, level: .warning) }
                    if runtimeProfile.updatesEnabled { updates.start() }
                    DispatchQueue.main.async { NativeMenuLocalizer.refresh() }
                }
        }.defaultSize(width: 1000, height: 720)
        .commands {
            AppNavigationCommands(navigation: navigation)
            UpdateCommands(updates: updates, enabled: runtimeProfile.updatesEnabled)
            CommandGroup(after: .pasteboard) {
                Button(L10n.text("添加文件…")) { model.chooseFiles() }.keyboardShortcut("o").disabled(!model.allowsBusinessTransfers)
                Button(L10n.text("恢复选中记录")) { if let item = model.selectedEntry { model.restore(item) } }.keyboardShortcut("r").disabled(!model.allowsBusinessTransfers)
            }
        }
        MenuBarExtra(isInserted: .constant(!runtimeProfile.isUpdateTest)) {
            MenuContents(model: model, navigation: navigation)
        } label: {
            if model.transferSnapshot.isActive {
                Label(model.transferMenuTitle, systemImage: "arrow.up.circle.fill")
            } else { Image(systemName: "bolt.fill").accessibilityLabel(L10n.text("闪传")) }
        }
    }
}
struct UpdateCommands: Commands {
    @ObservedObject private var appLanguage = AppLanguageStore.shared
    @ObservedObject var updates: UpdateCoordinator
    var enabled = true
    @Environment(\.openWindow) private var openWindow
    var body: some Commands {
        let _ = appLanguage.language
        CommandGroup(after: .appInfo) {
            Button(L10n.text("检查更新…")) {
                guard enabled else { return }
                openWindow(id: "main")
                NSApp.activate(ignoringOtherApps: true)
                updates.check()
            }.disabled(!enabled || !updates.canCheck)
        }
    }
}
@MainActor final class AppDelegate: NSObject, NSApplicationDelegate {
    private var transferPresenter: TransferProgressWindowController?
    private var shortcutFeedbackPresenter: ShortcutFeedbackWindowController?
    private weak var model: AppModel?
    weak var navigation: AppNavigation?
    func connectTransferProgress(_ model: AppModel) {
        guard transferPresenter == nil else { return }
        self.model = model
        let presenter = TransferProgressWindowController(model: model)
        transferPresenter = presenter
        model.previewTransferProgress = { [weak presenter] in presenter?.preview() }
        model.showTransferProgressCard = { [weak presenter] in presenter?.showCurrent() }
        shortcutFeedbackPresenter = ShortcutFeedbackWindowController(
            model: model,
            progressBottomInset: { [weak presenter] in presenter?.visibleCardHeightWithGap ?? 0 },
            openLogs: { [weak self] in
                self?.navigation?.select(.logs)
                self?.navigation?.showMainWindow?()
                NSApp.activate(ignoringOtherApps: true)
                NSApp.windows.first(where: { $0.canBecomeMain })?.makeKeyAndOrderFront(nil)
                NotificationCenter.default.post(name: FailureNotifications.openLogs, object: nil)
            }
        )
    }
    func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
        if model?.updateInstallationIsCommitting == true {
            model?.flushSettings?()
            return .terminateNow
        }
        guard navigation?.prepareToLeaveCurrentPage() ?? true else {
            navigation?.showMainWindow?()
            sender.windows.first(where: { $0.canBecomeMain })?.makeKeyAndOrderFront(nil)
            sender.activate(ignoringOtherApps: true)
            return .terminateCancel
        }
        return .terminateNow
    }
    func applicationWillTerminate(_ notification: Notification) {
        model?.flushSettings?()
        transferPresenter?.stop()
        shortcutFeedbackPresenter?.stop()
    }
    func applicationDidFinishLaunching(_ notification: Notification) {
        if !AppRuntimeProfile.current.isUpdateTest { FailureNotifications.shared.configure() }
        NSApp.setActivationPolicy(.regular)
        NSApp.activate(ignoringOtherApps: true)
    }
    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool { false }
    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows flag: Bool) -> Bool {
        if !flag { sender.windows.first(where: { $0.canBecomeMain })?.makeKeyAndOrderFront(nil) }; return true
    }
}
struct MenuContents: View {
    @ObservedObject private var appLanguage = AppLanguageStore.shared
    @ObservedObject var model: AppModel
    @ObservedObject var navigation: AppNavigation
    @Environment(\.openWindow) private var openWindow
    var body: some View {
        let _ = appLanguage.language
        Button(L10n.text("显示窗口")) { openWindow(id: "main"); NSApp.activate(ignoringOtherApps: true) }
        Button(L10n.text("配置中心")) {
            navigation.select(.settings)
            openWindow(id: "main")
            NSApp.activate(ignoringOtherApps: true)
        }
        Button(L10n.text("复制并发送前台内容")) { model.copyInFrontmostApplication() }
        Button(L10n.text("粘贴到前台应用")) { model.pasteInFrontmostApplication() }
        Divider()
        if model.transferSnapshot.isActive {
            Text(model.privacy ? L10n.text("文件传输") : model.transferSnapshot.title).lineLimit(1)
            Text(model.transferMenuTitle)
        }
        Button(L10n.text("显示传输进度")) { model.showTransferProgressCard?() }
            .disabled(!model.transferSnapshot.isActive && !model.transferSnapshot.isTerminal)
        Divider()
        Text(L10n.text("普通复制不记录、不上传"))
        Divider()
        Button(L10n.text("添加文件…")) { model.chooseFiles() }
        Button(L10n.text("取消所有传输")) { model.cancelAll() }.disabled(model.activeTransfer.isEmpty && model.queued == 0)
        Divider()
        Button(L10n.text("退出")) { NSApp.terminate(nil) }.keyboardShortcut("q")
    }
}
