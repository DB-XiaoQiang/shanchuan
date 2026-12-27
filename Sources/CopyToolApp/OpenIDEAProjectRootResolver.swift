import AppKit
import ApplicationServices
import Foundation

/// Pure policy and bounded Accessibility reader for OpenIDEA's Project View root nodes.
/// OpenIDEA's own `project.copy` (Command+C) filters out `t.root`, leaving NSPasteboard unchanged
/// when the user selects a project root. This resolver only activates after a normal protected
/// Command+C produced no clipboard update, and only when keyboard focus is inside OpenIDEA's
/// Project tree with exclusively root-level local directory row(s) selected.
enum OpenIDEAProjectRootResolver {
    struct RowSnapshot: Equatable {
        let disclosureLevel: Int?
        let isSelected: Bool
        let helpTexts: [String]
        let texts: [String]
    }

    enum Resolution: Equatable {
        case notProjectRoot
        case rootSelectedWithoutReadablePath
        case resolved([URL])
    }

    struct PathStatus: Equatable {
        let exists: Bool
        let isDirectory: Bool
        let isSymbolicLink: Bool
    }

    private static let projectOutlineLabels: Set<String> = [
        "project",
        "项目",
        "專案",
        "proyecto",
        "projet",
        "프로젝트",
        "projekt",
        "projeto",
        "проект",
        "proje",
        "プロジェクト",
        "progetto"
    ]

    static func isProjectOutlineLabel(_ label: String?) -> Bool {
        guard let normalized = label?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased(),
              !normalized.isEmpty else {
            return false
        }
        return projectOutlineLabels.contains(normalized)
    }

    static func isTreeContainerRole(_ role: String?) -> Bool {
        guard let role else { return false }
        return role == (kAXOutlineRole as String)
            || role == "AXTree"
            || role == (kAXListRole as String)
            || role == (kAXGroupRole as String)
    }

    static func shouldRetryAfterEnhancedAX(focusedRole: String, outlineLabelMatched: Bool) -> Bool {
        guard !outlineLabelMatched else { return false }
        return ["none", "unknown", "AXWindow", "AXWebArea", "AXScrollArea"].contains(focusedRole)
    }

    static func resolve(
        outlineLabel: String?,
        rows: [RowSnapshot],
        homeDirectory: String = FileManager.default.homeDirectoryForCurrentUser.path,
        inspectPath: (URL) -> PathStatus = defaultInspectPath
    ) -> Resolution {
        guard isProjectOutlineLabel(outlineLabel) else { return .notProjectRoot }
        let selectedRows = rows.filter(\.isSelected)
        guard !selectedRows.isEmpty else { return .notProjectRoot }
        // Only root-level rows (aria-level="1" -> AXDisclosureLevel == 0) are eligible.
        // Non-root rows are handled natively by OpenIDEA's Command+C.
        guard selectedRows.allSatisfy({ $0.disclosureLevel == 0 }) else {
            return .notProjectRoot
        }

        var resolvedURLs: [URL] = []
        var seenPaths: Set<String> = []
        for row in selectedRows {
            guard let url = resolveRowDirectory(row, homeDirectory: homeDirectory, inspectPath: inspectPath) else {
                return .rootSelectedWithoutReadablePath
            }
            if seenPaths.insert(url.path).inserted {
                resolvedURLs.append(url)
            }
        }
        return resolvedURLs.isEmpty ? .rootSelectedWithoutReadablePath : .resolved(resolvedURLs)
    }

