import AppKit
import ApplicationServices
import Foundation

private struct StoredElement {
    let element: AXUIElement
    let role: String
    let subrole: String
    let frame: CGRect
}

final class AXEngine: @unchecked Sendable {
    private let workerQueue = DispatchQueue(label: "dev.updraft.ax.worker", qos: .userInteractive)
    private let focusedQueue = DispatchQueue(label: "dev.updraft.ax.focused", qos: .userInteractive)
    private let inFlight = DispatchGroup()
    private let writer: StdoutWriter
    private let readyError: String?

    // Accessed exclusively on `workerQueue`.
    private var lastSnapshotElements: [Int: StoredElement] = [:]

    private let appWindowAttributes: CFArray = [
        kAXFocusedWindowAttribute as CFString,
        kAXMainWindowAttribute as CFString,
        kAXFocusedUIElementAttribute as CFString,
    ] as CFArray

    private let windowInfoAttributes: CFArray = [
        kAXTitleAttribute as CFString,
        kAXPositionAttribute as CFString,
        kAXSizeAttribute as CFString,
    ] as CFArray

    private let focusedBasicAttributes: CFArray = [
        kAXRoleAttribute as CFString,
        kAXSubroleAttribute as CFString,
    ] as CFArray

    private let focusedDetailAttributes: CFArray = [
        kAXRoleAttribute as CFString,
        kAXSubroleAttribute as CFString,
        kAXTitleAttribute as CFString,
        kAXDescriptionAttribute as CFString,
        kAXHelpAttribute as CFString,
        kAXPlaceholderValueAttribute as CFString,
    ] as CFArray

    private let frameAttributes: CFArray = [
        kAXPositionAttribute as CFString,
        kAXSizeAttribute as CFString,
    ] as CFArray

    // Deliberately excludes AXValue (read lazily only for actionable non-secure elements)
    // and AXChildren (read lazily only when AXVisibleChildren is empty).
    private let nodeAttributes: CFArray = [
        kAXRoleAttribute as CFString,
        kAXSubroleAttribute as CFString,
        kAXTitleAttribute as CFString,
        kAXDescriptionAttribute as CFString,
        kAXHelpAttribute as CFString,
        kAXPlaceholderValueAttribute as CFString,
        kAXPositionAttribute as CFString,
        kAXSizeAttribute as CFString,
        kAXVisibleChildrenAttribute as CFString,
    ] as CFArray

    private static let actionableRoles: Set<String> = [
        "AXButton",
        "AXLink",
        "AXTextField",
        "AXSecureTextField",
        "AXTextArea",
        "AXSearchField",
        "AXComboBox",
        "AXCheckBox",
        "AXRadioButton",
        "AXPopUpButton",
        "AXMenuButton",
        "AXMenuItem",
        "AXTab",
        "AXDisclosureTriangle",
        "AXSlider",
    ]

    private static let textInputRoles: Set<String> = [
        "AXTextField",
        "AXSecureTextField",
        "AXTextArea",
        "AXSearchField",
        "AXComboBox",
    ]

    private static let chromiumOrElectronBundleFragments: [String] = [
        "com.google.chrome",
        "org.chromium",
        "com.brave.browser",
        "com.microsoft.edgemac",
        "company.thebrowser.browser",
        "com.operasoftware.opera",
        "com.vivaldi.vivaldi",
        "com.microsoft.vscode",
        "com.tinyspeck.slackmacgap",
        "com.hnc.discord",
        "notion.id",
        "md.obsidian",
        "com.figma.desktop",
        "com.spotify.client",
        "electron",
        "chromium",
        "chrome",
    ]

    private static let enhancedUIBundleFragments: [String] = [
        "org.mozilla.firefox",
        "com.apple.safari",
        "com.kagi.kagimacos",
    ]

    init(writer: StdoutWriter, readyError: String?) {
        self.writer = writer
        self.readyError = readyError
        // Setting timeout on the system-wide element configures the global AX messaging timeout.
        AXUIElementSetMessagingTimeout(AXUIElementCreateSystemWide(), 0.25)
    }

    func enqueue(_ request: ParsedRequest) {
        inFlight.enter()
        switch request.op {
        case .focused:
            focusedQueue.async { [self] in
                defer { inFlight.leave() }
                if let readyError {
                    writer.send(ErrorResponse(id: request.id, error: readyError), fallbackId: request.id)
                    return
                }
                handleFocused(requestId: request.id)
            }
        default:
            workerQueue.async { [self] in
                defer { inFlight.leave() }
                handleWorkerRequest(request)
            }
        }
    }

    func drain() {
        inFlight.wait()
    }

