import SwiftUI
import CopyToolCore

struct UpdateDownloadProgress: Equatable, Sendable {
    let version: String
    let assetName: String
    let downloadedBytes: Int64
    let totalBytes: Int64
    let isVerifying: Bool
    var fraction: Double { totalBytes > 0 ? min(1, max(0, Double(downloadedBytes) / Double(totalBytes))) : 0 }
    var percentage: String { String(Int(fraction * 100)) + "%" }
    var amount: String {
        L10n.format("已下载 %@ / %@", Self.bytes(max(0, downloadedBytes)), Self.bytes(max(0, totalBytes)))
    }
    private static func bytes(_ value: Int64) -> String {
        let units = ["B", "KB", "MB", "GB", "TB"]
        var amount = Double(value), index = 0
        while amount >= 1000 && index < units.count - 1 { amount /= 1000; index += 1 }
        return String(format: index == 0 ? "%.0f %@" : "%.1f %@", locale: Locale(identifier: "en_US_POSIX"), amount, units[index])
    }
}

struct UpdateDownloadProgressView: View {
    @ObservedObject private var appLanguage = AppLanguageStore.shared
    let progress: UpdateDownloadProgress
    var body: some View {
        let _ = appLanguage.language
        VStack(alignment: .leading, spacing: 5) {
            HStack {
                Text(L10n.format("下载版本 %@", progress.version))
                Spacer(minLength: 4)
                Text(progress.percentage).monospacedDigit()
            }.font(.caption)
            ProgressView(value: progress.fraction).progressViewStyle(.linear)
                .accessibilityLabel(L10n.text("更新下载进度"))
                .accessibilityValue(progress.percentage)
            Text(progress.amount).font(.caption2).monospacedDigit().foregroundStyle(.secondary)
            if progress.isVerifying {
                Text(L10n.text("正在校验更新，校验通过后即可安装")).font(.caption2).foregroundStyle(.secondary)
            }
        }.accessibilityIdentifier("update-download-progress")
    }
}

struct UpdateInstallReadyView: View {
    @ObservedObject private var appLanguage = AppLanguageStore.shared
    let version: String
    let releaseNotes: String
    let action: () -> Void
    var body: some View {
        let _ = appLanguage.language
        VStack(alignment: .leading, spacing: 7) {
            Text(L10n.format("更新至 %@，点击后安装并重启。", version))
                .font(.caption).foregroundStyle(.secondary)
            DisclosureGroup(L10n.text("更新说明")) {
                ScrollView { Text(releaseNotes).font(.caption).textSelection(.enabled).frame(maxWidth: .infinity, alignment: .leading) }
                    .frame(maxHeight: 140)
            }.font(.caption)
            Button(action: action) {
                Text(L10n.text("更新并重启")).frame(maxWidth: .infinity)
            }.buttonStyle(.borderedProminent).controlSize(.small)
                .help(L10n.text("点击后等待传输完成，再安装此版本并重启应用。"))
                .accessibilityIdentifier("update-install-and-restart")
        }
    }
}