    private static func resolveRowDirectory(
        _ row: RowSnapshot,
        homeDirectory: String,
        inspectPath: (URL) -> PathStatus
    ) -> URL? {
        let allStrings = row.helpTexts + row.texts
        if allStrings.contains(where: { isMarkedUnavailable($0) }) {
            return nil
        }

        var validURLs: [URL] = []
        var seen: Set<String> = []
        for source in allStrings {
            for candidate in pathCandidates(from: source) {
                guard let url = normalizeLocalDirectory(candidate, homeDirectory: homeDirectory, inspectPath: inspectPath) else {
                    continue
                }
                if seen.insert(url.path).inserted {
                    validURLs.append(url)
                }
            }
        }
        if validURLs.count == 1 {
            return validURLs[0]
        }
        if validURLs.count > 1 {
            // If a row carries multiple valid paths (e.g., tooltip + detail), accept only if
            // a single candidate matches one of the row's visible labels.
            let labelTokens = Set(row.texts.map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }.filter { !$0.isEmpty })
            let matching = validURLs.filter { labelTokens.contains($0.lastPathComponent) }
            if matching.count == 1 {
                return matching[0]
            }
        }
        return nil
    }

    private static func isMarkedUnavailable(_ raw: String) -> Bool {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        return trimmed == "unavailable"
            || trimmed.hasSuffix(" · unavailable")
            || trimmed.hasSuffix(" · 不可用")
    }

    private static func pathCandidates(from raw: String) -> [String] {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return [] }
        var result: [String] = [trimmed]
        if let separatorRange = trimmed.range(of: " · ") {
            let prefix = String(trimmed[..<separatorRange.lowerBound]).trimmingCharacters(in: .whitespacesAndNewlines)
            if !prefix.isEmpty && prefix != trimmed {
                result.append(prefix)
            }
        }
        return result
    }

    private static func normalizeLocalDirectory(
        _ rawPath: String,
        homeDirectory: String,
        inspectPath: (URL) -> PathStatus
    ) -> URL? {
        guard !rawPath.unicodeScalars.contains(where: { CharacterSet.controlCharacters.contains($0) || $0 == "\0" }) else {
            return nil
        }
        let expanded: String
        if rawPath == "~" {
            expanded = homeDirectory
        } else if rawPath.hasPrefix("~/") {
            let trimmedHome = homeDirectory.hasSuffix("/") ? String(homeDirectory.dropLast()) : homeDirectory
            expanded = trimmedHome + String(rawPath.dropFirst())
        } else if rawPath.hasPrefix("/") {
            expanded = rawPath
        } else {
            return nil
        }

        // Never match filesystem root or parent traversal paths.
        guard expanded != "/", !expanded.split(separator: "/").contains("..") else {
            return nil
        }
        let url = URL(fileURLWithPath: expanded).standardizedFileURL
        guard url.path != "/" else { return nil }
        let status = inspectPath(url)
        guard status.exists, status.isDirectory, !status.isSymbolicLink else {
            return nil
        }
        return url
    }

    static func defaultInspectPath(_ url: URL) -> PathStatus {
        guard let values = try? url.resourceValues(forKeys: [.isDirectoryKey, .isSymbolicLinkKey]) else {
            return PathStatus(exists: false, isDirectory: false, isSymbolicLink: false)
        }
        return PathStatus(
            exists: true,
            isDirectory: values.isDirectory == true,
            isSymbolicLink: values.isSymbolicLink == true
        )
    }
}

/// Bounded Accessibility reader for the currently focused OpenIDEA (WKWebView/Tauri) Project tree.
/// Never scans unfocused windows or logs user paths in diagnostic summaries.
enum OpenIDEAProjectRootAXReader {
    struct DiagnosticSummary {
        let resolution: OpenIDEAProjectRootResolver.Resolution
        let focusSource: String
        let appFocusStatus: Int32
        let sysFocusStatus: Int32
        let winStatus: Int32
        let focusedRole: String
        let webAreaFound: Bool
        let appChain: String
        let sysChain: String
        let webAreaChain: String
        let outlineRole: String
        let outlineLabelMatched: Bool
        let selectedRowCount: Int
        let rowLevels: [Int?]
        let helpCount: Int
        let textCount: Int

        var needsEnhancedWakeup: Bool {
            OpenIDEAProjectRootResolver.shouldRetryAfterEnhancedAX(
                focusedRole: focusedRole,
                outlineLabelMatched: outlineLabelMatched
            )
        }
    }

