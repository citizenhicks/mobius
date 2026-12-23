import AppKit
import ApplicationServices
import Testing

@testable import MobiusNative

@Suite(.serialized)
@MainActor
struct DesktopRuntimeTests {
    private func isolatedDefaults() -> UserDefaults {
        UserDefaults(suiteName: "desktop-runtime-tests-\(UUID().uuidString)")!
    }

    @Test(arguments: [true, false])
    func permissionsAreRequestedOneAtATimeAndControlResumesAfterRevocation(
        revokeAccessibility: Bool
    ) throws {
        let defaults = isolatedDefaults()
        var permissions = (accessibility: false, screenRecording: false)
        var prompts: [(DesktopPermission, Bool)] = []
        let runtime = DesktopRuntime(
            defaults: defaults, readPermissions: { permissions },
            present: { prompts.append(($0, $1)) })
        var messages: [GatewayRequest] = []
        runtime.connected { messages.append($0) }
        defer { runtime.disconnected() }
        runtime.enabled = true
        #expect(prompts.map(\.0) == [.accessibility] && prompts[0].1)
        #expect(runtime.reason?.contains("Waiting for System & App Protection Override") == true)
        #expect(messages.isEmpty)
        permissions.accessibility = true
        runtime.refreshPermissions()
        #expect(prompts.map(\.0) == [.accessibility, .screenRecording] && messages.isEmpty)
        #expect(runtime.reason?.contains("quit and reopen") == true)
        permissions.screenRecording = true
        runtime.refreshPermissions()
        #expect(messages.count == 1 && messages.last?.body["enabled"] == .bool(true))
        try runtime.receive(registrationReply("accepted", to: messages[0]))
        #expect(runtime.isRegistered && runtime.reason == nil)
        try runtime.receive(desktopRequest())
        runtime.screenshots["screen"] = desktopScreenshot()
        if revokeAccessibility {
            permissions.accessibility = false
        } else {
            permissions.screenRecording = false
        }
        runtime.refreshPermissions()
        #expect(runtime.enabled && !runtime.isRegistered && !runtime.isActive)
        #expect(runtime.screenshots.isEmpty)
        #expect(messages.count == 2 && messages.last?.body["enabled"] == .bool(false))
        permissions = (true, true)
        runtime.refreshPermissions()
        #expect(messages.count == 3 && messages.last?.body["enabled"] == .bool(true))
        runtime.request(.accessibility)
        #expect(prompts.last.map { $0.0 == .accessibility && !$0.1 } == true)
        let relaunched = DesktopRuntime(
            defaults: defaults, readPermissions: { permissions }, present: { _, _ in })
        #expect(relaunched.enabled && relaunched.wasRequested(.screenRecording))
    }

