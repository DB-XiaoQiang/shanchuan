import SwiftUI
import ServiceManagement
import CopyToolCore

struct SettingsView: View {
    @ObservedObject private var appLanguage = AppLanguageStore.shared
    @ObservedObject var model: AppModel
    @ObservedObject private var autosave: SettingsAutosaveStore
    @ObservedObject private var connectionTest: FTPConnectionTestStore
    @ObservedObject private var failureNotifications = FailureNotifications.shared
    @State private var migrationError = L10n.Snapshot.verbatim("")
    @State private var autostart = SMAppService.mainApp.status == .enabled
    @State private var autostartError = ""
    @ObservedObject private var windowAccess: SettingsWindowAccess
    let session: SettingsPageSession
    let updates: UpdateCoordinator?
    let updatesEnabled: Bool

    init(model: AppModel, session: SettingsPageSession, updates: UpdateCoordinator? = nil, updatesEnabled: Bool = true) {
        self.model = model
        self.session = session
        self.updates = updates
        self.updatesEnabled = updatesEnabled
        autosave = session.autosave
        connectionTest = session.connectionTest
        windowAccess = session.windowAccess
    }
    var body: some View {
        VStack(alignment: .leading, spacing: 16) {
            Text(L10n.text("修改后自动保存；配置未保存时会留在此页面，修正后再切换。"))
                .font(.caption).foregroundStyle(.secondary)
            Form {
                Section(L10n.text("语言")) {
                    Picker(L10n.text("界面语言"), selection: Binding(
                        get: { appLanguage.language },
                        set: { appLanguage.select($0) })) {
                        ForEach(AppLanguage.allCases, id: \.self) { language in
                            Text(language.displayName).tag(language)
                        }
                    }.accessibilityIdentifier("app-language-picker")
                    Text(L10n.text("默认简体中文。选择后立即生效，并自动保存。"))
                        .font(.caption).foregroundStyle(.secondary)
                }
                Section(L10n.text("FTP 投递")) {
                    HStack {
                        TextField(L10n.text("服务器主机名 / IP"), text: $autosave.draft.host)
                        Button { connectionTest.test(input: connectionInput) } label: {
                            HStack(spacing: 5) {
                                if connectionTest.isTesting {
                                    ProgressView().controlSize(.small).frame(width: 14, height: 14)
                                }
                                Text(connectionTest.isTesting ? L10n.text("测试中…") : L10n.text("测试连接"))
                            }
                        }
                        .disabled(!model.allowsBusinessTransfers || connectionTest.isTesting)
                    }
                    TextField(L10n.text("端口"), text: $autosave.portText)
                    TextField(L10n.text("目标目录"), text: $autosave.draft.directory)
                    TextField(L10n.text("用户名"), text: $autosave.draft.username)
                    SecureField(L10n.text("密码"), text: $autosave.secret)
                    VStack(alignment: .leading, spacing: 5) {
                        if connectionTest.state != .idle {
                            HStack(alignment: .top, spacing: 6) {
                                Image(systemName: connectionResultIcon)
                                Text(connectionTest.localizedText).fixedSize(horizontal: false, vertical: true)
                                if connectionTest.isTesting {
                                    Spacer()
                                    Button(L10n.text("取消")) { connectionTest.cancel() }
                                }
                            }
                            .foregroundStyle(connectionResultColor)
                        }
                        Text(L10n.text("验证当前通道的登录和目标目录（直连或中继），不上传文件或检查写入权限。"))
                            .foregroundStyle(.secondary)
                    }
                    .font(.caption)
                    TextField(L10n.text("控制文件名"), text: $autosave.draft.textRemoteName)
                    Toggle(L10n.text("按原协议路由加密标记文件"), isOn: $autosave.draft.autoDecrypt)
                    TextField(L10n.text("解密目录前缀"), text: $autosave.draft.decryptPrefix)
                }.disabled(!model.allowsBusinessTransfers)
                Section(L10n.text("中继传输（回家 / 跨网段）")) {
                    Picker(L10n.text("发送通道"), selection: $autosave.draft.transportMode) {
                        ForEach(TransportMode.allCases, id: \.self) { mode in
                            Text(mode.displayName).tag(mode)
                        }
                    }
                    TextField(L10n.text("中继地址（HTTPS）"), text: $autosave.draft.relayEndpoint, prompt: Text("https://relay.example.com"))
                    SecureField(L10n.text("中继令牌"), text: $autosave.relayToken)
                    Text(L10n.text("中继模式全程流式转发，不在阿里云 109 或 56 落盘；FTP 账号密码保存在公司 56 节点，不经公网传输。"))
                        .font(.caption).foregroundStyle(.secondary)
                }.disabled(!model.allowsBusinessTransfers)
                Section(L10n.text("目录排除规则")) {
                    DirectoryExclusionSettingsView(rules: $autosave.draft.directoryExclusionRules,
                        saveStatus: autosave.status, saveStatusText: { autosave.localizedStatusText },
                        onEditingFinished: { autosave.flush() })
                }
                Section(L10n.text("本地行为")) {
                    Stepper(L10n.format("历史保留：%@ 天", String(describing: autosave.draft.ttlDays)), value: $autosave.draft.ttlDays, in: 1...3650)
                    Toggle(L10n.text("开启历史记录"), isOn: $autosave.draft.historyEnabled)
                    Toggle(L10n.text("重发时恢复到本地剪贴板"), isOn: $autosave.draft.restoreOnResend)
                    Toggle(L10n.text("登录后自动启动"), isOn: $autostart).onChange(of: autostart) { enabled in
                        guard model.allowsBusinessTransfers else { return }
                        do { if enabled { try SMAppService.mainApp.register() } else { try SMAppService.mainApp.unregister() }; autostartError = "" }
                        catch { autostartError = error.localizedDescription; autostart = SMAppService.mainApp.status == .enabled }
                    }.disabled(!model.allowsBusinessTransfers)
                }
                Section(L10n.text("传输提示")) {
                    Text(L10n.text("快捷键未发送或上传失败时显示系统通知，8 秒内合并重复提醒。"))
                        .font(.caption).foregroundStyle(.secondary)
                    Text(failureNotifications.status).font(.caption).foregroundStyle(.secondary)
                    HStack {
                        Button(L10n.text("允许通知 / 打开系统设置")) { failureNotifications.enable() }
                        Button(L10n.text("测试失败通知")) {
                            failureNotifications.send(SendFailureNotice(title: L10n.text("闪传失败通知测试"), body: L10n.text("这是一条测试提醒，未上传任何数据。")))
                        }
                    }
                    Toggle(L10n.text("上传时显示右上角进度卡片"), isOn: $autosave.draft.showTransferProgress)
                    Button(L10n.text("预览进度卡片")) { model.previewTransferProgress?() }
                    Text(L10n.text("显示准备状态、上传百分比和已上传大小；关闭卡片不会取消上传。"))
                        .font(.caption).foregroundStyle(.secondary)
                }.disabled(!model.allowsBusinessTransfers)
                Section(L10n.text("复制发送 / 粘贴快捷键")) { ShortcutSettingsView(model: model) }.disabled(!model.allowsBusinessTransfers)
                if let updates {
                    SettingsUpdateSection(updates: updates, enabled: updatesEnabled)
                }
            }.formStyle(.grouped)
            if !migrationError.rendered.isEmpty { Text(migrationError.rendered).foregroundStyle(.red) }
            if !autostartError.isEmpty { Text(L10n.format("开机启动：%@", String(describing: autostartError))).foregroundStyle(.red) }
            VStack(alignment: .leading, spacing: 6) {
                HStack {
                    Button(L10n.text("从原应用迁移 FTP")) {
                        autosave.flush()
                        model.migrateOriginalFTP()
                        migrationError = model.settingsErrorSnapshot
                        if migrationError.rendered.isEmpty { autosave.reload() }
                    }.disabled(!model.allowsBusinessTransfers)
                    Button(L10n.text("撤销未保存修改")) { autosave.reload(); migrationError = .verbatim("") }
                        .disabled(!canDiscardChanges)
                }
                Text(L10n.text("测试连接不上传文件")).font(.caption).foregroundStyle(.secondary)
                Text(autosave.localizedStatusText).font(.caption)
                    .foregroundStyle(statusColor)
            }
        }
        .onAppear { session.connect(model: model) }
        .onChange(of: autosave.draft) { _ in migrationError = .verbatim(""); autosave.schedule() }
        .onChange(of: autosave.secret) { _ in migrationError = .verbatim(""); autosave.schedule() }
        .onChange(of: autosave.relayToken) { _ in migrationError = .verbatim(""); autosave.schedule() }
        .onChange(of: autosave.portText) { _ in migrationError = .verbatim(""); autosave.schedule() }
        .onChange(of: connectionInput) { input in connectionTest.inputChanged(input) }
        .onDisappear { windowAccess.flushBeforeClose() }
        .background(SettingsWindowReader(access: windowAccess).frame(width: 0, height: 0))
    }

