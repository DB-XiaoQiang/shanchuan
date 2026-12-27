import AppKit
import Combine
import CopyToolCore
import SwiftUI

struct ShortcutFailureFeedback: Equatable {
    let id: UUID
    let detail: L10n.Snapshot
    let date: Date

    init(id: UUID = UUID(), detail: L10n.Snapshot, date: Date = Date()) {
        self.id = id
        self.detail = detail
        self.date = date
    }

    static func == (lhs: ShortcutFailureFeedback, rhs: ShortcutFailureFeedback) -> Bool {
        lhs.id == rhs.id && lhs.date == rhs.date && lhs.detail.rendered == rhs.detail.rendered
    }
}

/// 在快捷键复制未完成时显示简短的非激活浮层提示，避免系统通知关闭时看起来“完全没反应”。
@MainActor
final class ShortcutFeedbackWindowController {
    private weak var model: AppModel?
    private let progressBottomInset: () -> CGFloat
    private let openLogs: () -> Void
    private var observation: AnyCancellable?
    private var languageObservation: AnyCancellable?
    private var panel: ShortcutFeedbackPanel?
    private var hostingView: ShortcutFeedbackHostingView?
    private var dismissedID: UUID?
    private var hideTask: Task<Void, Never>?
    private var stopped = false

    init(model: AppModel, progressBottomInset: @escaping () -> CGFloat, openLogs: @escaping () -> Void) {
        self.model = model
        self.progressBottomInset = progressBottomInset
        self.openLogs = openLogs
        languageObservation = AppLanguageStore.shared.$language.dropFirst()
            .receive(on: RunLoop.main)
            .sink { [weak self] _ in self?.panel?.title = L10n.text("闪传未能发送") }
        observation = Publishers.CombineLatest(
            model.$shortcutFailureFeedback,
            model.$privacy.removeDuplicates()
        )
        .receive(on: RunLoop.main)
        .sink { [weak self] feedback, privacy in
            self?.receive(feedback, privacy: privacy)
        }
    }

    func stop() {
        stopped = true
        observation?.cancel()
        observation = nil
        languageObservation?.cancel()
        languageObservation = nil
        hideTask?.cancel()
        hideTask = nil
        panel?.close()
        panel = nil
        hostingView = nil
    }

    deinit {
        hideTask?.cancel()
    }

    private func receive(_ feedback: ShortcutFailureFeedback?, privacy: Bool) {
        guard !stopped else { return }
        guard let feedback else {
            hideTask?.cancel()
            hideTask = nil
            panel?.orderOut(nil)
            return
        }
        guard dismissedID != feedback.id else { return }
        present(feedback, privacy: privacy)
        scheduleAutoHide(id: feedback.id)
    }