    /// Ask WebKit/AppKit in OpenIDEA to activate its out-of-process AX tree if supported.
    @discardableResult
    static func requestEnhancedAccessibility(pid: pid_t) -> Int32 {
        let app = AXUIElementCreateApplication(pid)
        AXUIElementSetMessagingTimeout(app, 0.2)
        return AXUIElementSetAttributeValue(app, "AXEnhancedUserInterface" as CFString, kCFBooleanTrue).rawValue
    }

    static func resolveFocusedProjectRoots(pid: pid_t) -> DiagnosticSummary {
        let deadline = Date().addingTimeInterval(0.5)
        let app = AXUIElementCreateApplication(pid)
        AXUIElementSetMessagingTimeout(app, 0.2)

        let (appFocusStatus, appFocused) = copyElementWithStatus(app, kAXFocusedUIElementAttribute as CFString, deadline: deadline)
        let systemWide = AXUIElementCreateSystemWide()
        AXUIElementSetMessagingTimeout(systemWide, 0.2)
        let (sysFocusStatus, rawSysFocused) = copyElementWithStatus(systemWide, kAXFocusedUIElementAttribute as CFString, deadline: deadline)
        let sysFocused = rawSysFocused.flatMap { isElementForTargetOrWebContent($0, targetPID: pid) ? $0 : nil }

        let (winStatus, focusedWindow) = copyElementWithStatus(app, kAXFocusedWindowAttribute as CFString, deadline: deadline)
        let webArea = focusedWindow.flatMap { findWebArea(in: $0, deadline: deadline) }
        let webAreaFocused = webArea.flatMap { copyElement($0, kAXFocusedUIElementAttribute as CFString, deadline: deadline) }

        let appChain = appFocused.map { describeAncestorChain($0, deadline: deadline) } ?? "none"
        let sysChain = sysFocused.map { describeAncestorChain($0, deadline: deadline) } ?? "none"
        let webAreaChain = webAreaFocused.map { describeAncestorChain($0, deadline: deadline) } ?? "none"

        // Prefer DOM-level focus (webArea / systemWide) before app-level focus, because app-level
        // focus on WKWebView can sometimes report the outer NSView wrapper instead of the DOM node.
        let candidates: [(String, AXUIElement)] = [
            webAreaFocused.map { ("webArea", $0) },
            sysFocused.map { ("sys", $0) },
            appFocused.map { ("app", $0) }
        ].compactMap { $0 }

        var primarySource = "none"
        var primaryRole = "none"
        var projectContainer: AXUIElement?
        var projectLabel: String?
        var enclosingRow: AXUIElement?

        for (source, candidate) in candidates {
            let role = copyString(candidate, kAXRoleAttribute as CFString, deadline: deadline) ?? "unknown"
            if primarySource == "none" {
                primarySource = source
                primaryRole = role
            }
            if let found = findEnclosingProjectTree(from: candidate, deadline: deadline) {
                primarySource = source
                primaryRole = role
                projectContainer = found.container
                projectLabel = found.label
                enclosingRow = found.row
                break
            }
        }

        // If focus was reported on AXWebArea or a wrapper above it, check inside that focused
        // window's AXWebArea for an explicitly focused Project tree container.
        if projectContainer == nil, let webArea {
            if let found = findFocusedProjectTree(in: webArea, deadline: deadline) {
                primarySource = primarySource == "none" ? "webAreaScan" : primarySource + "+webAreaScan"
                projectContainer = found.container
                projectLabel = found.label
                enclosingRow = found.row
            }
        }

        guard let container = projectContainer, let outlineLabel = projectLabel else {
            return DiagnosticSummary(
                resolution: .notProjectRoot,
                focusSource: primarySource,
                appFocusStatus: appFocusStatus.rawValue,
                sysFocusStatus: sysFocusStatus.rawValue,
                winStatus: winStatus.rawValue,
                focusedRole: primaryRole,
                webAreaFound: webArea != nil,
                appChain: appChain,
                sysChain: sysChain,
                webAreaChain: webAreaChain,
                outlineRole: "none",
                outlineLabelMatched: false,
                selectedRowCount: 0,
                rowLevels: [],
                helpCount: 0,
                textCount: 0
            )
        }

        let outlineRole = copyString(container, kAXRoleAttribute as CFString, deadline: deadline) ?? "unknown"
        var selectedRows = copyElements(container, kAXSelectedRowsAttribute as CFString, deadline: deadline)
        if selectedRows.isEmpty {
            selectedRows = copyElements(container, kAXSelectedChildrenAttribute as CFString, deadline: deadline)
                .filter { isRowLike($0, deadline: deadline) }
        }
        if selectedRows.isEmpty, let enclosingRow {
            let selected = copyBool(enclosingRow, kAXSelectedAttribute as CFString, deadline: deadline) ?? true
            if selected { selectedRows = [enclosingRow] }
        }
        if selectedRows.isEmpty {
            selectedRows = scanSelectedRows(in: container, deadline: deadline)
        }

        let cappedRows = Array(selectedRows.prefix(64))
        let snapshots = cappedRows.map { readRowSnapshot($0, deadline: deadline) }
        let resolution = OpenIDEAProjectRootResolver.resolve(outlineLabel: outlineLabel, rows: snapshots)
        return DiagnosticSummary(
            resolution: resolution,
            focusSource: primarySource,
            appFocusStatus: appFocusStatus.rawValue,
            sysFocusStatus: sysFocusStatus.rawValue,
            winStatus: winStatus.rawValue,
            focusedRole: primaryRole,
            webAreaFound: webArea != nil,
            appChain: appChain,
            sysChain: sysChain,
            webAreaChain: webAreaChain,
            outlineRole: outlineRole,
            outlineLabelMatched: true,
            selectedRowCount: snapshots.count,
            rowLevels: snapshots.map(\.disclosureLevel),
            helpCount: snapshots.reduce(0) { $0 + $1.helpTexts.count },
            textCount: snapshots.reduce(0) { $0 + $1.texts.count }
        )
    }

