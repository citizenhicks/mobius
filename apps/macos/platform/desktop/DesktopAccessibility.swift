import AppKit
@preconcurrency import ApplicationServices

extension DesktopRuntime {
    private static let walkAttributes: [String] = [
        kAXRoleAttribute, kAXSubroleAttribute, kAXTitleAttribute, kAXDescriptionAttribute,
        kAXPlaceholderValueAttribute, kAXValueAttribute, kAXHelpAttribute, kAXEnabledAttribute,
        kAXPositionAttribute, kAXSizeAttribute,
    ]

    private static let nonActionableRoles: Set<String> = [
        "AXStaticText", "AXImage", "AXGroup", "AXSplitter", "AXSeparator",
        "AXUnknown", "AXLayoutArea", "AXLayoutItem",
    ]

    private static let pressableCheckRoles: Set<String> = ["AXStaticText", "AXImage", "AXGroup"]

    private static let textualRoles: Set<String> = [
        "AXStaticText", "AXHeading", "AXTextField", "AXTextArea", "AXSearchField", "AXWindow",
        "AXLink", "AXCheckBox", "AXSwitch", "AXRadioButton", "AXPopUpButton", "AXComboBox",
        "AXMenuItem", "AXSecureTextField", "AXRow",
    ]

    private static let ignoredActions: Set<String> = [
        "AXShowMenu", "AXScrollToVisible", "AXShowDefaultUI", "AXShowAlternateUI", "AXRaise",
    ]

    private static let dialogRoles: Set<String> = ["AXSheet", "AXWindow", "AXGroup"]
    private static let dialogSubroles: Set<String> = [
        "AXDialog", "AXSystemDialog", "AXApplicationDialog", "AXApplicationAlertDialog",
    ]

    /// Compact outline of the app's usable elements, backed by an `AXObserver` cache and
    /// batched `AXUIElementCopyMultipleAttributeValues` IPC.
    func inspect(_ app: NSRunningApplication, query: String?, changes: Bool) async throws
        -> JSONValue
    {
        let pid = app.processIdentifier
        let walk = try await walkApplication(app, allowCache: true)
        elements.removeAll()
        snapshotCount += 1
        let snapshot = "s\(snapshotCount)"
        var numbered = walk.nodes
        for index in numbered.indices {
            let id = "\(snapshot):\(index + 1)"
            numbered[index].id = id
            if let axElement = numbered[index].element {
                elements[id] = Element(
                    value: axElement, pid: pid, role: numbered[index].role,
                    label: Self.elementLabel(axElement))
            }
        }
        let previous = outlines[pid]
        outlines[pid] = numbered.map(\.outlineText)
        var result: [String: JSONValue] = [
            "pid": .integer(Int64(pid)),
            "name": .string(app.localizedName ?? "Application"),
            "snapshot": .string(snapshot),
            "truncated": .bool(walk.truncated),
            "cached": .bool(walk.cached),
        ]
        if changes, let previous {
            result["changes"] = .string(DesktopSemantics.diffOutline(from: previous, to: numbered))
        } else {
            result["tree"] = .string(DesktopSemantics.formatOutline(numbered, query: query))
        }
        return .object(result)
    }

    func walkApplication(
        _ app: NSRunningApplication, allowCache: Bool
    ) async throws -> (nodes: [DesktopNode], truncated: Bool, cached: Bool) {
        try requireTargetAccess(app.bundleIdentifier)
        let pid = app.processIdentifier
        if allowCache, let cached = observer.freshWalk(for: pid) {
            return (cached.nodes, cached.truncated, true)
        }
        let root = AXUIElementCreateApplication(pid)
        AXUIElementSetMessagingTimeout(root, 0.15)
        let wokeWeb = observer.wakeWebAccessibilityIfNeeded(for: app, root: root)
        let notificationsBefore = observer.notificationCount
        var walked = try await performAXWalk(root: root, pid: pid)
        if wokeWeb, walked.webArea == nil {
            let deadline = ContinuousClock.now.advanced(by: .seconds(2))
            var previousCount = walked.nodes.count
            while ContinuousClock.now < deadline {
                try await Task.sleep(for: .milliseconds(70))
                try requireControl()
                walked = try await performAXWalk(root: root, pid: pid)
                if walked.webArea != nil && walked.nodes.count == previousCount { break }
                previousCount = walked.nodes.count
            }
        }
        try requireTargetAccess(app.bundleIdentifier)
        observer.storeWalk(
            DesktopObserver.CachedWalk(
                pid: pid, nodes: walked.nodes, truncated: walked.truncated,
                webArea: walked.webArea, capturedAt: .now),
            notificationsBefore: notificationsBefore)
        return (walked.nodes, walked.truncated, false)
    }

