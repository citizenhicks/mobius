import AppKit
@preconcurrency import ApplicationServices
import Foundation

/// Runtime classification detected dynamically from the app bundle's frameworks (no hardcoded bundle lists).
enum DesktopAppKind: Equatable {
    case native
    case electron
    case chromium

    var webAccessibilityFlag: String? {
        switch self {
        case .native: nil
        case .electron: "AXManualAccessibility"
        case .chromium: "AXEnhancedUserInterface"
        }
    }

    var needsOffscreenActivationPrime: Bool {
        self != .native
    }

    static func detect(bundleURL: URL?) -> DesktopAppKind {
        guard let frameworks = bundleURL?.appendingPathComponent("Contents/Frameworks") else {
            return .native
        }
        let fm = FileManager.default
        if fm.fileExists(atPath: frameworks.appendingPathComponent("Electron Framework.framework").path) {
            return .electron
        }
        if fm.fileExists(
            atPath: frameworks.appendingPathComponent("Chromium Embedded Framework.framework").path)
        {
            return .chromium
        }
        guard let entries = try? fm.contentsOfDirectory(atPath: frameworks.path) else {
            return .native
        }
        for entry in entries where entry.hasSuffix(".framework") {
            let base = frameworks.appendingPathComponent(entry)
            let direct = base.appendingPathComponent("Resources/chrome_100_percent.pak").path
            let current = base.appendingPathComponent("Versions/Current/Resources/chrome_100_percent.pak").path
            let resources = base.appendingPathComponent("Versions/Current/Resources/resources.pak").path
            if fm.fileExists(atPath: direct) || fm.fileExists(atPath: current)
                || fm.fileExists(atPath: resources)
            {
                return .chromium
            }
        }
        return .native
    }
}

/// Manages a single-PID `AXObserver` cache, event-driven settle, and reversible Chromium/Electron
/// web-accessibility flags so repeat walks cost ~0 ms and idle memory stays bounded.
@MainActor
final class DesktopObserver {
    struct CachedWalk {
        let pid: pid_t
        let nodes: [DesktopNode]
        let truncated: Bool
        let webArea: AXUIElement?
        let capturedAt: ContinuousClock.Instant
    }

    private struct LaunchKey: Hashable {
        let pid: pid_t
        let launchDate: Date?
    }

    private var appKinds: [LaunchKey: DesktopAppKind] = [:]
    private var wokenFlags: [LaunchKey: String] = [:]
    private var observer: AXObserver?
    private var observedPID: pid_t = 0
    private(set) var notificationCount: UInt64 = 0
    private(set) var lastNotificationAt: ContinuousClock.Instant?
    private var cachedWalk: CachedWalk?
    private var dirty = true

    private static let observedNotifications: [String] = [
        "AXFocusedUIElementChanged", "AXFocusedWindowChanged", "AXMainWindowChanged",
        "AXWindowCreated", "AXSheetCreated", "AXMenuOpened", "AXMenuClosed",
        "AXValueChanged", "AXTitleChanged", "AXLayoutChanged", "AXRowCountChanged",
        "AXSelectedRowsChanged", "AXSelectedChildrenChanged", "AXLoadComplete",
    ]

    isolated deinit {
        detachObserver()
        restoreWebAccessibility()
    }

    func appKind(for app: NSRunningApplication) -> DesktopAppKind {
        let key = LaunchKey(pid: app.processIdentifier, launchDate: app.launchDate)
        if let known = appKinds[key] { return known }
        if appKinds.count >= 64 { appKinds.removeAll() }
        let kind = DesktopAppKind.detect(bundleURL: app.bundleURL)
        appKinds[key] = kind
        return kind
    }

    /// Enables web accessibility only for Chromium/Electron apps that did not already have it on,
    /// returning whether a short page-build poll is warranted.
    func wakeWebAccessibilityIfNeeded(for app: NSRunningApplication, root: AXUIElement) -> Bool {
        let kind = appKind(for: app)
        guard let flag = kind.webAccessibilityFlag else { return false }
        let key = LaunchKey(pid: app.processIdentifier, launchDate: app.launchDate)
        if wokenFlags[key] != nil { return false }
        if Self.isFlagOn(flag, root) { return false }
        let status = AXUIElementSetAttributeValue(root, flag as CFString, kCFBooleanTrue)
        guard status == .success || Self.isFlagOn(flag, root) else { return false }
        wokenFlags[key] = flag
        return true
    }