    private static func isElementForTargetOrWebContent(_ element: AXUIElement, targetPID: pid_t) -> Bool {
        var elementPID: pid_t = 0
        guard AXUIElementGetPid(element, &elementPID) == .success else { return false }
        if elementPID == targetPID { return true }
        if let app = NSRunningApplication(processIdentifier: elementPID),
           let bundleID = app.bundleIdentifier,
           bundleID.hasPrefix("com.apple.WebKit.") {
            return true
        }
        return false
    }

    private static func describeAncestorChain(_ element: AXUIElement, deadline: Date) -> String {
        var parts: [String] = []
        var current: AXUIElement? = element
        var hops = 0
        while let node = current, hops < 8, Date() < deadline {
            let role = copyString(node, kAXRoleAttribute as CFString, deadline: deadline) ?? "?"
            let sub = copyNonEmptyString(node, kAXSubroleAttribute as CFString, deadline: deadline)
            let label = copyNonEmptyString(node, kAXDescriptionAttribute as CFString, deadline: deadline)
                ?? copyNonEmptyString(node, kAXTitleAttribute as CFString, deadline: deadline)
            let isProj = OpenIDEAProjectRootResolver.isProjectOutlineLabel(label)
            let level = copyInt(node, kAXDisclosureLevelAttribute as CFString, deadline: deadline)
            var token = role
            if let sub { token += "(\(sub))" }
            if isProj { token += "[proj]" }
            if let level { token += "[L\(level)]" }
            parts.append(token)
            if role == "AXWebArea" || role == (kAXWindowRole as String) { break }
            current = copyElement(node, kAXParentAttribute as CFString, deadline: deadline)
            hops += 1
        }
        return parts.joined(separator: "->")
    }

    private static func findEnclosingProjectTree(from element: AXUIElement, deadline: Date) -> (container: AXUIElement, label: String, row: AXUIElement?)? {
        var current: AXUIElement? = element
        var enclosingRow: AXUIElement?
        var hops = 0
        while let node = current, hops < 24, Date() < deadline {
            let role = copyString(node, kAXRoleAttribute as CFString, deadline: deadline)
            if enclosingRow == nil && isRowLike(node, role: role, deadline: deadline) {
                enclosingRow = node
            }
            if OpenIDEAProjectRootResolver.isTreeContainerRole(role) {
                let label = copyNonEmptyString(node, kAXDescriptionAttribute as CFString, deadline: deadline)
                    ?? copyNonEmptyString(node, kAXTitleAttribute as CFString, deadline: deadline)
                if let label, OpenIDEAProjectRootResolver.isProjectOutlineLabel(label) {
                    return (node, label, enclosingRow)
                }
            }
            if role == "AXWebArea" || role == (kAXWindowRole as String) { break }
            current = copyElement(node, kAXParentAttribute as CFString, deadline: deadline)
            hops += 1
        }
        return nil
    }