    private func performAXWalk(
        root: AXUIElement, pid: pid_t
    ) async throws -> (nodes: [DesktopNode], truncated: Bool, webArea: AXUIElement?) {
        let deadline = ContinuousClock.now.advanced(by: .seconds(1.5))
        var nodes: [DesktopNode] = []
        var webArea: AXUIElement?
        var truncated = false
        var visited = 0
        var yieldCounter = 0

        func visit(
            _ element: AXUIElement, depth: Int, siblings: ArraySlice<AXUIElement>,
            dialog: String?
        ) async throws {
            if nodes.count >= 300 || visited >= 1500 || depth > 14 || ContinuousClock.now >= deadline
            {
                truncated = true
                return
            }
            visited += 1
            yieldCounter += 1
            if yieldCounter >= 24 {
                yieldCounter = 0
                await Task.yield()
                try requireControl()
            }
            AXUIElementSetMessagingTimeout(element, 0.05)
            guard let role: String = Self.attribute(element, kAXRoleAttribute) else { return }
            if role == "AXMenuBar" { return }
            if role == "AXWebArea", webArea == nil { webArea = element }
            let currentDialog = Self.dialogText(element, role: role) ?? dialog

            let skipAttrs =
                Self.nonActionableRoles.contains(role)
                && !(Self.pressableCheckRoles.contains(role) && Self.supportsPress(element))
            if !skipAttrs {
                if let node = Self.readNode(
                    element, role: role, depth: depth, siblings: siblings, dialog: currentDialog)
                {
                    nodes.append(node)
                }
            }
            let kids = Self.children(of: element, role: role)
            for (index, child) in kids.enumerated() {
                if nodes.count >= 300 || ContinuousClock.now >= deadline {
                    truncated = true
                    return
                }
                try await visit(
                    child, depth: depth + 1, siblings: kids[..<index], dialog: currentDialog)
            }
        }

        for window in Self.walkRoots(of: root) {
            try await visit(window, depth: 0, siblings: [], dialog: nil)
        }
        return (nodes, truncated, webArea)
    }

    private static func walkRoots(of root: AXUIElement) -> [AXUIElement] {
        // Start from focused window (or top windows) rather than scanning menu bar / hidden roots.
        if let focused: AXUIElement = attribute(root, kAXFocusedWindowAttribute) {
            return [focused]
        }
        if let windows: [AXUIElement] = attribute(root, kAXWindowsAttribute), !windows.isEmpty {
            return Array(windows.prefix(3))
        }
        return [root]
    }

    private static func children(of element: AXUIElement, role: String) -> [AXUIElement] {
        // Closed menus report 0x0 size; skipping them avoids offscreen phantom items.
        if role == "AXMenu", let size = axSize(attribute(element, kAXSizeAttribute)),
            size.width <= 0 || size.height <= 0
        {
            return []
        }
        // Tables and outlines expose only on-screen rows via AXVisibleRows.
        if (role == "AXTable" || role == "AXOutline"),
            let visible: [AXUIElement] = attribute(element, kAXVisibleRowsAttribute),
            !visible.isEmpty
        {
            return visible
        }
        guard var kids: [AXUIElement] = attribute(element, kAXChildrenAttribute), !kids.isEmpty
        else { return [] }
        // Prioritize toolbars before deep content so primary commands survive truncation.
        if role == "AXWindow" {
            let toolbars = kids.filter { (attribute($0, kAXRoleAttribute) as String?) == "AXToolbar" }
            if !toolbars.isEmpty {
                let rest = kids.filter { child in !toolbars.contains { CFEqual($0, child) } }
                kids = toolbars + rest
            }
        }
        return kids
    }