    // MARK: - Dispatch (workerQueue)

    private func handleWorkerRequest(_ request: ParsedRequest) {
        if let readyError {
            writer.send(ErrorResponse(id: request.id, error: readyError), fallbackId: request.id)
            return
        }

        switch request.op {
        case .snapshot(let maxCount, let budgetMs):
            handleSnapshot(requestId: request.id, maxCount: maxCount, budgetMs: budgetMs)
        case .press(let targetId):
            handlePress(requestId: request.id, targetId: targetId)
        case .unknown(let opName):
            writer.send(ErrorResponse(id: request.id, error: "Unknown op: \(opName)"), fallbackId: request.id)
        case .focused:
            handleFocused(requestId: request.id)
        }
    }

    // MARK: - Op: focused (focusedQueue)

    private func handleFocused(requestId: UInt64) {
        let systemWide = AXUIElementCreateSystemWide()
        var focusedRef: CFTypeRef?
        let err = AXUIElementCopyAttributeValue(
            systemWide,
            kAXFocusedUIElementAttribute as CFString,
            &focusedRef
        )

        guard err == .success, let focusedElement = asAXUIElement(focusedRef) else {
            writer.send(
                FocusedResponse(id: requestId, role: "", subrole: "", secure: false),
                fallbackId: requestId
            )
            return
        }

        let vals = copyMultiple(focusedElement, attributes: focusedBasicAttributes)
        let role = asString(vals[0]) ?? ""
        let subrole = asString(vals[1]) ?? ""
        let secure = isSecureField(role: role, subrole: subrole)

        writer.send(
            FocusedResponse(id: requestId, role: role, subrole: subrole, secure: secure),
            fallbackId: requestId
        )
    }

    // MARK: - Op: snapshot (workerQueue)

    private func handleSnapshot(requestId: UInt64, maxCount: Int, budgetMs: Int) {
        let deadlineNs = DispatchTime.now().uptimeNanoseconds &+ UInt64(budgetMs) &* 1_000_000

        let systemWide = AXUIElementCreateSystemWide()
        var appRef: CFTypeRef?
        let appErr = AXUIElementCopyAttributeValue(
            systemWide,
            kAXFocusedApplicationAttribute as CFString,
            &appRef
        )
        guard appErr == .success, let appElement = asAXUIElement(appRef) else {
            lastSnapshotElements = [:]
            writer.send(ErrorResponse(id: requestId, error: "No focused application."), fallbackId: requestId)
            return
        }

        var pid: pid_t = 0
        guard AXUIElementGetPid(appElement, &pid) == .success, pid != 0 else {
            lastSnapshotElements = [:]
            writer.send(
                ErrorResponse(id: requestId, error: "Unable to resolve focused application PID."),
                fallbackId: requestId
            )
            return
        }

        let runningApp = NSRunningApplication(processIdentifier: pid)
        let appName = runningApp?.localizedName ?? ""
        let bundleId = runningApp?.bundleIdentifier ?? ""

        enableWebAccessibilityIfNeeded(app: runningApp, bundleId: bundleId, appElement: appElement)

        let appVals = copyMultiple(appElement, attributes: appWindowAttributes)
        let focusedWindow = asAXUIElement(appVals[0])
        let mainWindow = asAXUIElement(appVals[1])
        let appFocusedElement = asAXUIElement(appVals[2])

        let focusedDetail = readFocusedDetail(appFocusedElement: appFocusedElement, systemWide: systemWide)

        var targetWindow = focusedWindow ?? mainWindow
        if targetWindow == nil && DispatchTime.now().uptimeNanoseconds < deadlineNs {
            var windowsRef: CFTypeRef?
            if AXUIElementCopyAttributeValue(appElement, kAXWindowsAttribute as CFString, &windowsRef) == .success,
               let windows = asAXUIElementArray(windowsRef),
               let first = windows.first {
                targetWindow = first
            }
        }

        guard let window = targetWindow else {
            lastSnapshotElements = [:]
            writer.send(
                SnapshotResponse(
                    id: requestId,
                    app: appName,
                    bundle: bundleId,
                    pid: pid,
                    windowTitle: "",
                    focused: focusedDetail,
                    elements: []
                ),
                fallbackId: requestId
            )
            return
        }

        let winVals = copyMultiple(window, attributes: windowInfoAttributes)
        let windowTitle = asString(winVals[0]) ?? ""
        let windowPos = asCGPoint(winVals[1])
        let windowSize = asCGSize(winVals[2])
        let windowRect: CGRect
        if let windowPos, let windowSize {
            windowRect = CGRect(origin: windowPos, size: windowSize)
        } else {
            windowRect = .zero
        }
        let hasValidWindowRect = isValidRect(windowRect)

        var collected: [ElementInfo] = []
        var stored: [Int: StoredElement] = [:]
        var visited = Set<AXUIElement>()
        collected.reserveCapacity(Swift.min(maxCount, 128))
        stored.reserveCapacity(Swift.min(maxCount, 128))

        if maxCount > 0 && DispatchTime.now().uptimeNanoseconds < deadlineNs {
            walk(
                element: window,
                depth: 0,
                maxDepth: 64,
                windowRect: windowRect,
                hasValidWindowRect: hasValidWindowRect,
                maxCount: maxCount,
                deadlineNs: deadlineNs,
                visited: &visited,
                collected: &collected,
                stored: &stored
            )
        }

        lastSnapshotElements = stored

        writer.send(
            SnapshotResponse(
                id: requestId,
                app: appName,
                bundle: bundleId,
                pid: pid,
                windowTitle: windowTitle,
                focused: focusedDetail,
                elements: collected
            ),
            fallbackId: requestId
        )
    }

