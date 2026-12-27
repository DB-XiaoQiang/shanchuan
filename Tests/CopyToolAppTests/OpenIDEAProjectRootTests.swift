import XCTest
import CopyToolCore
@testable import CopyToolApp

final class OpenIDEAProjectRootTests: XCTestCase {
    @MainActor func testOpenIDEABundleUsesProtectedKeyboardDispatch() {
        XCTAssertTrue(GlobalCopyPasteShortcuts.isOpenIDEA(bundleID: "ai.l0ng.openidea"))
        XCTAssertTrue(GlobalCopyPasteShortcuts.isOpenIDEA(bundleID: "ai.l0ng.openidea.nightly"))
        XCTAssertFalse(GlobalCopyPasteShortcuts.isOpenIDEA(bundleID: "com.jetbrains.intellij"))
        XCTAssertFalse(GlobalCopyPasteShortcuts.isOpenIDEA(bundleID: nil))

        XCTAssertTrue(GlobalCopyPasteShortcuts.prefersKeyboardDispatch(bundleID: "ai.l0ng.openidea"))
        XCTAssertTrue(GlobalCopyPasteShortcuts.prefersKeyboardDispatch(bundleID: "com.jetbrains.intellij"))
        XCTAssertFalse(GlobalCopyPasteShortcuts.prefersKeyboardDispatch(bundleID: "com.apple.finder"))
    }

    func testProjectOutlineLabelRecognizesOpenIDEALocalesAndRejectsOtherTrees() {
        for label in ["Project", "project", "项目", "專案", "Proyecto", "Projet", "프로젝트", "Projekt"] {
            XCTAssertTrue(OpenIDEAProjectRootResolver.isProjectOutlineLabel(label), label)
        }
        for other in [nil, "", "   ", "Data sources", "Structure", "Git", "Branches", "Tests"] {
            XCTAssertFalse(OpenIDEAProjectRootResolver.isProjectOutlineLabel(other), String(describing: other))
        }
        XCTAssertTrue(OpenIDEAProjectRootResolver.shouldRetryAfterEnhancedAX(focusedRole: "none", outlineLabelMatched: false))
        XCTAssertTrue(OpenIDEAProjectRootResolver.shouldRetryAfterEnhancedAX(focusedRole: "AXWebArea", outlineLabelMatched: false))
        XCTAssertFalse(OpenIDEAProjectRootResolver.shouldRetryAfterEnhancedAX(focusedRole: "AXTextArea", outlineLabelMatched: false))
        XCTAssertFalse(OpenIDEAProjectRootResolver.shouldRetryAfterEnhancedAX(focusedRole: "AXRow", outlineLabelMatched: true))
    }

    func testResolvesSingleAndMultipleRootDirectoriesFromTildeAbsoluteAndNoteStrings() {
        let home = "/Users/tester"
        let validDirs: Set<String> = [
            "/Users/tester/workspace/alpha",
            "/Users/tester/workspace/beta project",
            "/opt/projects/gamma"
        ]
        let inspector: (URL) -> OpenIDEAProjectRootResolver.PathStatus = { url in
            let isDir = validDirs.contains(url.path)
            return .init(exists: isDir, isDirectory: isDir, isSymbolicLink: false)
        }

        // Help tooltip with ~/ path (works even when showRootPaths is off)
        let fromHelp = OpenIDEAProjectRootResolver.resolve(
            outlineLabel: "Project",
            rows: [.init(disclosureLevel: 0, isSelected: true,
                         helpTexts: ["~/workspace/alpha"], texts: ["alpha"])],
            homeDirectory: home,
            inspectPath: inspector
        )
        XCTAssertEqual(fromHelp, .resolved([URL(fileURLWithPath: "/Users/tester/workspace/alpha")]))

        // Detail text with " · <note>" suffix and localized Chinese tree label
        let withNote = OpenIDEAProjectRootResolver.resolve(
            outlineLabel: "项目",
            rows: [.init(disclosureLevel: 0, isSelected: true,
                         helpTexts: [], texts: ["beta project", "~/workspace/beta project · main"])],
            homeDirectory: home,
            inspectPath: inspector
        )
        XCTAssertEqual(withNote, .resolved([URL(fileURLWithPath: "/Users/tester/workspace/beta project")]))

        // Multiple workspace roots selected simultaneously (including path outside $HOME)
        let multi = OpenIDEAProjectRootResolver.resolve(
            outlineLabel: "Project",
            rows: [
                .init(disclosureLevel: 0, isSelected: true, helpTexts: ["~/workspace/alpha"], texts: ["alpha"]),
                .init(disclosureLevel: 0, isSelected: true, helpTexts: ["/opt/projects/gamma"], texts: ["gamma"])
            ],
            homeDirectory: home,
            inspectPath: inspector
        )
        XCTAssertEqual(multi, .resolved([
            URL(fileURLWithPath: "/Users/tester/workspace/alpha"),
            URL(fileURLWithPath: "/opt/projects/gamma")
        ]))
    }