    private static func readNode(
        _ element: AXUIElement, role: String, depth: Int, siblings: ArraySlice<AXUIElement>,
        dialog: String?
    ) -> DesktopNode? {
        let attrs = copyAttributes(element, walkAttributes)
        let subrole = attrs[kAXSubroleAttribute] as? String
        let secure = role == "AXSecureTextField" || subrole == "AXSecureTextField"
        let actions = actionNames(element)
        var label = firstText(
            attrs, keys: [kAXTitleAttribute, kAXDescriptionAttribute, kAXPlaceholderValueAttribute])
        if label == nil, role == "AXRow" { label = synthesizeRowLabel(element) }
        if label == nil, role == "AXCheckBox" || role == "AXSwitch" {
            label = synthesizeFormSwitchLabel(element, attrs: attrs, siblings: siblings)
        }
        if label == nil { label = firstText(attrs, keys: [kAXHelpAttribute]) }
        if label == nil, secure { label = "Password" }

        var value: String? = nil
        if !secure, let text = attrs[kAXValueAttribute] as? String, !text.isEmpty {
            value = String(text.prefix(200))
        }
        let toggle = switchState(role: role, subrole: subrole, raw: attrs[kAXValueAttribute])
        guard
            !actions.isEmpty || toggle != nil
                || (textualRoles.contains(role) && (label != nil || value != nil))
        else { return nil }

        let frame = frameRect(position: attrs[kAXPositionAttribute], size: attrs[kAXSizeAttribute])
        if let frame, (frame.width <= 0 || frame.height <= 0) { return nil }
        let enabled = (attrs[kAXEnabledAttribute] as? NSNumber)?.boolValue ?? true
        return DesktopNode(
            id: "", role: role, subrole: subrole, label: label ?? "", value: value,
            enabled: enabled, toggle: toggle, depth: depth, frame: frame, actions: actions,
            dialog: dialog, element: element)
    }

    private static func copyAttributes(_ element: AXUIElement, _ names: [String]) -> [String: CFTypeRef] {
        var out: CFArray?
        let status = AXUIElementCopyMultipleAttributeValues(
            element, names as CFArray, AXCopyMultipleAttributeOptions(), &out)
        guard status == .success, let values = out as? [CFTypeRef], values.count == names.count
        else {
            var fallback: [String: CFTypeRef] = [:]
            for name in names {
                if let value: CFTypeRef = attribute(element, name) { fallback[name] = value }
            }
            return fallback
        }
        var result: [String: CFTypeRef] = [:]
        for (name, value) in zip(names, values) {
            if CFGetTypeID(value) == AXValueGetTypeID(),
                AXValueGetType(value as! AXValue) == .axError
            {
                continue
            }
            if CFGetTypeID(value) == CFNullGetTypeID() { continue }
            result[name] = value
        }
        return result
    }

    private static func actionNames(_ element: AXUIElement) -> [String] {
        var names: CFArray?
        guard AXUIElementCopyActionNames(element, &names) == .success,
            let list = names as? [String]
        else { return [] }
        return list.filter { !ignoredActions.contains($0) && $0.hasPrefix("AX") }
            .map { String($0.dropFirst(2)).lowercased() }
    }

    private static func supportsPress(_ element: AXUIElement) -> Bool {
        var names: CFArray?
        guard AXUIElementCopyActionNames(element, &names) == .success,
            let list = names as? [String]
        else { return false }
        return list.contains(kAXPressAction as String)
    }

    private static func firstText(_ attrs: [String: CFTypeRef], keys: [String]) -> String? {
        for key in keys {
            if let text = attrs[key] as? String {
                let cleaned = text.trimmingCharacters(in: .whitespacesAndNewlines)
                if !cleaned.isEmpty { return cleaned }
            }
        }
        return nil
    }

    private static func switchState(role: String, subrole: String?, raw: CFTypeRef?) -> Bool? {
        guard ["AXCheckBox", "AXSwitch", "AXRadioButton"].contains(role),
            subrole != "AXSegment", subrole != "AXTabButton",
            let number = raw as? NSNumber
        else { return nil }
        switch number.intValue {
        case 0: return false
        case 1: return true
        default: return nil
        }
    }