    private func enableWebAccessibilityIfNeeded(
        app: NSRunningApplication?,
        bundleId: String,
        appElement: AXUIElement
    ) {
        let lower = bundleId.lowercased()
        let isChromiumOrElectron =
            Self.chromiumOrElectronBundleFragments.contains(where: { lower.contains($0) }) ||
            hasElectronFramework(app: app)

        if isChromiumOrElectron {
            AXUIElementSetAttributeValue(
                appElement,
                "AXManualAccessibility" as CFString,
                kCFBooleanTrue
            )
        } else if Self.enhancedUIBundleFragments.contains(where: { lower.contains($0) }) {
            AXUIElementSetAttributeValue(
                appElement,
                "AXEnhancedUserInterface" as CFString,
                kCFBooleanTrue
            )
        }
    }

    private func hasElectronFramework(app: NSRunningApplication?) -> Bool {
        guard let bundleURL = app?.bundleURL else { return false }
        let frameworkPath = bundleURL
            .appendingPathComponent("Contents/Frameworks/Electron Framework.framework")
            .path
        return FileManager.default.fileExists(atPath: frameworkPath)
    }

    private func readFocusedDetail(appFocusedElement: AXUIElement?, systemWide: AXUIElement) -> FocusedDetail? {
        var element = appFocusedElement
        if element == nil {
            var ref: CFTypeRef?
            if AXUIElementCopyAttributeValue(systemWide, kAXFocusedUIElementAttribute as CFString, &ref) == .success {
                element = asAXUIElement(ref)
            }
        }
        guard let element else { return nil }

        let vals = copyMultiple(element, attributes: focusedDetailAttributes)
        let role = asString(vals[0]) ?? ""
        let subrole = asString(vals[1]) ?? ""
        let label = firstLabel(
            title: asString(vals[2]),
            description: asString(vals[3]),
            help: asString(vals[4]),
            placeholder: asString(vals[5])
        )
        let secure = isSecureField(role: role, subrole: subrole)

        return FocusedDetail(role: role, subrole: subrole, label: label, secure: secure)
    }