    func testIgnoresNonRootRowsMixedSelectionsAndNonProjectOutlines() {
        let inspector: (URL) -> OpenIDEAProjectRootResolver.PathStatus = { _ in
            .init(exists: true, isDirectory: true, isSymbolicLink: false)
        }

        let childRow = OpenIDEAProjectRootResolver.resolve(
            outlineLabel: "Project",
            rows: [.init(disclosureLevel: 1, isSelected: true, helpTexts: ["~/workspace/alpha/src"], texts: ["src"])],
            homeDirectory: "/Users/tester",
            inspectPath: inspector
        )
        XCTAssertEqual(childRow, .notProjectRoot)

        let mixed = OpenIDEAProjectRootResolver.resolve(
            outlineLabel: "Project",
            rows: [
                .init(disclosureLevel: 0, isSelected: true, helpTexts: ["~/workspace/alpha"], texts: ["alpha"]),
                .init(disclosureLevel: 1, isSelected: true, helpTexts: ["~/workspace/alpha/src"], texts: ["src"])
            ],
            homeDirectory: "/Users/tester",
            inspectPath: inspector
        )
        XCTAssertEqual(mixed, .notProjectRoot)

        let otherTree = OpenIDEAProjectRootResolver.resolve(
            outlineLabel: "Data sources",
            rows: [.init(disclosureLevel: 0, isSelected: true, helpTexts: ["~/workspace/alpha"], texts: ["alpha"])],
            homeDirectory: "/Users/tester",
            inspectPath: inspector
        )
        XCTAssertEqual(otherTree, .notProjectRoot)
    }