    private static func synthesizeRowLabel(_ row: AXUIElement) -> String? {
        var texts: [String] = []
        var queue = [row]
        var reads = 0
        while !queue.isEmpty, texts.count < 2, reads < 8 {
            let current = queue.removeFirst()
            reads += 1
            let attrs = copyAttributes(current, [kAXRoleAttribute, kAXValueAttribute, kAXChildrenAttribute])
            if (attrs[kAXRoleAttribute] as? String) == "AXStaticText",
                let text = firstText(attrs, keys: [kAXValueAttribute])
            {
                texts.append(text)
            } else if let kids = attrs[kAXChildrenAttribute] as? [AXUIElement] {
                queue.append(contentsOf: kids)
            }
        }
        return texts.isEmpty ? nil : String(texts.joined(separator: ", ").prefix(80))
    }

    private static func synthesizeFormSwitchLabel(
        _ element: AXUIElement, attrs: [String: CFTypeRef], siblings: ArraySlice<AXUIElement>
    ) -> String? {
        guard let frame = frameRect(position: attrs[kAXPositionAttribute], size: attrs[kAXSizeAttribute])
        else { return nil }
        var best: (text: String, dy: CGFloat)?
        for sibling in siblings.suffix(4) {
            let sAttrs = copyAttributes(
                sibling, [kAXRoleAttribute, kAXValueAttribute, kAXPositionAttribute, kAXSizeAttribute])
            guard (sAttrs[kAXRoleAttribute] as? String) == "AXStaticText",
                let text = firstText(sAttrs, keys: [kAXValueAttribute]),
                let sFrame = frameRect(
                    position: sAttrs[kAXPositionAttribute], size: sAttrs[kAXSizeAttribute]),
                sFrame.minX < frame.minX
            else { continue }
            let dy = abs(sFrame.minY - frame.minY)
            if dy <= max(6, frame.height / 2), best.map({ dy < $0.dy }) ?? true {
                best = (text, dy)
            }
        }
        return best?.text
    }

    private static func dialogText(_ element: AXUIElement, role: String) -> String? {
        guard dialogRoles.contains(role) else { return nil }
        if role != "AXSheet" {
            guard let subrole: String = attribute(element, kAXSubroleAttribute),
                dialogSubroles.contains(subrole)
            else { return nil }
        }
        var texts: [String] = []
        var queue = [element]
        var reads = 0
        while !queue.isEmpty, reads < 30 {
            let next = queue.removeFirst()
            reads += 1
            let attrs = copyAttributes(
                next,
                [kAXRoleAttribute, kAXTitleAttribute, kAXValueAttribute, kAXDescriptionAttribute,
                 kAXChildrenAttribute])
            let nextRole = (attrs[kAXRoleAttribute] as? String) ?? ""
            if nextRole == "AXStaticText" || nextRole == "AXHeading" || reads == 1,
                let text = firstText(
                    attrs, keys: [kAXValueAttribute, kAXTitleAttribute, kAXDescriptionAttribute])
            {
                texts.append(text)
            }
            if let kids = attrs[kAXChildrenAttribute] as? [AXUIElement],
                !["AXTable", "AXOutline", "AXTextArea", "AXTextField"].contains(nextRole)
            {
                queue.append(contentsOf: kids)
            }
        }
        let joined = texts.joined(separator: " ")
        return joined.isEmpty ? nil : String(joined.prefix(400))
    }

    /// Unminimizes all windows of `pid` so `activate` / `openApp` surfaces them reliably.
    func unminimizeWindows(pid: pid_t) {
        let root = AXUIElementCreateApplication(pid)
        AXUIElementSetMessagingTimeout(root, 0.1)
        guard let windows: [AXUIElement] = Self.attribute(root, kAXWindowsAttribute) else { return }
        for window in windows {
            if let minimized: Bool = Self.attribute(window, kAXMinimizedAttribute), minimized {
                _ = AXUIElementSetAttributeValue(
                    window, kAXMinimizedAttribute as CFString, kCFBooleanFalse)
            }
        }
    }