    @Test func registrationRejectAndStaleRepliesDoNotRepublishOrClaimReadiness() throws {
        let runtime = DesktopRuntime(
            defaults: isolatedDefaults(), readPermissions: { (true, true) }, present: { _, _ in })
        var messages: [GatewayRequest] = []
        runtime.enabled = true
        runtime.connected { messages.append($0) }
        defer { runtime.disconnected() }
        #expect(messages.count == 1)
        try runtime.receive(registrationReply("rejected", to: messages[0]))
        runtime.refreshPermissions()
        #expect(runtime.enabled && !runtime.isRegistered && messages.count == 1)
        #expect(runtime.reason == "Rejected")
        try runtime.receive(registrationReply("accepted", to: messages[0]))
        #expect(!runtime.isRegistered)
        runtime.enabled = false
        runtime.enabled = true
        #expect(messages.count == 2)
        runtime.disconnected()
        runtime.connected { messages.append($0) }
        #expect(messages.count == 3)
        #expect(
            DesktopRuntime.rejectionReason("only the local Mac app can host desktop control")
                == "Computer control works only with the gateway running on this Mac.")
    }

    private func registrationReply(_ type: String, to request: GatewayRequest) throws
        -> GatewayEnvelope
    {
        try GatewayRequest(
            type,
            ["requestId": try #require(request.body["requestId"]), "message": .string("Rejected")]
        ).body.decode(GatewayEnvelope.self)
    }

    @Test func appsAreAskedOnceAndSystemAppsAreNeverControlled() async throws {
        var asked: [String] = []
        let runtime = DesktopRuntime(
            defaults: isolatedDefaults(), readPermissions: { (true, true) }, present: { _, _ in },
            askToUse: { name in
                asked.append(name)
                switch name {
                case "Safari": return .once
                case "kitty": return .always
                default: return .deny
                }
            })
        try await runtime.authorize(bundle: "com.apple.Safari", name: "Safari")
        try await runtime.authorize(bundle: "com.apple.Safari", name: "Safari")
        #expect(asked == ["Safari"], "once lasts for the chat")
        try await runtime.authorize(bundle: "net.kovidgoyal.kitty", name: "kitty")
        await #expect(throws: DesktopError.self) {
            try await runtime.authorize(bundle: "com.apple.mail", name: "Mail")
        }
        await #expect(throws: DesktopError.self) {
            try await runtime.authorize(bundle: "com.apple.mail", name: "Mail")
        }
        await #expect(throws: DesktopError.self) {
            try await runtime.authorize(bundle: "com.apple.systempreferences", name: "Settings")
        }
        #expect(asked == ["Safari", "kitty", "Mail"])
        #expect(runtime.appChoiceSummary == "Always: kitty · Not allowed: Mail")
        runtime.forgetAppChoices()
        #expect(runtime.appChoiceSummary == nil)
    }

    @Test func macOSAccessIsCheckedPerTargetWithoutChangingBotConsent() throws {
        var allowed: Set<String> = ["com.apple.Safari"]
        let runtime = DesktopRuntime(
            defaults: isolatedDefaults(), readPermissions: { (true, true) },
            canControl: { allowed.contains($0) }, present: { _, _ in Issue.record("Unexpected prompt") },
            askToUse: { _ in Issue.record("Unexpected bot approval"); return .deny })
        runtime.onceApps = ["com.apple.mail"]
        #expect(runtime.hasPermissions && runtime.statusBits & 64 == 0)
        try runtime.requireTargetAccess("com.apple.Safari")
        #expect(throws: DesktopError.self) { try runtime.requireTargetAccess("com.apple.mail") }
        #expect(throws: DesktopError.self) { try runtime.requireTargetAccess(nil) }
        #expect(throws: DesktopError.self) { try runtime.requirePointerAccess(nil) }
        allowed = ["com.apple.mail"]
        #expect(throws: DesktopError.self) { try runtime.requireTargetAccess("com.apple.Safari") }
        try runtime.requireTargetAccess("com.apple.mail")
        #expect(runtime.onceApps == ["com.apple.mail"] && runtime.appChoices.isEmpty)
        allowed.insert(kAXTrustedCheckTargetAllApplications as String)
        runtime.refreshPermissions()
        #expect(runtime.statusBits & 64 != 0)
        try runtime.requirePointerAccess(nil)
    }

    @Test(.enabled("Requires an available GUI app") {
        await DesktopRuntimeTests.runningCaptureApp() != nil
    })
    func deniedTargetStopsBeforeBotApprovalAndBlocksRetainedScreenshots() async throws {
        let app = try #require(Self.runningCaptureApp())
        let bundle = try #require(app.bundleIdentifier)
        var allowed = false
        var prompts = 0
        let runtime = DesktopRuntime(
            defaults: isolatedDefaults(), readPermissions: { (true, true) },
            canControl: { allowed && $0 == bundle }, present: { _, _ in Issue.record("Unexpected prompt") },
            askToUse: { _ in prompts += 1; return .once })
        let request = JSONValue.object(["pid": .integer(Int64(app.processIdentifier))])
        await #expect(throws: DesktopError.self) { _ = try await runtime.screenshotTarget(request) }
        #expect(prompts == 0)
        allowed = true
        _ = try await runtime.screenshotTarget(request)
        #expect(prompts == 1)
        runtime.lastActionTarget = (app, nil)
        allowed = false
        await #expect(throws: DesktopError.self) {
            _ = try await runtime.screenshotTarget(.object(["afterAction": .bool(true)]))
        }
        #expect(prompts == 1 && runtime.onceApps == [bundle])
    }

    @Test(
        .enabled("Requires an available GUI app") {
            await DesktopRuntimeTests.runningCaptureApp() != nil
        }, arguments: [DesktopAppChoice.once, .always, .deny])
    func canceledAppConsentCannotChangeTheNextChatsChoicesOrCaptureTarget(
        choice: DesktopAppChoice
    ) async throws {
        let app = try #require(Self.runningCaptureApp())
        var pending: CheckedContinuation<DesktopAppChoice, Never>?
        let runtime = DesktopRuntime(
            defaults: isolatedDefaults(), readPermissions: { (true, true) },
            canControl: { _ in true }, present: { _, _ in },
            askToUse: { _ in await withCheckedContinuation { pending = $0 } })
        let action = Task {
            try await runtime.perform(
                .object([
                    "action": .string("activate"),
                    "pid": .integer(Int64(app.processIdentifier)),
                ]))
        }
        for _ in 0..<100 where pending == nil { await Task.yield() }
        let answer = try #require(pending)
        action.cancel()
        runtime.onceApps = ["next-chat"]
        runtime.lastActionTarget = (app, 123)
        answer.resume(returning: choice)
        await #expect(throws: CancellationError.self) { _ = try await action.value }
        #expect(runtime.onceApps == ["next-chat"] && runtime.appChoices.isEmpty)
        #expect(runtime.lastActionTarget?.app === app && runtime.lastActionTarget?.displayID == 123)
    }

    @Test func sessionEndingShortcutsAreRefused() throws {
        #expect(throws: DesktopError.self) {
            try DesktopRuntime.refuseSystemShortcut(key: "q", flags: [.maskCommand, .maskShift])
        }
        #expect(throws: DesktopError.self) {
            try DesktopRuntime.refuseSystemShortcut(key: "q", flags: [.maskCommand, .maskControl])
        }
        #expect(throws: DesktopError.self) {
            try DesktopRuntime.refuseSystemShortcut(
                key: "escape", flags: [.maskCommand, .maskAlternate])
        }
        try DesktopRuntime.refuseSystemShortcut(key: "q", flags: [.maskCommand])
        try DesktopRuntime.refuseSystemShortcut(key: "l", flags: [.maskCommand])
    }

    @Test func screenshotTargetsRejectInvalidScopeWithoutFallingBackToDisplay() async throws {
        let runtime = DesktopRuntime(
            defaults: isolatedDefaults(), readPermissions: { (true, true) }, present: { _, _ in })
        for fields: [String: JSONValue] in [
            ["pid": .null], ["pid": .integer(0)], ["pid": .string("123")],
            ["pid": .integer(Int64(ProcessInfo.processInfo.processIdentifier))],
            ["pid": .integer(Int64.max)], ["pid": .number(1.5)],
            ["afterAction": .bool(true)], ["afterAction": .bool(false)],
            ["afterAction": .bool(true), "pid": .integer(1)],
            ["afterAction": .bool(true), "displayId": .integer(1)],
            ["displayId": .null], ["displayId": .integer(-1)], ["unknown": .bool(true)],
        ] {
            await #expect(throws: DesktopError.self) {
                _ = try await runtime.screenshotTarget(.object(fields))
            }
        }
        let display = try await runtime.screenshotTarget(.object([:]))
        #expect(display.app == nil && display.displayID == CGMainDisplayID())
        let otherDisplay = try await runtime.screenshotTarget(.object(["displayId": .integer(123)]))
        #expect(otherDisplay.app == nil && otherDisplay.displayID == 123)
    }

    private static func runningCaptureApp() -> NSRunningApplication? {
        NSWorkspace.shared.runningApplications.first {
            $0.activationPolicy == .regular
                && $0.processIdentifier != ProcessInfo.processInfo.processIdentifier
                && $0.bundleIdentifier != nil
                && !DesktopRuntime.neverControlled.contains($0.bundleIdentifier ?? "")
                && $0.bundleIdentifier != Bundle.main.bundleIdentifier
        }
    }

    @Test func disabledDesktopRequestRepliesWithoutPerformingInput() async throws {
        let runtime = DesktopRuntime()
        var messages: [GatewayRequest] = []
        runtime.connected { messages.append($0) }
        #expect(messages.isEmpty)
        try runtime.receive(desktopRequest())
        for _ in 0..<100
        where !messages.contains(where: { $0.body["type"]?.stringValue == "desktop_control_reply" })
        {
            try await Task.sleep(for: .milliseconds(1))
        }
        let response = try #require(
            messages.first { $0.body["type"]?.stringValue == "desktop_control_reply" })
        #expect(
            response.body["response"]?["error"]?.stringValue?.contains("isn’t set up on this Mac")
                == true
        )
        #expect(response.body["response"]?["result"] == nil)
        runtime.stop()
    }

    @Test func desktopStopAndDisconnectCancelPendingRequestsAndClearObservations()
        async throws
    {
        _ = NSApplication.shared
        NSImage(size: NSSize(width: 16, height: 16)).setName("hi.mousePointer01")
        let runtime = DesktopRuntime()
        var messages: [GatewayRequest] = []
        runtime.connected { messages.append($0) }
        for disconnect in [false, true] {
            try runtime.receive(desktopRequest())
            #expect(runtime.isActive)
            runtime.screenshots["screen"] = desktopScreenshot()
            runtime.elements["element"] = .init(
                value: AXUIElementCreateSystemWide(), pid: 0, role: "AXButton", label: "Test")
            runtime.showCursor()
            runtime.moveCursor(to: CGDisplayBounds(CGMainDisplayID()).origin)
            #expect(runtime.isCursorVisible)
            if disconnect { runtime.disconnected() } else { runtime.stop() }
            #expect(!runtime.isActive)
            #expect(runtime.screenshots.isEmpty && runtime.elements.isEmpty)
            #expect(!runtime.isCursorVisible)
            await Task.yield()
        }
        #expect(!messages.contains { $0.body["type"]?.stringValue == "desktop_control_reply" })
    }

    private func desktopScreenshot() -> DesktopRuntime.Screenshot {
        .init(
            displayID: CGMainDisplayID(), frame: CGRect(x: -1600, y: 40, width: 1600, height: 900),
            width: 3200, height: 1800, frontmostPID: nil, captured: .now)
    }

    private func desktopRequest() throws -> GatewayEnvelope
    {
        try GatewayRequest(
            "desktop_control_requested",
            [
                "requestId": .string("request"), "executionId": .string("execution"),
                "sessionId": .string("session"),
                "request": .object([
                    "action": .string("press_key"), "pid": .integer(0), "key": .string("a"),
                    "modifiers": .array([]),
                ]),
            ]
        ).body.decode(GatewayEnvelope.self)
    }

    @Test func keyboardLayoutResolvesActiveLayoutSymbolsAndAliases() {
        let layout = DesktopKeyboardLayout()
        // Simulate AZERTY where 'a' lives at keycode 12 (US 'q') and 'q' at keycode 0 (US 'a').
        layout.replaceCache([
            "a": .init(code: 12, shift: false),
            "q": .init(code: 0, shift: false),
            "=": .init(code: 24, shift: false),
            "+": .init(code: 24, shift: true),
            ",": .init(code: 43, shift: false),
        ])
        #expect(layout.resolve("a") == .init(code: 12, shift: false))
        #expect(layout.resolve("q") == .init(code: 0, shift: false))
        #expect(layout.resolve("=") == .init(code: 24, shift: false))
        #expect(layout.resolve("+") == .init(code: 24, shift: true))
        #expect(layout.resolve(",") == .init(code: 43, shift: false))
        #expect(layout.resolve("enter")?.code == 36)
        #expect(layout.resolve("backspace")?.code == 51)
        #expect(layout.resolve("esc")?.code == 53)
    }

    @Test func appKindDetectsElectronAndChromiumDynamicallyFromBundleFrameworks() throws {
        let fm = FileManager.default
        let base = fm.temporaryDirectory.appendingPathComponent("mobius-appkind-\(UUID().uuidString)")
        defer { try? fm.removeItem(at: base) }

        let nativeApp = base.appendingPathComponent("Native.app")
        try fm.createDirectory(
            at: nativeApp.appendingPathComponent("Contents/Frameworks"),
            withIntermediateDirectories: true)
        #expect(DesktopAppKind.detect(bundleURL: nativeApp) == .native)
        #expect(!DesktopAppKind.native.needsOffscreenActivationPrime)

        let electronApp = base.appendingPathComponent("Electron.app")
        try fm.createDirectory(
            at: electronApp.appendingPathComponent("Contents/Frameworks/Electron Framework.framework"),
            withIntermediateDirectories: true)
        #expect(DesktopAppKind.detect(bundleURL: electronApp) == .electron)
        #expect(DesktopAppKind.electron.webAccessibilityFlag == "AXManualAccessibility")

        let chromiumApp = base.appendingPathComponent("CustomBrowser.app")
        let pakDir = chromiumApp.appendingPathComponent(
            "Contents/Frameworks/Custom Browser Framework.framework/Versions/Current/Resources")
        try fm.createDirectory(at: pakDir, withIntermediateDirectories: true)
        fm.createFile(atPath: pakDir.appendingPathComponent("chrome_100_percent.pak").path, contents: Data())
        #expect(DesktopAppKind.detect(bundleURL: chromiumApp) == .chromium)
        #expect(DesktopAppKind.chromium.webAccessibilityFlag == "AXEnhancedUserInterface")
    }

    @Test func semanticsRanksSynonymsDisambiguatesTwinsAndRelocatesElements() {
        let nodes: [DesktopNode] = [
            DesktopNode(
                id: "s1:1", role: "AXStaticText", subrole: nil, label: "Invoice 2026", value: nil,
                enabled: true, toggle: nil, depth: 1,
                frame: CGRect(x: 10, y: 20, width: 120, height: 24), actions: [], dialog: nil,
                element: nil),
            DesktopNode(
                id: "s1:2", role: "AXButton", subrole: nil, label: "Open", value: nil,
                enabled: true, toggle: nil, depth: 1,
                frame: CGRect(x: 200, y: 20, width: 60, height: 24), actions: ["press"],
                dialog: nil, element: nil),
            DesktopNode(
                id: "s1:3", role: "AXStaticText", subrole: nil, label: "Receipt 2025", value: nil,
                enabled: true, toggle: nil, depth: 1,
                frame: CGRect(x: 10, y: 120, width: 120, height: 24), actions: [], dialog: nil,
                element: nil),
            DesktopNode(
                id: "s1:4", role: "AXButton", subrole: nil, label: "Open", value: nil,
                enabled: true, toggle: nil, depth: 1,
                frame: CGRect(x: 200, y: 120, width: 60, height: 24), actions: ["press"],
                dialog: nil, element: nil),
            DesktopNode(
                id: "s1:5", role: "AXButton", subrole: nil, label: "Preferences", value: nil,
                enabled: true, toggle: nil, depth: 0,
                frame: CGRect(x: 400, y: 20, width: 90, height: 24), actions: ["press"],
                dialog: nil, element: nil),
        ]
        let ranked = DesktopSemantics.rankNodes(nodes, query: "settings")
        #expect(ranked.first?.index == 4)
        #expect(DesktopSemantics.settleTwin(nodes, picked: 1, near: nil) == .ambiguous(2))
        #expect(DesktopSemantics.settleTwin(nodes, picked: 1, near: "Receipt 2025") == .unique(3))
        #expect(DesktopSemantics.settleTwin(nodes, picked: 3, near: "Invoice 2026") == .unique(1))
        #expect(DesktopSemantics.isRiskyDialog("This file will be permanently erased."))
        #expect(!DesktopSemantics.isRiskyDialog("Rename this folder"))
    }

    @Test func localGrounderResolvesSyntheticImageViaVisionOCRAndCachesHits() async throws {
        _ = NSApplication.shared
        // Render a crisp synthetic UI image with two text buttons to exercise Vision OCR + PNG encode.
        let width = 640, height = 240
        let space = try #require(CGColorSpace(name: CGColorSpace.sRGB))
        let ctx = try #require(
            CGContext(
                data: nil, width: width, height: height, bitsPerComponent: 8, bytesPerRow: 0,
                space: space, bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue))
        ctx.setFillColor(red: 1, green: 1, blue: 1, alpha: 1)
        ctx.fill(CGRect(x: 0, y: 0, width: width, height: height))
        NSGraphicsContext.saveGraphicsState()
        NSGraphicsContext.current = NSGraphicsContext(cgContext: ctx, flipped: false)
        let attrs: [NSAttributedString.Key: Any] = [
            .font: NSFont.systemFont(ofSize: 28, weight: .semibold),
            .foregroundColor: NSColor.black,
        ]
        ("Save Report" as NSString).draw(at: NSPoint(x: 60, y: 150), withAttributes: attrs)
        ("Discard Draft" as NSString).draw(at: NSPoint(x: 360, y: 50), withAttributes: attrs)
        NSGraphicsContext.restoreGraphicsState()
        let image = try #require(ctx.makeImage())
        let png = try #require(DesktopRuntime.encodePNG(image))
        #expect(png.prefix(4) == Data([0x89, 0x50, 0x4E, 0x47]))

        let grounder = DesktopLocalGrounder()
        let display = CGRect(x: 0, y: 0, width: 640, height: 240)
        let first = await grounder.locateVisual(
            query: "Save Report", near: nil, nodes: [], image: image, png: png,
            displayFrame: display)
        guard case .point(let pt, _, let source)? = first else {
            Issue.record("Expected Vision OCR match for Save Report")
            return
        }
        #expect(source == "vision_ocr")
        #expect(pt.x > 40 && pt.x < 280)
        #expect(pt.y > 40 && pt.y < 120)

        let second = await grounder.locateVisual(
            query: "Save Report", near: nil, nodes: [], image: image, png: png,
            displayFrame: display)
        guard case .point(_, _, let cachedSource)? = second else {
            Issue.record("Expected cached hit on second locateVisual call")
            return
        }
        #expect(cachedSource == "vision_ocr_cached")
    }
}