/// One primary action per stage; background work never presents an installation prompt.
struct UpdateStatusPanel: View {
    @ObservedObject private var appLanguage = AppLanguageStore.shared
    @ObservedObject var updates: UpdateCoordinator
    var enabled = true
    private var title: String {
        if updates.waitingForInstallation { return L10n.text("正在准备更新…") }
        if updates.isChecking { return L10n.text(updates.downloadProgress == nil ? "正在检查更新…" : updates.downloadProgress?.isVerifying == true ? "正在校验更新…" : "正在下载更新…") }
        if updates.canInstall { return L10n.text("更新已就绪") }
        if updates.hasCheckFailed { return L10n.text("更新检查失败") }
        return updates.status
    }
    var body: some View {
        let _ = appLanguage.language
        VStack(alignment: .leading, spacing: 9) {
            HStack {
                Image(systemName: updates.canInstall ? "arrow.down.circle.fill" : updates.hasCheckFailed ? "exclamationmark.triangle.fill" : "arrow.triangle.2.circlepath")
                    .foregroundStyle(updates.canInstall ? Color.accentColor : updates.hasCheckFailed ? Color.orange : Color.secondary)
                Text(title).font(.caption).fontWeight(.medium)
                Spacer(minLength: 0)
            }
            Text(L10n.text("版本 ") + updates.displayedVersion).font(.caption2).foregroundStyle(.secondary)
            if let progress = updates.downloadProgress {
                UpdateDownloadProgressView(progress: progress)
            } else if updates.isChecking || updates.waitingForInstallation {
                ProgressView().progressViewStyle(.linear)
            }
            if updates.canInstall {
                UpdateInstallReadyView(version: updates.candidateVersion ?? "", releaseNotes: updates.releaseNotes) {
                    updates.requestInstall()
                }.disabled(!enabled)
            } else {
                Button {
                    if updates.hasCheckFailed { updates.retry() } else { updates.check() }
                } label: {
                    Text(updates.waitingForInstallation ? L10n.text("正在准备更新…") :
                         updates.hasCheckFailed ? L10n.text("重试") : updates.checkButtonTitle)
                        .frame(maxWidth: .infinity)
                }.controlSize(.small).disabled(!enabled || !updates.canCheck)
                    .accessibilityIdentifier("update-primary-action")
            }
            DisclosureGroup(L10n.text("更新详情")) {
                ScrollView {
                VStack(alignment: .leading, spacing: 5) {
                    Text(updates.status).textSelection(.enabled)
                    if let checked = updates.lastCheckCompletedAt { Text(L10n.text("最近检查：") + L10n.date(checked)) }
                    if !updates.relayStatus.isEmpty { Text(updates.relayStatus) }
                    if updates.canInstall {
                        Button(L10n.text("重新检查更新")) { updates.check() }
                            .buttonStyle(.borderless).disabled(!enabled || !updates.canCheck)
                    }
                }.font(.caption2).foregroundStyle(.secondary).padding(.top, 4)
                }.frame(maxHeight: 140)
            }.font(.caption2)
        }.padding(10).background(Color.primary.opacity(0.035), in: RoundedRectangle(cornerRadius: 9))
            .accessibilityIdentifier("update-status-panel")
    }
}

/// Minimal bottom-left sidebar version footer: displays only the current version when up to date,
/// and adds a green indicator dot when a newer verified version is available.
struct SidebarVersionFooter: View {
    @ObservedObject private var appLanguage = AppLanguageStore.shared
    @ObservedObject var updates: UpdateCoordinator
    var enabled = true

    var body: some View {
        let _ = appLanguage.language
        let versionLabel = L10n.format("当前版本 %@", "v" + updates.displayedVersion)
        if updates.hasNewVersion && enabled, let newVer = updates.activeNewVersion {
            Button {
                updates.openUpdateModal()
            } label: {
                HStack(spacing: 6) {
                    Text(versionLabel)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                    Circle()
                        .fill(Color.green)
                        .frame(width: 8, height: 8)
                        .accessibilityIdentifier("update-green-dot")
                    if updates.isDownloadingUpdate && updates.isBackgroundDownloading,
                       let progress = updates.downloadProgress {
                        Text(progress.percentage)
                            .font(.caption2)
                            .monospacedDigit()
                            .foregroundStyle(.secondary)
                    }
                    Spacer(minLength: 0)
                }
                .padding(.vertical, 4)
                .padding(.horizontal, 6)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .help(L10n.format("发现新版本 %@（点击查看）", "v" + newVer))
            .accessibilityIdentifier("sidebar-version-footer")
        } else {
            HStack(spacing: 6) {
                Text(versionLabel)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                Spacer(minLength: 0)
            }
            .padding(.vertical, 4)
            .padding(.horizontal, 6)
            .accessibilityIdentifier("sidebar-version-footer")
        }
    }
}

/// Top window banner shown when a new version is available and not skipped.
struct UpdateAvailableBanner: View {
    @ObservedObject private var appLanguage = AppLanguageStore.shared
    @ObservedObject var updates: UpdateCoordinator
    var enabled = true