    func accessibilityAction(_ request: JSONValue, action: String) async throws -> JSONValue {
        try fields(request, allowed: action == "press" ? ["elementId"] : ["elementId", "text"])
        let id = try request.requiredString("elementId")
        guard let element = elements[id],
            let app = NSRunningApplication(processIdentifier: element.pid), !app.isTerminated,
            Self.attribute(element.value, kAXRoleAttribute) as String? == element.role,
            Self.elementLabel(element.value) == element.label
        else {
            throw DesktopError("This UI observation is stale. Inspect the app again before acting.")
        }
        try requireNoProtectedSystemInput(for: app.processIdentifier, isTyping: action == "set_value")
        observer.observe(pid: app.processIdentifier)
        lastActionNotifications = observer.notificationCount
        let result: AXError
        if action == "set_value" {
            let text = try request.requiredString("text")
            guard text.utf8.count <= 16_000 else {
                throw DesktopError("Text exceeds the desktop input limit.")
            }
            var settable = DarwinBoolean(false)
            guard
                AXUIElementIsAttributeSettable(
                    element.value, kAXValueAttribute as CFString, &settable) == .success,
                settable.boolValue
            else { throw DesktopError("This control does not accept a text value.") }
            moveCursor(to: element.value)
            clearObservations()
            result = AXUIElementSetAttributeValue(
                element.value, kAXValueAttribute as CFString, text as CFTypeRef)
            if result == .success, element.role != "AXSecureTextField" {
                let landed = await Self.valueLanded(text, in: element.value)
                if !landed {
                    throw DesktopError(
                        "The control reported success but ignored AXValue; use desktop.typeText instead."
                    )
                }
            }
        } else {
            moveCursor(to: element.value)
            clearObservations()
            result = AXUIElementPerformAction(element.value, kAXPressAction as CFString)
        }
        // Modal-opening buttons frequently return `.cannotComplete` after delivering the press.
        guard result == .success || (action == "press" && result == .cannotComplete) else {
            throw DesktopError(
                "The app reported accessibility error \(result.rawValue). Inspect its state before continuing; the action may have completed."
            )
        }
        lastActionTarget = (app, nil)
        return .bool(true)
    }

    // MARK: - Semantic auto-waiting actions (Refactor 1 + Refactor 4)

    func semanticAction(_ request: JSONValue, action: String) async throws -> JSONValue {
        switch action {
        case "click_element": return try await semanticClickElement(request)
        case "fill": return try await semanticFill(request)
        case "wait_for": return try await semanticWaitFor(request)
        case "set_toggle": return try await semanticSetToggle(request)
        case "locate": return try await semanticLocate(request)
        default: throw DesktopError("Unknown desktop action.")
        }
    }

    private func semanticClickElement(_ request: JSONValue) async throws -> JSONValue {
        try fields(request, allowed: ["pid", "query", "role", "near", "timeoutMs", "visual"])
        let app = try application(request)
        try await authorize(pid: app.processIdentifier)
        try requireControl()
        try requireNoProtectedSystemInput(for: app.processIdentifier, isTyping: false)
        let query = try request.requiredString("query")
        let role = request["role"]?.stringValue
        let near = request["near"]?.stringValue
        let visual = request["visual"] == .bool(true)
        let timeoutMs = min(max(request["timeoutMs"]?.intValue ?? 0, 0), 10_000)
        let deadline = ContinuousClock.now.advanced(by: .milliseconds(timeoutMs))

        while true {
            try requireControl()
            let walk = try await walkApplication(app, allowCache: false)
            let match = await grounder.locate(
                query: query, role: role, near: near, nodes: walk.nodes,
                allowVisual: visual && ContinuousClock.now >= deadline,
                capture: { [weak self] in
                    guard let self else { throw DesktopError("Desktop runtime unavailable.") }
                    let displayID = CGMainDisplayID()
                    let bounds = CGDisplayBounds(displayID)
                    let fitted = Self.fittedScreenshotSize(
                        width: Int(bounds.width), height: Int(bounds.height))
                    let (img, png) = try await self.image(
                        of: displayID, app: app, region: nil, size: fitted)
                    return (img, png, bounds)
                })
            if let match {
                return try await activateMatch(match, in: app)
            }
            if ContinuousClock.now >= deadline {
                throw DesktopError("No UI element matched \"\(query)\" in \(app.localizedName ?? "app").")
            }
            try await Task.sleep(for: .milliseconds(60))
        }
    }