    /// Restores every web-accessibility flag this process enabled so Chrome window performance stays clean.
    func restoreWebAccessibility() {
        let entries = wokenFlags
        wokenFlags.removeAll()
        for (launch, flag) in entries {
            guard let app = NSRunningApplication(processIdentifier: launch.pid),
                !app.isTerminated, app.launchDate == launch.launchDate
            else { continue }
            let root = AXUIElementCreateApplication(launch.pid)
            AXUIElementSetMessagingTimeout(root, 0.1)
            _ = AXUIElementSetAttributeValue(root, flag as CFString, kCFBooleanFalse)
        }
    }

    func invalidateCache() {
        dirty = true
        cachedWalk = nil
    }

    func stop() {
        invalidateCache()
        detachObserver()
        restoreWebAccessibility()
    }

    /// Returns a fresh cached walk if no AX notification invalidated this PID since the last walk.
    func freshWalk(for pid: pid_t) -> CachedWalk? {
        guard !dirty, let cached = cachedWalk, cached.pid == pid else { return nil }
        let maxAge: Duration =
            if let last = lastNotificationAt, last.duration(to: .now) < .seconds(1) {
                .seconds(8)
            } else {
                .seconds(2)
            }
        guard cached.capturedAt.duration(to: .now) < maxAge else { return nil }
        return cached
    }

    func storeWalk(_ walk: CachedWalk, notificationsBefore: UInt64) {
        observe(pid: walk.pid)
        cachedWalk = walk
        dirty = notificationCount != notificationsBefore
    }

    func observe(pid: pid_t) {
        guard pid > 0, let bundle = NSRunningApplication(processIdentifier: pid)?.bundleIdentifier,
            DesktopRuntime.isTargetAllowed(bundle)
        else { return }
        if observedPID == pid, observer != nil { return }
        detachObserver()
        observedPID = pid
        var created: AXObserver?
        let callback: AXObserverCallback = { _, _, _, refcon in
            guard let refcon else { return }
            let observer = Unmanaged<DesktopObserver>.fromOpaque(refcon).takeUnretainedValue()
            MainActor.assumeIsolated { observer.noteChange() }
        }
        guard AXObserverCreate(pid, callback, &created) == .success, let created else { return }
        CFRunLoopAddSource(CFRunLoopGetMain(), AXObserverGetRunLoopSource(created), .commonModes)
        let app = AXUIElementCreateApplication(pid)
        AXUIElementSetMessagingTimeout(app, 0.15)
        let refcon = Unmanaged.passUnretained(self).toOpaque()
        for name in Self.observedNotifications {
            _ = AXObserverAddNotification(created, app, name as CFString, refcon)
        }
        observer = created
    }

    /// Event-driven settle after an action: returns once AX notifications arrive and stay quiet
    /// (and any observed `AXWebArea` finishes loading), avoiding blind 300 ms sleeps.
    func waitForSettle(
        pid: pid_t,
        since countBefore: UInt64,
        firstEventMs: Int = 140,
        quietMs: Int = 65,
        maxMs: Int = 340
    ) async {
        observe(pid: pid)
        let started = ContinuousClock.now
        let firstDeadline = started.advanced(by: .milliseconds(firstEventMs))
        let maxDeadline = started.advanced(by: .milliseconds(maxMs))
        let quiet = Duration.milliseconds(quietMs)
        var seen = countBefore
        var lastChange: ContinuousClock.Instant? = nil

        while !Task.isCancelled {
            let now = ContinuousClock.now
            if notificationCount > seen {
                seen = notificationCount
                lastChange = lastNotificationAt ?? now
            }
            let webLoading = isWebAreaLoading(pid: pid)
            if let change = lastChange {
                let rested = change.duration(to: now) >= quiet
                if (rested && !webLoading) || now >= maxDeadline { return }
            } else if now >= firstDeadline && !webLoading {
                return
            } else if now >= maxDeadline {
                return
            }
            do { try await Task.sleep(for: .milliseconds(10)) } catch { return }
        }
    }

    private func noteChange() {
        dirty = true
        notificationCount &+= 1
        lastNotificationAt = .now
    }

    private func detachObserver() {
        if let existing = observer {
            CFRunLoopRemoveSource(
                CFRunLoopGetMain(), AXObserverGetRunLoopSource(existing), .commonModes)
            observer = nil
        }
        observedPID = 0
    }

    private func isWebAreaLoading(pid: pid_t) -> Bool {
        guard let cached = cachedWalk, cached.pid == pid, let area = cached.webArea else {
            return false
        }
        var value: CFTypeRef?
        guard AXUIElementCopyAttributeValue(area, "AXLoaded" as CFString, &value) == .success,
            let loaded = value as? Bool
        else { return false }
        return !loaded
    }

    private static func isFlagOn(_ flag: String, _ element: AXUIElement) -> Bool {
        var value: CFTypeRef?
        return AXUIElementCopyAttributeValue(element, flag as CFString, &value) == .success
            && (value as? Bool) == true
    }
}