    var body: some View {
        let _ = appLanguage.language
        if enabled && updates.shouldShowTopBanner, let version = updates.activeNewVersion {
            HStack(spacing: 10) {
                Circle()
                    .fill(Color.green)
                    .frame(width: 8, height: 8)
                VStack(alignment: .leading, spacing: 2) {
                    if updates.isDownloadingUpdate {
                        let pct = updates.downloadProgress?.percentage ?? "0%"
                        Text(L10n.format("正在后台下载新版本 %@（%@）", "v" + version, pct))
                            .font(.callout).fontWeight(.medium)
                    } else if updates.canInstall && updates.candidateVersion == version {
                        Text(L10n.format("新版本 %@ 已下载完成", "v" + version))
                            .font(.callout).fontWeight(.medium)
                    } else {
                        Text(L10n.format("发现新版本 %@", "v" + version))
                            .font(.callout).fontWeight(.medium)
                    }
                    if let summary = ReleaseNotesFormatting.bannerSummary(updates.activeReleaseNotes),
                       !updates.isDownloadingUpdate {
                        Text(summary)
                            .font(.caption)
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                    }
                }
                Spacer(minLength: 8)
                if updates.isDownloadingUpdate {
                    Button(L10n.text("查看进度")) {
                        updates.openUpdateModal()
                    }
                    .controlSize(.small)
                    .accessibilityIdentifier("update-banner-view-progress")
                } else if updates.canInstall && updates.candidateVersion == version {
                    Button(L10n.text("跳过此版本")) {
                        updates.skipCurrentUpdate()
                    }
                    .controlSize(.small)
                    .accessibilityIdentifier("update-banner-skip")
                    Button(L10n.text("更新并重启")) {
                        updates.openUpdateModal()
                        updates.requestInstall()
                    }
                    .buttonStyle(.borderedProminent)
                    .controlSize(.small)
                    .disabled(updates.waitingForInstallation)
                    .accessibilityIdentifier("update-banner-install")
                } else {
                    Button(L10n.text("跳过此版本")) {
                        updates.skipCurrentUpdate()
                    }
                    .controlSize(.small)
                    .accessibilityIdentifier("update-banner-skip")
                    Button(L10n.text("更新")) {
                        updates.startUpdateDownload()
                    }
                    .buttonStyle(.borderedProminent)
                    .controlSize(.small)
                    .accessibilityIdentifier("update-banner-update")
                }
            }
            .padding(.horizontal, 14)
            .padding(.vertical, 9)
            .background(Color.green.opacity(0.11))
            .overlay(alignment: .bottom) { Divider() }
            .accessibilityIdentifier("update-top-banner")
        }
    }
}

/// Modal dialog showing release notes, live download/verification progress, "后台下载", and "更新并重启".
struct UpdateProgressSheet: View {
    @ObservedObject private var appLanguage = AppLanguageStore.shared
    @ObservedObject var updates: UpdateCoordinator

    private var version: String { updates.activeNewVersion ?? "" }
    private var isReady: Bool {
        updates.canInstall && updates.candidateVersion == version && !updates.isDownloadingUpdate
    }
    private var notesText: String {
        let trimmed = updates.activeReleaseNotes
        return trimmed.isEmpty ? L10n.text("暂无更新说明，包含功能优化与问题修复。") : trimmed
    }