    private func activateMatch(
        _ match: DesktopLocalGrounder.GroundedMatch, in app: NSRunningApplication
    ) async throws -> JSONValue {
        try requireTargetAccess(app.bundleIdentifier)
        observer.observe(pid: app.processIdentifier)
        lastActionNotifications = observer.notificationCount
        switch match {
        case .ax(let node, let source):
            if let axElement = node.element, Self.supportsPress(axElement) {
                moveCursor(to: axElement)
                clearObservations()
                let status = AXUIElementPerformAction(axElement, kAXPressAction as CFString)
                if status == .success || status == .cannotComplete {
                    lastActionTarget = (app, nil)
                    return .object([
                        "clicked": .bool(true), "label": .string(node.label),
                        "role": .string(node.role), "via": .string("ax"),
                        "source": .string(source),
                    ])
                }
            }
            guard let point = node.center else {
                throw DesktopError("Matched element \"\(node.label)\" has no clickable position.")
            }
            try await clickAppPoint(point, in: app)
            return .object([
                "clicked": .bool(true), "label": .string(node.label),
                "role": .string(node.role), "via": .string("pointer"),
                "source": .string(source),
            ])
        case .point(let point, let label, let source):
            try await clickAppPoint(point, in: app)
            return .object([
                "clicked": .bool(true), "label": .string(label),
                "via": .string("pointer"), "source": .string(source),
            ])
        }
    }

    private func semanticFill(_ request: JSONValue) async throws -> JSONValue {
        try fields(request, allowed: ["pid", "field", "text", "submit", "timeoutMs"])
        let app = try application(request)
        try await authorize(pid: app.processIdentifier)
        try requireControl()
        try requireNoProtectedSystemInput(for: app.processIdentifier, isTyping: true)
        let fieldQuery = try request.requiredString("field")
        let text = try request.requiredString("text")
        guard text.utf8.count <= 16_000 else {
            throw DesktopError("Text exceeds the desktop input limit.")
        }
        let submit = request["submit"] == .bool(true)
        let timeoutMs = min(max(request["timeoutMs"]?.intValue ?? 0, 0), 10_000)
        let target = try await waitForField(in: app, query: fieldQuery, timeoutMs: timeoutMs)
        try requireTargetAccess(app.bundleIdentifier)
        observer.observe(pid: app.processIdentifier)
        lastActionNotifications = observer.notificationCount
        var wroteViaAX = false
        if let axElement = target.element {
            _ = AXUIElementSetAttributeValue(
                axElement, kAXFocusedAttribute as CFString, kCFBooleanTrue)
            moveCursor(to: axElement)
            clearObservations()
            if AXUIElementSetAttributeValue(
                axElement, kAXValueAttribute as CFString, text as CFTypeRef) == .success,
                await Self.valueLanded(text, in: axElement)
            {
                wroteViaAX = true
            }
        }
        if !wroteViaAX {
            if let center = target.center {
                try await clickAppPoint(center, in: app)
            }
            _ = try await keyboardAction(
                .object([
                    "action": .string("type_text"),
                    "pid": .integer(Int64(app.processIdentifier)),
                    "text": .string(text),
                ]), action: "type_text")
        }
        if submit {
            _ = try await keyboardAction(
                .object([
                    "action": .string("press_key"),
                    "pid": .integer(Int64(app.processIdentifier)),
                    "key": .string("return"),
                    "modifiers": .array([]),
                ]), action: "press_key")
        }
        lastActionTarget = (app, nil)
        return .object([
            "filled": .bool(true), "label": .string(target.label),
            "submitted": .bool(submit), "via": .string(wroteViaAX ? "ax" : "keyboard"),
        ])
    }

    private func waitForField(
        in app: NSRunningApplication, query: String, timeoutMs: Int
    ) async throws -> DesktopNode {
        let deadline = ContinuousClock.now.advanced(by: .milliseconds(timeoutMs))
        while true {
            try requireControl()
            let walk = try await walkApplication(app, allowCache: false)
            if let index = DesktopSemantics.selectField(walk.nodes, query: query) {
                return walk.nodes[index]
            }
            if ContinuousClock.now >= deadline {
                throw DesktopError("No text field matched \"\(query)\".")
            }
            try await Task.sleep(for: .milliseconds(60))
        }
    }