    private static func findWebArea(in window: AXUIElement, deadline: Date) -> AXUIElement? {
        var pending: [(AXUIElement, Int)] = [(window, 0)]
        var visited = 0
        while let (element, depth) = pending.popLast(), visited < 96, Date() < deadline {
            visited += 1
            let role = copyString(element, kAXRoleAttribute as CFString, deadline: deadline)
            if role == "AXWebArea" { return element }
            guard depth < 6 else { continue }
            for child in copyElements(element, kAXChildrenAttribute as CFString, deadline: deadline).reversed() {
                pending.append((child, depth + 1))
            }
        }
        return nil
    }

    private static func findFocusedProjectTree(in webArea: AXUIElement, deadline: Date) -> (container: AXUIElement, label: String, row: AXUIElement?)? {
        var pending: [(AXUIElement, Int)] = [(webArea, 0)]
        var visited = 0
        while let (element, depth) = pending.popLast(), visited < 2000, Date() < deadline {
            visited += 1
            let role = copyString(element, kAXRoleAttribute as CFString, deadline: deadline)
            if OpenIDEAProjectRootResolver.isTreeContainerRole(role) {
                let label = copyNonEmptyString(element, kAXDescriptionAttribute as CFString, deadline: deadline)
                    ?? copyNonEmptyString(element, kAXTitleAttribute as CFString, deadline: deadline)
                if let label, OpenIDEAProjectRootResolver.isProjectOutlineLabel(label) {
                    if copyBool(element, kAXFocusedAttribute as CFString, deadline: deadline) == true {
                        return (element, label, nil)
                    }
                    let selectedRows = copyElements(element, kAXSelectedRowsAttribute as CFString, deadline: deadline)
                    if let focusedRow = selectedRows.first(where: { copyBool($0, kAXFocusedAttribute as CFString, deadline: deadline) == true }) {
                        return (element, label, focusedRow)
                    }
                    let scanned = scanSelectedRows(in: element, deadline: deadline)
                    if let focusedRow = scanned.first(where: { copyBool($0, kAXFocusedAttribute as CFString, deadline: deadline) == true }) {
                        return (element, label, focusedRow)
                    }
                }
            }
            guard depth < 24 else { continue }
            for child in copyElements(element, kAXChildrenAttribute as CFString, deadline: deadline).reversed() {
                pending.append((child, depth + 1))
            }
        }
        return nil
    }

    private static func isRowLike(_ element: AXUIElement, role: String? = nil, deadline: Date) -> Bool {
        let resolvedRole = role ?? copyString(element, kAXRoleAttribute as CFString, deadline: deadline)
        if resolvedRole == (kAXRowRole as String) { return true }
        let subrole = copyNonEmptyString(element, kAXSubroleAttribute as CFString, deadline: deadline)
        if subrole == (kAXOutlineRowSubrole as String) || subrole == "AXTreeItem" { return true }
        if resolvedRole == (kAXGroupRole as String),
           copyInt(element, kAXDisclosureLevelAttribute as CFString, deadline: deadline) != nil {
            return true
        }
        return false
    }

    private static func scanSelectedRows(in container: AXUIElement, deadline: Date) -> [AXUIElement] {
        var pending: [(AXUIElement, Int)] = [(container, 0)]
        var visited = 0
        var rows: [AXUIElement] = []
        while let (element, depth) = pending.popLast(), visited < 512, Date() < deadline {
            visited += 1
            if depth > 0 && isRowLike(element, deadline: deadline) {
                if copyBool(element, kAXSelectedAttribute as CFString, deadline: deadline) == true {
                    rows.append(element)
                    if rows.count >= 64 { break }
                }
                continue
            }
            guard depth < 6 else { continue }
            for child in copyElements(element, kAXChildrenAttribute as CFString, deadline: deadline).reversed() {
                pending.append((child, depth + 1))
            }
        }
        return rows
    }