    var body: some View {
        let _ = appLanguage.language
        VStack(alignment: .leading, spacing: 14) {
            HStack(spacing: 10) {
                Image(systemName: updates.waitingForInstallation
                      ? "gearshape.arrow.triangle.2.circlepath"
                      : (isReady ? "checkmark.circle.fill" : "arrow.down.circle.fill"))
                    .font(.system(size: 26))
                    .foregroundStyle(isReady ? Color.green : Color.accentColor)
                VStack(alignment: .leading, spacing: 2) {
                    Text(
                        updates.waitingForInstallation
                            ? L10n.format("正在安装新版本 %@", "v" + version)
                            : isReady
                                ? L10n.format("新版本 %@ 已就绪", "v" + version)
                                : updates.isDownloadingUpdate
                                    ? L10n.format("正在下载新版本 %@", "v" + version)
                                    : L10n.format("发现新版本 %@", "v" + version)
                    )
                    .font(.headline)
                    Text("v\(updates.displayedVersion) → v\(version)")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                Spacer()
            }

            VStack(alignment: .leading, spacing: 6) {
                Text(L10n.text("本次更新内容"))
                    .font(.subheadline)
                    .fontWeight(.medium)
                ScrollView {
                    ReleaseNotesMarkdownView(text: notesText)
                        .padding(10)
                }
                .frame(minHeight: 96, maxHeight: 160)
                .background(Color.primary.opacity(0.04), in: RoundedRectangle(cornerRadius: 8))
                .overlay {
                    RoundedRectangle(cornerRadius: 8)
                        .strokeBorder(Color.primary.opacity(0.08), lineWidth: 1)
                }
            }

            if updates.isDownloadingUpdate {
                VStack(alignment: .leading, spacing: 6) {
                    if let progress = updates.downloadProgress {
                        HStack {
                            Text(progress.isVerifying
                                 ? L10n.text("正在校验更新签名与完整性…")
                                 : L10n.format("正在下载新版本 %@", "v" + progress.version))
                                .font(.caption)
                                .foregroundStyle(.secondary)
                            Spacer()
                            Text(progress.percentage)
                                .font(.caption)
                                .fontWeight(.semibold)
                                .monospacedDigit()
                        }
                        ProgressView(value: progress.fraction)
                            .progressViewStyle(.linear)
                        Text(progress.amount)
                            .font(.caption2)
                            .monospacedDigit()
                            .foregroundStyle(.secondary)
                    } else {
                        ProgressView()
                            .progressViewStyle(.linear)
                    }
                }
            } else if updates.waitingForInstallation {
                VStack(alignment: .leading, spacing: 6) {
                    HStack(spacing: 8) {
                        ProgressView().controlSize(.small)
                        Text(
                            updates.installationStatusText
                                ?? (updates.businessIsBusy() || updates.isRelaying
                                    ? L10n.text("已确认，等待当前传输完成后更新并重启…")
                                    : L10n.text("正在准备安装新版本，即将重启…"))
                        )
                        .font(.callout)
                        .foregroundStyle(.secondary)
                    }
                    if let installProgress = updates.installationProgress {
                        ProgressView(value: max(0, min(1, installProgress)))
                            .progressViewStyle(.linear)
                    }
                }
            } else if isReady {
                HStack(spacing: 8) {
                    Image(systemName: "checkmark.shield.fill")
                        .foregroundStyle(.green)
                    Text(L10n.text("下载与安全校验已完成，点击「更新并重启」立即安装。"))
                        .font(.callout)
                        .foregroundStyle(.secondary)
                }
            } else if let failure = updates.downloadFailureMessage {
                HStack(alignment: .top, spacing: 8) {
                    Image(systemName: "exclamationmark.triangle.fill")
                        .foregroundStyle(.red)
                    Text(failure)
                        .font(.caption)
                        .foregroundStyle(.red)
                }
            }

            Divider()

            HStack {
                if updates.isDownloadingUpdate {
                    Spacer()
                    Button(L10n.text("后台下载")) {
                        updates.moveDownloadToBackground()
                    }
                    .buttonStyle(.borderedProminent)
                    .accessibilityIdentifier("update-dialog-background")
                } else if updates.waitingForInstallation {
                    Spacer()
                    Button(L10n.text("正在安装…")) {}
                        .buttonStyle(.borderedProminent)
                        .disabled(true)
                        .accessibilityIdentifier("update-dialog-installing")
                } else if isReady {
                    Button(L10n.text("稍后")) {
                        updates.isUpdateDialogPresented = false
                    }
                    Spacer()
                    Button(L10n.text("更新并重启")) {
                        updates.requestInstall()
                    }
                    .buttonStyle(.borderedProminent)
                    .disabled(updates.waitingForInstallation)
                    .accessibilityIdentifier("update-dialog-install-restart")
                } else if updates.downloadFailureMessage != nil {
                    Button(L10n.text("关闭")) {
                        updates.isUpdateDialogPresented = false
                    }
                    Spacer()
                    Button(L10n.text("重试下载")) {
                        updates.startUpdateDownload()
                    }
                    .buttonStyle(.borderedProminent)
                    .accessibilityIdentifier("update-dialog-retry")
                } else {
                    Button(L10n.text("跳过此版本")) {
                        updates.skipCurrentUpdate()
                    }
                    Spacer()
                    Button(L10n.text("关闭")) {
                        updates.isUpdateDialogPresented = false
                    }
                    Button(L10n.text("更新")) {
                        updates.startUpdateDownload()
                    }
                    .buttonStyle(.borderedProminent)
                    .accessibilityIdentifier("update-dialog-start")
                }
            }
        }
        .padding(20)
        .frame(width: 440)
        .accessibilityIdentifier("update-progress-sheet")
    }
}

enum ReleaseNotesFormatting {
    static func bannerSummary(_ raw: String) -> String? {
        let lines = raw.split(whereSeparator: \.isNewline)
            .map { $0.trimmingCharacters(in: .whitespaces) }
            .filter { !$0.isEmpty }
        guard !lines.isEmpty else { return nil }
        let preferred = lines.first { !$0.hasPrefix("#") } ?? lines[0]
        var cleaned = preferred
        while cleaned.hasPrefix("#") { cleaned.removeFirst() }
        cleaned = cleaned.trimmingCharacters(in: .whitespaces)
        if cleaned.hasPrefix("- ") || cleaned.hasPrefix("* ") {
            cleaned = String(cleaned.dropFirst(2))
        }
        cleaned = cleaned.replacingOccurrences(of: "**", with: "")
            .replacingOccurrences(of: "`", with: "")
            .trimmingCharacters(in: .whitespaces)
        return cleaned.isEmpty ? nil : cleaned
    }
}

/// Renders Markdown headings, bullet lists, bold text, and inline code cleanly without raw `#`/`**` noise.
struct ReleaseNotesMarkdownView: View {
    let text: String