    private func semanticWaitFor(_ request: JSONValue) async throws -> JSONValue {
        try fields(request, allowed: ["pid", "text", "gone", "role", "timeoutMs"])
        let app = try application(request)
        try await authorize(pid: app.processIdentifier)
        let text = request["text"]?.stringValue
        let gone = request["gone"]?.stringValue
        guard text != nil || gone != nil else {
            throw DesktopError("waitFor requires `text` or `gone`.")
        }
        let role = request["role"]?.stringValue
        let timeoutMs = min(max(request["timeoutMs"]?.intValue ?? 3_000, 100), 30_000)
        let started = ContinuousClock.now
        let deadline = started.advanced(by: .milliseconds(timeoutMs))
        while true {
            try requireControl()
            let walk = try await walkApplication(app, allowCache: false)
            let hasText = text.map {
                !DesktopSemantics.rankNodes(
                    walk.nodes, query: $0, role: role, includeDisabled: true
                ).isEmpty
            } ?? true
            let isGone = gone.map {
                DesktopSemantics.rankNodes(
                    walk.nodes, query: $0, role: role, includeDisabled: true
                ).isEmpty
            } ?? true
            if hasText && isGone {
                let elapsed = started.duration(to: .now)
                let ms = Int64(elapsed.components.seconds * 1000)
                    + Int64(elapsed.components.attoseconds / 1_000_000_000_000_000)
                return .object([
                    "matched": .bool(true), "pid": .integer(Int64(app.processIdentifier)),
                    "elapsedMs": .integer(ms),
                ])
            }
            if ContinuousClock.now >= deadline {
                throw DesktopError("waitFor condition timed out in \(app.localizedName ?? "app").")
            }
            try await Task.sleep(for: .milliseconds(60))
        }
    }

    private func semanticSetToggle(_ request: JSONValue) async throws -> JSONValue {
        try fields(request, allowed: ["pid", "label", "on", "near", "timeoutMs"])
        let app = try application(request)
        try await authorize(pid: app.processIdentifier)
        try requireControl()
        try requireNoProtectedSystemInput(for: app.processIdentifier, isTyping: false)
        let label = try request.requiredString("label")
        guard case .bool(let desired) = request["on"] else {
            throw DesktopError("setToggle requires a boolean `on` state.")
        }
        let near = request["near"]?.stringValue
        let timeoutMs = min(max(request["timeoutMs"]?.intValue ?? 0, 0), 10_000)
        let deadline = ContinuousClock.now.advanced(by: .milliseconds(timeoutMs))

        while true {
            try requireControl()
            let walk = try await walkApplication(app, allowCache: false)
            let toggles = walk.nodes.filter(\.isToggle)
            let ranked = DesktopSemantics.rankNodes(toggles, query: label)
            if let first = ranked.first,
                case .unique(let resolved) = DesktopSemantics.settleTwin(
                    toggles, picked: first.index, near: near)
            {
                let node = toggles[resolved]
                if node.toggle == desired {
                    return .object([
                        "changed": .bool(false), "on": .bool(desired),
                        "label": .string(node.label),
                    ])
                }
                _ = try await activateMatch(.ax(node, source: "ax_rule"), in: app)
                return .object([
                    "changed": .bool(true), "on": .bool(desired),
                    "label": .string(node.label),
                ])
            }
            if ContinuousClock.now >= deadline {
                throw DesktopError("No switch or checkbox matched \"\(label)\".")
            }
            try await Task.sleep(for: .milliseconds(60))
        }
    }