    private func walk(
        element: AXUIElement,
        depth: Int,
        maxDepth: Int,
        windowRect: CGRect,
        hasValidWindowRect: Bool,
        maxCount: Int,
        deadlineNs: UInt64,
        visited: inout Set<AXUIElement>,
        collected: inout [ElementInfo],
        stored: inout [Int: StoredElement]
    ) {
        if depth > maxDepth { return }
        if collected.count >= maxCount { return }
        if DispatchTime.now().uptimeNanoseconds >= deadlineNs { return }
        if !visited.insert(element).inserted { return }

        let vals = copyMultiple(element, attributes: nodeAttributes)
        if DispatchTime.now().uptimeNanoseconds >= deadlineNs { return }

        let role = asString(vals[0]) ?? ""
        let subrole = asString(vals[1]) ?? ""
        let pos = asCGPoint(vals[6])
        let size = asCGSize(vals[7])

        var validFrame: CGRect?
        if let pos, let size {
            let rect = CGRect(origin: pos, size: size)
            if isValidRect(rect) {
                if hasValidWindowRect && !rect.intersects(windowRect) {
                    return
                }
                validFrame = rect
            }
        }

        if let rect = validFrame,
           (!hasValidWindowRect || rect.intersects(windowRect)),
           isActionable(element: element, role: role, subrole: subrole) {
            if DispatchTime.now().uptimeNanoseconds >= deadlineNs { return }

            let nextId = collected.count + 1
            let secure = isSecureField(role: role, subrole: subrole)
            let label = firstLabel(
                title: asString(vals[2]),
                description: asString(vals[3]),
                help: asString(vals[4]),
                placeholder: asString(vals[5])
            )

            // Read AXValue only for actionable, non-secure elements.
            let value: String
            if secure {
                value = ""
            } else {
                var valRef: CFTypeRef?
                if AXUIElementCopyAttributeValue(element, kAXValueAttribute as CFString, &valRef) == .success {
                    value = formatValue(valRef)
                } else {
                    value = ""
                }
            }

            collected.append(ElementInfo(
                id: nextId,
                role: role,
                label: label,
                value: value,
                x: Double(rect.origin.x),
                y: Double(rect.origin.y),
                w: Double(rect.size.width),
                h: Double(rect.size.height)
            ))
            stored[nextId] = StoredElement(
                element: element,
                role: role,
                subrole: subrole,
                frame: rect
            )

            if collected.count >= maxCount { return }
            if DispatchTime.now().uptimeNanoseconds >= deadlineNs { return }
        }

        // Read AXVisibleChildren first; fall back to AXChildren only when empty.
        let children: [AXUIElement]
        if let visible = asAXUIElementArray(vals[8]), !visible.isEmpty {
            children = visible
        } else {
            if DispatchTime.now().uptimeNanoseconds >= deadlineNs { return }
            var childrenRef: CFTypeRef?
            guard AXUIElementCopyAttributeValue(element, kAXChildrenAttribute as CFString, &childrenRef) == .success,
                  let all = asAXUIElementArray(childrenRef),
                  !all.isEmpty else {
                return
            }
            children = all
        }

        for child in children {
            if collected.count >= maxCount { return }
            if DispatchTime.now().uptimeNanoseconds >= deadlineNs { return }
            walk(
                element: child,
                depth: depth + 1,
                maxDepth: maxDepth,
                windowRect: windowRect,
                hasValidWindowRect: hasValidWindowRect,
                maxCount: maxCount,
                deadlineNs: deadlineNs,
                visited: &visited,
                collected: &collected,
                stored: &stored
            )
        }
    }

    // MARK: - Op: press (workerQueue)

    private func handlePress(requestId: UInt64, targetId: Int?) {
        guard let targetId, targetId > 0 else {
            writer.send(
                ErrorResponse(id: requestId, error: "Missing or invalid element id."),
                fallbackId: requestId
            )
            return
        }

        guard let item = lastSnapshotElements[targetId] else {
            writer.send(
                ErrorResponse(id: requestId, error: "Element \(targetId) not found in last snapshot."),
                fallbackId: requestId
            )
            return
        }

        let currentFrame = readCurrentFrame(of: item.element) ?? item.frame

        let pressed: Bool
        if isTextInput(role: item.role, subrole: item.subrole) {
            let err = AXUIElementSetAttributeValue(
                item.element,
                kAXFocusedAttribute as CFString,
                kCFBooleanTrue
            )
            pressed = (err == .success)
        } else {
            let err = AXUIElementPerformAction(item.element, kAXPressAction as CFString)
            pressed = (err == .success)
        }

        writer.send(
            PressResponse(id: requestId, pressed: pressed, frame: currentFrame),
            fallbackId: requestId
        )
    }

    private func readCurrentFrame(of element: AXUIElement) -> CGRect? {
        let vals = copyMultiple(element, attributes: frameAttributes)
        guard let pos = asCGPoint(vals[0]), let size = asCGSize(vals[1]) else {
            return nil
        }
        let rect = CGRect(origin: pos, size: size)
        return isValidRect(rect) ? rect : nil
    }

    // MARK: - Role & Attribute Helpers

    private func isValidRect(_ rect: CGRect) -> Bool {
        rect.origin.x.isFinite &&
            rect.origin.y.isFinite &&
            rect.size.width.isFinite &&
            rect.size.height.isFinite &&
            rect.size.width > 0 &&
            rect.size.height > 0
    }

    private func isSecureField(role: String, subrole: String) -> Bool {
        role == "AXSecureTextField" || subrole == "AXSecureTextField"
    }

    private func isTextInput(role: String, subrole: String) -> Bool {
        Self.textInputRoles.contains(role) ||
            subrole == "AXSearchField" ||
            subrole == "AXSecureTextField"
    }

    private func isActionable(element: AXUIElement, role: String, subrole: String) -> Bool {
        if Self.actionableRoles.contains(role) {
            return true
        }
        if subrole == "AXSearchField" || subrole == "AXSecureTextField" || subrole == "AXTabButton" {
            return true
        }
        if role == "AXCell" {
            return elementSupportsAction(element, action: kAXPressAction)
        }
        return false
    }