    private struct LineBlock: Identifiable {
        enum Kind { case heading, bullet, paragraph }
        let id: Int
        let kind: Kind
        let content: String
    }

    private var blocks: [LineBlock] {
        text.split(whereSeparator: \.isNewline).enumerated().compactMap { index, raw in
            let line = raw.trimmingCharacters(in: .whitespaces)
            guard !line.isEmpty else { return nil }
            if line.hasPrefix("#") {
                let stripped = line.drop(while: { $0 == "#" || $0 == " " })
                return LineBlock(id: index, kind: .heading, content: String(stripped))
            }
            if line.hasPrefix("- ") || line.hasPrefix("* ") {
                return LineBlock(id: index, kind: .bullet, content: String(line.dropFirst(2)))
            }
            return LineBlock(id: index, kind: .paragraph, content: line)
        }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            ForEach(blocks) { block in
                switch block.kind {
                case .heading:
                    inlineText(block.content)
                        .font(.callout)
                        .fontWeight(.semibold)
                case .bullet:
                    HStack(alignment: .top, spacing: 6) {
                        Text("•")
                            .font(.callout)
                            .foregroundStyle(.secondary)
                        inlineText(block.content)
                            .font(.callout)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                case .paragraph:
                    inlineText(block.content)
                        .font(.callout)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
        }
        .textSelection(.enabled)
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    private func inlineText(_ markdown: String) -> Text {
        if let attributed = try? AttributedString(
            markdown: markdown,
            options: .init(interpretedSyntax: .inlineOnlyPreservingWhitespace)
        ) {
            return Text(attributed)
        }
        return Text(markdown)
    }
}