    private func semanticLocate(_ request: JSONValue) async throws -> JSONValue {
        try fields(request, allowed: ["pid", "query", "role", "near", "visual"])
        let app = try application(request)
        try await authorize(pid: app.processIdentifier)
        try requireControl()
        let query = try request.requiredString("query")
        let role = request["role"]?.stringValue
        let near = request["near"]?.stringValue
        let visual = request["visual"] != .bool(false)
        let walk = try await walkApplication(app, allowCache: true)
        let match = await grounder.locate(
            query: query, role: role, near: near, nodes: walk.nodes, allowVisual: visual,
            capture: { [weak self] in
                guard let self else { throw DesktopError("Desktop runtime unavailable.") }
                let displayID = CGMainDisplayID()
                let bounds = CGDisplayBounds(displayID)
                let fitted = Self.fittedScreenshotSize(
                    width: Int(bounds.width), height: Int(bounds.height))
                let (img, png) = try await self.image(
                    of: displayID, app: app, region: nil, size: fitted)
                return (img, png, bounds)
            })
        guard let match else {
            return .object(["found": .bool(false), "query": .string(query)])
        }
        switch match {
        case .ax(let node, let source):
            var result: [String: JSONValue] = [
                "found": .bool(true), "source": .string(source),
                "role": .string(node.role), "label": .string(node.label),
            ]
            if let frame = node.frame { result["bounds"] = Self.frame(frame) }
            if let toggle = node.toggle { result["on"] = .bool(toggle) }
            return .object(result)
        case .point(let point, let label, let source):
            return .object([
                "found": .bool(true), "source": .string(source), "label": .string(label),
                "point": .object(["x": .number(point.x), "y": .number(point.y)]),
            ])
        }
    }

    /// Verifies that an AX write landed; Safari/WebKit often returns `.success` without updating.
    static func valueLanded(_ expected: String, in element: AXUIElement) async -> Bool {
        for attempt in 0..<4 {
            if attempt > 0 { try? await Task.sleep(for: .milliseconds(30)) }
            guard let current: String = attribute(element, kAXValueAttribute) else { return true }
            if current.contains(expected) { return true }
        }
        return false
    }

    func moveCursor(to element: AXUIElement) {
        AXUIElementSetMessagingTimeout(element, 0.05)
        guard
            let point = Self.elementCenter(
                position: Self.attribute(element, kAXPositionAttribute),
                size: Self.attribute(element, kAXSizeAttribute))
        else { return }
        moveCursor(to: point)
    }

    func moveCursorToFocus(in app: NSRunningApplication) {
        let root = AXUIElementCreateApplication(app.processIdentifier)
        AXUIElementSetMessagingTimeout(root, 0.05)
        if let focused: AXUIElement = Self.attribute(root, kAXFocusedUIElementAttribute) {
            moveCursor(to: focused)
        }
    }

    static func frameRect(position: CFTypeRef?, size: CFTypeRef?) -> CGRect? {
        guard let origin = axPoint(position), let dims = axSize(size),
            origin.x.isFinite, origin.y.isFinite,
            dims.width.isFinite, dims.height.isFinite
        else { return nil }
        return CGRect(origin: origin, size: dims)
    }

    private static func axPoint(_ raw: CFTypeRef?) -> CGPoint? {
        guard let raw, CFGetTypeID(raw) == AXValueGetTypeID() else { return nil }
        let value = raw as! AXValue
        guard AXValueGetType(value) == .cgPoint else { return nil }
        var point = CGPoint.zero
        return AXValueGetValue(value, .cgPoint, &point) ? point : nil
    }

    private static func axSize(_ raw: CFTypeRef?) -> CGSize? {
        guard let raw, CFGetTypeID(raw) == AXValueGetTypeID() else { return nil }
        let value = raw as! AXValue
        guard AXValueGetType(value) == .cgSize else { return nil }
        var size = CGSize.zero
        return AXValueGetValue(value, .cgSize, &size) ? size : nil
    }

    static func elementCenter(position: AXValue?, size: AXValue?) -> CGPoint? {
        guard let rect = frameRect(position: position, size: size),
            rect.width > 0, rect.height > 0
        else { return nil }
        return CGPoint(x: rect.midX, y: rect.midY)
    }

    static func attribute<T>(_ element: AXUIElement, _ name: String) -> T? {
        var value: CFTypeRef?
        guard AXUIElementCopyAttributeValue(element, name as CFString, &value) == .success else {
            return nil
        }
        return value as? T
    }

    static func elementLabel(_ element: AXUIElement) -> String {
        let title: String? = attribute(element, kAXTitleAttribute)
        let description: String? = attribute(element, kAXDescriptionAttribute)
        let identifier: String? = attribute(element, kAXIdentifierAttribute)
        return String(
            [title, description, identifier].compactMap { $0 }.filter { !$0.isEmpty }.joined(
                separator: " · "
            ).prefix(1000))
    }
}