    private static func readRowSnapshot(_ row: AXUIElement, deadline: Date) -> OpenIDEAProjectRootResolver.RowSnapshot {
        let level = copyInt(row, kAXDisclosureLevelAttribute as CFString, deadline: deadline)
        let selected = copyBool(row, kAXSelectedAttribute as CFString, deadline: deadline) ?? true
        var helpTexts: [String] = []
        var texts: [String] = []
        var pending: [(AXUIElement, Int)] = [(row, 0)]
        var visited = 0

        while let (element, depth) = pending.popLast(), visited < 64, Date() < deadline {
            visited += 1
            if let help = copyString(element, kAXHelpAttribute as CFString, deadline: deadline), !help.isEmpty {
                helpTexts.append(help)
            }
            for attr in [kAXValueAttribute as CFString, kAXTitleAttribute as CFString, kAXDescriptionAttribute as CFString] {
                if let value = copyString(element, attr, deadline: deadline), !value.isEmpty {
                    texts.append(value)
                }
            }
            guard depth < 6 else { continue }
            for child in copyElements(element, kAXChildrenAttribute as CFString, deadline: deadline).reversed() {
                pending.append((child, depth + 1))
            }
        }
        return OpenIDEAProjectRootResolver.RowSnapshot(
            disclosureLevel: level,
            isSelected: selected,
            helpTexts: helpTexts,
            texts: texts
        )
    }

    private static func copyAttributeWithStatus(_ element: AXUIElement, _ name: CFString, deadline: Date) -> (AXError, CFTypeRef?) {
        guard Date() < deadline else { return (.cannotComplete, nil) }
        AXUIElementSetMessagingTimeout(element, 0.2)
        var value: CFTypeRef?
        let status = AXUIElementCopyAttributeValue(element, name, &value)
        return (status, status == .success ? value : nil)
    }

    private static func copyAttribute(_ element: AXUIElement, _ name: CFString, deadline: Date) -> CFTypeRef? {
        copyAttributeWithStatus(element, name, deadline: deadline).1
    }

    private static func copyElementWithStatus(_ element: AXUIElement, _ name: CFString, deadline: Date) -> (AXError, AXUIElement?) {
        let (status, value) = copyAttributeWithStatus(element, name, deadline: deadline)
        guard status == .success, let value, CFGetTypeID(value) == AXUIElementGetTypeID() else {
            return (status, nil)
        }
        return (status, (value as! AXUIElement))
    }

    private static func copyElement(_ element: AXUIElement, _ name: CFString, deadline: Date) -> AXUIElement? {
        copyElementWithStatus(element, name, deadline: deadline).1
    }

    private static func copyElements(_ element: AXUIElement, _ name: CFString, deadline: Date) -> [AXUIElement] {
        copyAttribute(element, name, deadline: deadline) as? [AXUIElement] ?? []
    }

    private static func copyString(_ element: AXUIElement, _ name: CFString, deadline: Date) -> String? {
        copyAttribute(element, name, deadline: deadline) as? String
    }

    private static func copyNonEmptyString(_ element: AXUIElement, _ name: CFString, deadline: Date) -> String? {
        guard let value = copyString(element, name, deadline: deadline)?
            .trimmingCharacters(in: .whitespacesAndNewlines),
              !value.isEmpty else {
            return nil
        }
        return value
    }

    private static func copyInt(_ element: AXUIElement, _ name: CFString, deadline: Date) -> Int? {
        (copyAttribute(element, name, deadline: deadline) as? NSNumber)?.intValue
    }

    private static func copyBool(_ element: AXUIElement, _ name: CFString, deadline: Date) -> Bool? {
        (copyAttribute(element, name, deadline: deadline) as? NSNumber)?.boolValue
    }
}
