import AppKit
import SwiftUI
import XCTest
import CopyToolCore
@testable import CopyToolApp

final class UpdateProgressViewTests: XCTestCase {
    @MainActor func testCompactPanelDisplaysIdleAndFailureWithoutStartingInstall() async throws {
        let root = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: root) }
        let coordinator = UpdateCoordinator(root: root, currentVersion: "0.2.4", publicKey: "synthetic",
            dataLoader: { _, _ in throw UpdateHTTPFailure.status(403) })
        var installs = 0
        coordinator.install = { _ in installs += 1; return true }
        for state in ["idle", "failure"] {
            if state == "failure" {
                await coordinator.checkNow()
                XCTAssertTrue(coordinator.hasCheckFailed)
                XCTAssertTrue(coordinator.canCheck)
                XCTAssertFalse(coordinator.canInstall)
                XCTAssertTrue(coordinator.status.contains("403"))
            }
            let view = NSHostingView(rootView: UpdateStatusPanel(updates: coordinator).padding(10).frame(width: 190)
                .background(Color(nsColor: .windowBackgroundColor)))
            let size = view.fittingSize
            XCTAssertEqual(size.width, 190, accuracy: 1)
            XCTAssertLessThan(size.height, 240)
            view.frame = NSRect(origin: .zero, size: size); view.layoutSubtreeIfNeeded()
            if let directory = ProcessInfo.processInfo.environment["SHANCHUAN_UI_EVIDENCE_DIR"] {
                let bitmap = try XCTUnwrap(view.bitmapImageRepForCachingDisplay(in: view.bounds))
                view.cacheDisplay(in: view.bounds, to: bitmap)
                let url = URL(fileURLWithPath: directory, isDirectory: true)
                try FileManager.default.createDirectory(at: url, withIntermediateDirectories: true)
                try XCTUnwrap(bitmap.representation(using: .png, properties: [:]))
                    .write(to: url.appendingPathComponent("update-panel-\(state).png"))
            }
        }
        XCTAssertEqual(installs, 0)
    }
    @MainActor func testProgressAndReadyFitNarrowSidebarInBothLanguagesWithoutInstalling() throws {
        let suite = "shanchuan-progress-ui." + UUID().uuidString
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suite)), previous = L10n.language
        defer { L10n.setLanguage(previous, defaults: defaults); defaults.removePersistentDomain(forName: suite) }
        var installs = 0
        for language in AppLanguage.allCases {
            L10n.setLanguage(language, defaults: defaults)
            let progress = UpdateDownloadProgress(version: "0.2.4", assetName: "Shanchuan-0.2.4-win-x64-full.nupkg",
                downloadedBytes: 42_500_000, totalBytes: 85_000_000, isVerifying: false)
            XCTAssertEqual(progress.percentage, "50%")
            XCTAssertEqual(progress.amount, language == .english ? "Downloaded 42.5 MB / 85.0 MB" : "已下载 42.5 MB / 85.0 MB")
            let downloading = NSHostingView(rootView: UpdateDownloadProgressView(progress: progress).padding(12).frame(width: 190)
                .background(Color(nsColor: .windowBackgroundColor)))
            let ready = NSHostingView(rootView: UpdateInstallReadyView(version: "0.2.4", releaseNotes: "合成更新说明 / Synthetic release notes") {
                installs += 1
            }.padding(12).frame(width: 190).background(Color(nsColor: .windowBackgroundColor)))
            for (name, view) in [("download", downloading as NSView), ("ready", ready as NSView)] {
                let size = view.fittingSize
                XCTAssertEqual(size.width, 190, accuracy: 1)
                XCTAssertGreaterThan(size.height, 40)
                XCTAssertLessThan(size.height, 210, "Progress and ready actions must remain usable in a narrow sidebar")
                view.frame = NSRect(origin: .zero, size: size)
                view.layoutSubtreeIfNeeded()
                if let directory = ProcessInfo.processInfo.environment["SHANCHUAN_UI_EVIDENCE_DIR"] {
                    let bitmap = try XCTUnwrap(view.bitmapImageRepForCachingDisplay(in: view.bounds))
                    view.cacheDisplay(in: view.bounds, to: bitmap)
                    let url = URL(fileURLWithPath: directory, isDirectory: true)
                    try FileManager.default.createDirectory(at: url, withIntermediateDirectories: true)
                    try XCTUnwrap(bitmap.representation(using: .png, properties: [:]))
                        .write(to: url.appendingPathComponent("update-\(name)-\(language.rawValue).png"))
                }
            }
        }
        XCTAssertEqual(installs, 0, "Layout and language changes must never count as installation approval")
    }

    @MainActor func testMinimalSidebarFooterTopBannerAndDownloadSheetLayoutInBothLanguages() throws {
        let suite = "shanchuan-update-ux." + UUID().uuidString
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suite)), previous = L10n.language
        defer { L10n.setLanguage(previous, defaults: defaults); defaults.removePersistentDomain(forName: suite) }

        let root = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: root) }
        let coordinator = UpdateCoordinator(root: root, currentVersion: "0.2.5", publicKey: "synthetic",
            autoDownloadMacAssets: false,
            dataLoader: { _, _ in throw UpdateHTTPFailure.status(404) })
        var installs = 0
        coordinator.install = { _ in installs += 1; return true }

        for language in AppLanguage.allCases {
            L10n.setLanguage(language, defaults: defaults)
            let footer = NSHostingView(rootView: SidebarVersionFooter(updates: coordinator, enabled: true)
                .frame(width: 190).background(Color(nsColor: .windowBackgroundColor)))
            let footerSize = footer.fittingSize
            XCTAssertEqual(footerSize.width, 190, accuracy: 1)
            XCTAssertGreaterThan(footerSize.height, 12)
            XCTAssertLessThan(footerSize.height, 48, "无新版本时左下角只展示极简当前版本，不能占据过多高度")

            let banner = NSHostingView(rootView: UpdateAvailableBanner(updates: coordinator)
                .frame(width: 720).background(Color(nsColor: .windowBackgroundColor)))
            banner.frame = NSRect(origin: .zero, size: banner.fittingSize)
            banner.layoutSubtreeIfNeeded()

            let sheet = NSHostingView(rootView: UpdateProgressSheet(updates: coordinator)
                .background(Color(nsColor: .windowBackgroundColor)))
            let sheetSize = sheet.fittingSize
            XCTAssertGreaterThan(sheetSize.width, 400)
            XCTAssertGreaterThan(sheetSize.height, 200)
            XCTAssertLessThan(sheetSize.height, 420)
        }
        XCTAssertEqual(installs, 0)
    }
}