    private func elementSupportsAction(_ element: AXUIElement, action: String) -> Bool {
        var actionsRef: CFArray?
        let err = AXUIElementCopyActionNames(element, &actionsRef)
        guard err == .success, let actions = actionsRef as? [String] else {
            return false
        }
        return actions.contains(action)
    }

    private func copyMultiple(_ element: AXUIElement, attributes: CFArray) -> [AnyObject?] {
        let count = CFArrayGetCount(attributes)
        var valuesRef: CFArray?
        let err = AXUIElementCopyMultipleAttributeValues(
            element,
            attributes,
            AXCopyMultipleAttributeOptions(rawValue: 0),
            &valuesRef
        )
        guard err == .success, let cfValues = valuesRef else {
            return Array(repeating: nil, count: count)
        }

        let rawArray = cfValues as [AnyObject]
        var result: [AnyObject?] = []
        result.reserveCapacity(count)
        for i in 0 ..< count {
            if i < rawArray.count {
                let obj = rawArray[i]
                if isAXErrorValue(obj) {
                    result.append(nil)
                } else {
                    result.append(obj)
                }
            } else {
                result.append(nil)
            }
        }
        return result
    }

    private func isAXErrorValue(_ obj: AnyObject) -> Bool {
        guard CFGetTypeID(obj) == AXValueGetTypeID() else { return false }
        let axVal = unsafeDowncast(obj, to: AXValue.self)
        return AXValueGetType(axVal) == .axError
    }

    private func asAXUIElement(_ obj: AnyObject?) -> AXUIElement? {
        guard let obj, CFGetTypeID(obj) == AXUIElementGetTypeID() else { return nil }
        return unsafeDowncast(obj, to: AXUIElement.self)
    }

    private func asAXUIElementArray(_ obj: AnyObject?) -> [AXUIElement]? {
        guard let rawArray = obj as? [AnyObject] else { return nil }
        var out: [AXUIElement] = []
        out.reserveCapacity(rawArray.count)
        for item in rawArray {
            if CFGetTypeID(item) == AXUIElementGetTypeID() {
                out.append(unsafeDowncast(item, to: AXUIElement.self))
            }
        }
        return out
    }

    private func asString(_ obj: AnyObject?) -> String? {
        obj as? String
    }

    private func asCGPoint(_ obj: AnyObject?) -> CGPoint? {
        guard let obj, CFGetTypeID(obj) == AXValueGetTypeID() else { return nil }
        let axVal = unsafeDowncast(obj, to: AXValue.self)
        guard AXValueGetType(axVal) == .cgPoint else { return nil }
        var point = CGPoint.zero
        guard AXValueGetValue(axVal, .cgPoint, &point),
              point.x.isFinite,
              point.y.isFinite else {
            return nil
        }
        return point
    }

    private func asCGSize(_ obj: AnyObject?) -> CGSize? {
        guard let obj, CFGetTypeID(obj) == AXValueGetTypeID() else { return nil }
        let axVal = unsafeDowncast(obj, to: AXValue.self)
        guard AXValueGetType(axVal) == .cgSize else { return nil }
        var size = CGSize.zero
        guard AXValueGetValue(axVal, .cgSize, &size),
              size.width.isFinite,
              size.height.isFinite else {
            return nil
        }
        return size
    }

    private func firstLabel(
        title: String?,
        description: String?,
        help: String?,
        placeholder: String?
    ) -> String {
        for candidate in [title, description, help, placeholder] {
            if let candidate {
                let cleaned = cleanText(candidate)
                if !cleaned.isEmpty {
                    return cleaned
                }
            }
        }
        return ""
    }

    private func formatValue(_ obj: AnyObject?) -> String {
        guard let obj else { return "" }
        if let str = obj as? String {
            return cleanText(str)
        }
        if let num = obj as? NSNumber {
            if CFGetTypeID(num) == CFBooleanGetTypeID() {
                return num.boolValue ? "true" : "false"
            }
            return cleanText(num.stringValue)
        }
        return ""
    }

    private func cleanText(_ text: String) -> String {
        let collapsed = text
            .replacingOccurrences(of: "\r\n", with: " ")
            .replacingOccurrences(of: "\n", with: " ")
            .replacingOccurrences(of: "\r", with: " ")
            .trimmingCharacters(in: .whitespacesAndNewlines)
        if collapsed.count <= 60 {
            return collapsed
        }
        return String(collapsed.prefix(60))
    }
}