    private func present(_ feedback: ShortcutFailureFeedback, privacy: Bool) {
        let view = ShortcutFeedbackCardView(
            feedback: feedback,
            privacy: privacy,
            close: { [weak self] in self?.dismiss(id: feedback.id) },
            viewLogs: { [weak self] in
                self?.dismiss(id: feedback.id)
                self?.openLogs()
            }
        )
        if let hostingView {
            hostingView.rootView = view
        } else {
            let hostingView = ShortcutFeedbackHostingView(rootView: view)
            let panel = ShortcutFeedbackPanel(
                contentRect: NSRect(x: 0, y: 0, width: 360, height: 124),
                styleMask: [.borderless, .nonactivatingPanel],
                backing: .buffered, defer: false
            )
            panel.title = L10n.text("闪传未能发送")
            panel.isReleasedWhenClosed = false
            panel.isRestorable = false
            panel.isFloatingPanel = true
            panel.becomesKeyOnlyIfNeeded = true
            panel.hidesOnDeactivate = false
            panel.level = .floating
            panel.collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary]
            panel.isOpaque = false
            panel.backgroundColor = .clear
            panel.hasShadow = true
            panel.isMovableByWindowBackground = true
            panel.animationBehavior = .utilityWindow
            panel.contentView = hostingView
            self.hostingView = hostingView
            self.panel = panel
        }
        guard let panel else { return }
        positionAtTopRight(panel)
        if !panel.isVisible { panel.orderFrontRegardless() }
    }

    private func positionAtTopRight(_ panel: NSPanel) {
        let cursor = NSEvent.mouseLocation
        guard let screen = NSScreen.screens.first(where: { $0.frame.contains(cursor) })
                ?? NSScreen.main ?? NSScreen.screens.first else { return }
        let visible = screen.visibleFrame
        let inset: CGFloat = 16
        let extraTop = progressBottomInset()
        panel.setFrameOrigin(NSPoint(
            x: max(visible.minX + inset, visible.maxX - panel.frame.width - inset),
            y: max(visible.minY + inset, visible.maxY - panel.frame.height - inset - extraTop)
        ))
    }

    private func dismiss(id: UUID) {
        dismissedID = id
        hideTask?.cancel()
        hideTask = nil
        panel?.orderOut(nil)
        if model?.shortcutFailureFeedback?.id == id {
            model?.shortcutFailureFeedback = nil
        }
    }

    private func scheduleAutoHide(id: UUID) {
        hideTask?.cancel()
        hideTask = Task { @MainActor [weak self] in
            do { try await Task.sleep(nanoseconds: 4_500_000_000) } catch { return }
            guard let self, !Task.isCancelled, self.model?.shortcutFailureFeedback?.id == id else { return }
            self.dismiss(id: id)
        }
    }
}

private final class ShortcutFeedbackPanel: NSPanel {
    override var canBecomeKey: Bool { false }
    override var canBecomeMain: Bool { false }
}

private final class ShortcutFeedbackHostingView: NSHostingView<ShortcutFeedbackCardView> {
    override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }
}

private struct ShortcutFeedbackCardView: View {
    @ObservedObject private var appLanguage = AppLanguageStore.shared
    let feedback: ShortcutFailureFeedback
    let privacy: Bool
    let close: () -> Void
    let viewLogs: () -> Void

    var body: some View {
        let _ = appLanguage.language
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 8) {
                Image(systemName: "exclamationmark.triangle.fill")
                    .font(.system(size: 16, weight: .semibold))
                    .foregroundStyle(.orange)
                Text(L10n.text("闪传未能发送"))
                    .font(.system(size: 13, weight: .semibold))
                Spacer()
                Button(action: close) {
                    Image(systemName: "xmark")
                        .font(.system(size: 11, weight: .semibold))
                        .foregroundStyle(.secondary)
                        .frame(width: 24, height: 24)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .help(L10n.text("关闭提示"))
                .accessibilityLabel(L10n.text("关闭提示"))
            }

            Text(privacy
                 ? L10n.text("复制未完成，内容未发送。请松开快捷键后重试，或打开闪传查看传输日志。")
                 : feedback.detail.rendered)
                .font(.system(size: 11.5))
                .foregroundStyle(.secondary)
                .lineLimit(2)
                .fixedSize(horizontal: false, vertical: true)
                .frame(maxWidth: .infinity, alignment: .leading)

            Spacer(minLength: 0)
            HStack {
                Spacer()
                Button(L10n.text("查看日志"), action: viewLogs)
                    .font(.system(size: 11, weight: .medium))
                    .buttonStyle(.bordered)
                    .controlSize(.small)
            }
        }
        .padding(14)
        .frame(width: 360, height: 124)
        .background(.regularMaterial, in: RoundedRectangle(cornerRadius: 16, style: .continuous))
        .overlay {
            RoundedRectangle(cornerRadius: 16, style: .continuous)
                .strokeBorder(.primary.opacity(0.08), lineWidth: 1)
                .allowsHitTesting(false)
        }
    }
}