    private var canDiscardChanges: Bool {
        switch autosave.status {
        case .pending, .failed: return true
        case .ready, .saved: return false
        }
    }

    private var statusColor: Color {
        if case .failed = autosave.status { return .red }
        return .secondary
    }

    private var connectionInput: FTPConnectionTestInput {
        FTPConnectionTestInput(host: autosave.draft.host, portText: autosave.portText,
            username: autosave.draft.username, password: autosave.secret, directory: autosave.draft.directory,
            transportMode: autosave.draft.transportMode, relayEndpoint: autosave.draft.relayEndpoint,
            relayToken: autosave.relayToken)
    }

    private var connectionResultColor: Color {
        switch connectionTest.state {
        case .success, .successRelay: return .green
        case .failed: return .red
        default: return .secondary
        }
    }

    private var connectionResultIcon: String {
        switch connectionTest.state {
        case .success, .successRelay: return "checkmark.circle.fill"
        case .failed: return "exclamationmark.circle.fill"
        default: return "network"
        }
    }
}

private struct SettingsUpdateSection: View {
    @ObservedObject private var appLanguage = AppLanguageStore.shared
    @ObservedObject var updates: UpdateCoordinator
    let enabled: Bool

    var body: some View {
        let _ = appLanguage.language
        Section(L10n.text("应用更新")) {
            HStack {
                Text(L10n.format("当前版本 %@", "v" + updates.displayedVersion))
                if updates.hasNewVersion {
                    Circle().fill(Color.green).frame(width: 8, height: 8)
                }
                Spacer()
                Button(updates.checkButtonTitle) {
                    updates.check()
                }
                .disabled(!enabled || !updates.canCheck)
                if updates.hasNewVersion {
                    Button(L10n.text("查看新版本")) {
                        updates.openUpdateModal()
                    }
                    .buttonStyle(.borderedProminent)
                    .disabled(!enabled)
                }
            }
            Text(updates.status).font(.caption).foregroundStyle(.secondary)
            if let checked = updates.lastCheckCompletedAt {
                Text(L10n.text("最近检查：") + L10n.date(checked)).font(.caption2).foregroundStyle(.secondary)
            }
            if !updates.relayStatus.isEmpty {
                Text(updates.relayStatus).font(.caption2).foregroundStyle(.secondary)
            }
        }
    }
}