    func testRejectsUnavailableSymlinkRegularFileFilesystemRootAndAmbiguousPaths() {
        let home = "/Users/tester"
        let inspector: (URL) -> OpenIDEAProjectRootResolver.PathStatus = { url in
            switch url.path {
            case "/Users/tester/symlink-dir":
                return .init(exists: true, isDirectory: true, isSymbolicLink: true)
            case "/Users/tester/regular-file.txt":
                return .init(exists: true, isDirectory: false, isSymbolicLink: false)
            case "/Users/tester/dir-a", "/Users/tester/dir-b":
                return .init(exists: true, isDirectory: true, isSymbolicLink: false)
            default:
                return .init(exists: false, isDirectory: false, isSymbolicLink: false)
            }
        }

        XCTAssertEqual(
            OpenIDEAProjectRootResolver.resolve(
                outlineLabel: "Project",
                rows: [.init(disclosureLevel: 0, isSelected: true,
                             helpTexts: ["~/dir-a · unavailable"], texts: ["dir-a"])],
                homeDirectory: home, inspectPath: inspector),
            .rootSelectedWithoutReadablePath
        )

        XCTAssertEqual(
            OpenIDEAProjectRootResolver.resolve(
                outlineLabel: "Project",
                rows: [.init(disclosureLevel: 0, isSelected: true,
                             helpTexts: ["~/symlink-dir"], texts: ["symlink-dir"])],
                homeDirectory: home, inspectPath: inspector),
            .rootSelectedWithoutReadablePath
        )

        XCTAssertEqual(
            OpenIDEAProjectRootResolver.resolve(
                outlineLabel: "Project",
                rows: [.init(disclosureLevel: 0, isSelected: true,
                             helpTexts: ["~/regular-file.txt"], texts: ["regular-file.txt"])],
                homeDirectory: home, inspectPath: inspector),
            .rootSelectedWithoutReadablePath
        )

        XCTAssertEqual(
            OpenIDEAProjectRootResolver.resolve(
                outlineLabel: "Project",
                rows: [.init(disclosureLevel: 0, isSelected: true,
                             helpTexts: ["/"], texts: ["/"])],
                homeDirectory: home, inspectPath: inspector),
            .rootSelectedWithoutReadablePath
        )

        // Two distinct valid directories with no disambiguating row label must fail closed.
        XCTAssertEqual(
            OpenIDEAProjectRootResolver.resolve(
                outlineLabel: "Project",
                rows: [.init(disclosureLevel: 0, isSelected: true,
                             helpTexts: ["~/dir-a", "~/dir-b"], texts: ["workspace"])],
                homeDirectory: home, inspectPath: inspector),
            .rootSelectedWithoutReadablePath
        )

        // When the visible row label uniquely identifies one directory, accept it.
        XCTAssertEqual(
            OpenIDEAProjectRootResolver.resolve(
                outlineLabel: "Project",
                rows: [.init(disclosureLevel: 0, isSelected: true,
                             helpTexts: ["~/dir-a", "~/dir-b"], texts: ["dir-b"])],
                homeDirectory: home, inspectPath: inspector),
            .resolved([URL(fileURLWithPath: "/Users/tester/dir-b")])
        )
    }

    @MainActor func testModelDirectFilesAndShortcutFailureFeedbackLifecycle() throws {
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("CopyToolOpenIDEATests-" + UUID().uuidString, isDirectory: true)
        let projectDir = root.appendingPathComponent("demo-project", isDirectory: true)
        try FileManager.default.createDirectory(at: projectDir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: root) }

        var preferences = AppPreferences()
        preferences.host = ""
        preferences.shortcuts.enabled = false
        try JSONEncoder().encode(preferences).write(to: root.appendingPathComponent("preferences.json"))

        var notices: [SendFailureNotice] = []
        let model = AppModel(root: root, sendFailureNotice: { notices.append($0) })
        XCTAssertNil(model.shortcutFailureFeedback)

        // Ordinary paste or success status must not pop up a failure feedback card.
        model.recordShortcutStatus("OpenIDEA · 已执行粘贴操作")
        XCTAssertNil(model.shortcutFailureFeedback)
        XCTAssertTrue(notices.isEmpty)

        // OpenIDEA project root fallback message triggers both notice and visual feedback card.
        model.recordShortcutStatus("OpenIDEA · OpenIDEA 不支持直接复制项目根目录，请在访达中复制，未发送")
        XCTAssertNotNil(model.shortcutFailureFeedback)
        XCTAssertTrue(model.shortcutFailureFeedback?.detail.rendered.contains("OpenIDEA") == true)
        XCTAssertEqual(notices.count, 1)

        // Direct folder delivery goes through the explicit file path (same validation & history flow).
        model.captureDirectFilesForShortcut([projectDir])
        XCTAssertEqual(model.entries.count, 1)
        XCTAssertEqual(model.entries.first?.kind, .file)
        XCTAssertEqual(model.entries.first?.paths, [projectDir.path])
        XCTAssertEqual(model.message, "未发送：请填写 FTP 服务器地址")
    }
}
