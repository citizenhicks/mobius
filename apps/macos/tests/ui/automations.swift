// Native accessibility drives the ordinary app. WindowServer captures exactly what it displays.
import AppKit
import Vision

struct Failure: Error, CustomStringConvertible {
    let description: String
    init(_ message: String) { description = message }
}

let args = CommandLine.arguments
guard args.count == 4, let pid = pid_t(args[1]) else {
    throw Failure("Expected a running app PID, scenario, and evidence directory.")
}
let evidence = URL(fileURLWithPath: args[3], isDirectory: true)
let app = AXUIElementCreateApplication(pid)
let launched = Date.now.addingTimeInterval(12)
while NSRunningApplication(processIdentifier: pid) == nil && Date.now < launched {
    Thread.sleep(forTimeInterval: 0.08)
}
guard let process = NSRunningApplication(processIdentifier: pid) else { throw Failure("Native app did not launch") }

func awaitState<T>(_ description: String, _ probe: () throws -> T?) throws -> T {
    let deadline = Date.now.addingTimeInterval(12)
    repeat {
        if let result = try probe() { return result }
        RunLoop.current.run(until: Date.now.addingTimeInterval(0.08))
    } while Date.now < deadline && !process.isTerminated
    throw Failure("Timed out waiting for " + description)
}

func attribute(_ element: AXUIElement, _ key: String) -> AnyObject? {
    var value: CFTypeRef?
    AXUIElementCopyAttributeValue(element, key as CFString, &value)
    return value
}

func named(_ name: String, within element: AXUIElement = app) -> [AXUIElement] {
    let title = attribute(element, "AXTitle") as? String ?? ""
    if title == name || title.hasPrefix(name + " ·") || title.hasPrefix(name + ", ") { return [element] }
    return (attribute(element, "AXChildren") as? [AXUIElement] ?? []).flatMap { named(name, within: $0) }
}

func control(_ name: String) throws -> AXUIElement {
    try awaitState(name) { named(name).last }
}

func bounds(_ element: AXUIElement) throws -> CGRect {
    var point = CGPoint.zero
    var size = CGSize.zero
    guard let pos = attribute(element, "AXPosition"), let extent = attribute(element, "AXSize"),
          AXValueGetValue(pos as! AXValue, .cgPoint, &point), AXValueGetValue(extent as! AXValue, .cgSize, &size)
    else { throw Failure("Couldn't read accessible bounds") }
    return CGRect(origin: point, size: size)
}

let window = try awaitState("app window") {
    (CGWindowListCopyWindowInfo(.optionOnScreenOnly, 0) as? [[String: Any]])?.first {
        $0["kCGWindowOwnerPID"] as? pid_t == pid && $0["kCGWindowLayer"] as? Int == 0
    }
}
guard let number = window["kCGWindowNumber"] as? Int, let rect = window["kCGWindowBounds"] as? [String: CGFloat],
      let x = rect["X"], let y = rect["Y"], let w = rect["Width"], let h = rect["Height"] else {
    throw Failure("Couldn't read native window bounds")
}
let frame = CGRect(x: x, y: y, width: w, height: h)

@discardableResult func capture(_ name: String) throws -> URL {
    let target = evidence.appendingPathComponent(name + ".png")
    let tool = Process()
    tool.executableURL = URL(fileURLWithPath: "/usr/sbin/screencapture")
    tool.arguments = ["-x", "-o", "-l" + String(number), target.path]
    try tool.run()
    tool.waitUntilExit()
    guard tool.terminationStatus == 0 else { throw Failure("Window capture failed") }
    return target
}

func visible(_ text: String) throws -> CGPoint? {
    let request = VNRecognizeTextRequest()
    request.recognitionLanguages = ["en-US"]
    request.usesLanguageCorrection = false
    try VNImageRequestHandler(url: capture("macos-current")).perform([request])
    return request.results?.first(where: {
        $0.topCandidates(1).first?.string.localizedCaseInsensitiveContains(text) == true
    }).map { CGPoint(x: frame.minX + $0.boundingBox.midX * frame.width,
                      y: frame.minY + (1 - $0.boundingBox.midY) * frame.height) }
}

func shown(_ text: String) throws -> CGPoint {
    try awaitState(text) { try visible(text) }
}

func activate() throws {
    process.activate(options: [.activateAllWindows])
    _ = try awaitState("foreground app") {
        NSWorkspace.shared.frontmostApplication?.processIdentifier == pid ? true : nil
    }
}

func click(_ point: CGPoint) throws {
    try activate()
    for kind in [CGEventType.mouseMoved, .leftMouseDown, .leftMouseUp] {
        guard let event = CGEvent(mouseEventSource: nil, mouseType: kind, mouseCursorPosition: point, mouseButton: .left) else {
            throw Failure("Couldn't create a mouse event")
        }
        event.post(tap: .cghidEventTap)
        Thread.sleep(forTimeInterval: 0.04)
    }
}

func press(_ name: String, native: Bool = false) throws {
    print("Activate", name)
    let element = try control(name)
    if native {
        let box = try bounds(element)
        try click(CGPoint(x: box.midX, y: box.midY))
    } else if AXUIElementPerformAction(element, "AXPress" as CFString) != .success {
        throw Failure("Accessibility activation failed for " + name)
    }
}

func set(_ name: String, _ value: String) throws {
    print("Set", name)
    guard AXUIElementSetAttributeValue(try control(name), "AXValue" as CFString, value as CFString) == .success else {
        throw Failure("Accessibility entry failed for " + name)
    }
}

func scroll(_ pixels: Int32) throws {
    try activate()
    let center = CGPoint(x: frame.midX, y: frame.midY)
    CGEvent(mouseEventSource: nil, mouseType: .mouseMoved, mouseCursorPosition: center, mouseButton: .left)?.post(tap: .cghidEventTap)
    guard let event = CGEvent(scrollWheelEvent2Source: nil, units: .pixel, wheelCount: 1, wheel1: pixels, wheel2: 0, wheel3: 0) else {
        throw Failure("Couldn't create a scroll event")
    }
    event.location = center
    event.post(tap: .cghidEventTap)
    Thread.sleep(forTimeInterval: 0.12)
}

func reveal(_ label: String) throws {
    for _ in 0..<8 {
        if try visible(label) != nil { return }
        try scroll(-160)
    }
    throw Failure("Couldn't scroll to " + label)
}

func watchMenu() throws {
    let row = try shown("macOS live watch")
    let menus = try named("Automation actions").map(bounds)
    guard let closest = menus.min(by: { abs($0.midY - row.y) < abs($1.midY - row.y) })
    else { throw Failure("No automation row menu") }
    try click(CGPoint(x: closest.midX, y: closest.midY))
    _ = try control("Run now")
}

do {
    switch args[2] {
    case "overview":
        _ = try control("Bots")
        if let skip = try visible("Skip") { try click(skip) }
        try press("Bots")
        _ = try control("New automation")
    case "sources":
        try press("New automation")
        try press("Watch")
        let sources = ["GitHub", "AgentMail", "Custom webhook", "Local script"]
        try press(sources[0])
        try set("Event name", "macos-verify-sources")
        for (index, source) in sources.enumerated() {
            if index > 0 {
                try scroll(1800)
                let tile = try bounds(control(source))
                // The trailing checkbox and the rest of the tile select the same source.
                try click(CGPoint(x: tile.maxX - 16, y: tile.maxY - 16))
            }
            let detail = ["Copy secret", "Save secret", "Copy secret", "Test gateway"][index]
            _ = try control(detail)
            for candidate in sources {
                let expected = candidate == source
                _ = try awaitState("selection for " + candidate) {
                    let element = try control(candidate)
                    return (attribute(element, "AXValue") as? NSNumber)?.boolValue == expected ? true : nil
                }
            }
            try capture("macos-source-" + String(index + 1))
        }
        try press("Cancel")
    case "prepare":
        try press("New automation")
        try press("Watch")
        try press("Local script")
        try set("Event name", "macos-before-rename")
        _ = try control("Test gateway")
        try set("Event name", "macos-tests-finished")
        _ = try control("Test gateway")
        try press("Test gateway")
        _ = try shown("Gateway test passed")
        _ = try shown("Waiting for test event")
        try capture("macos-unsaved-hook")
    case "save-received-watch":
        try reveal("Received ")
        try capture("macos-sender-received")
        try reveal("Prompt")
        try set("Automation prompt", "macOS live watch")
        try press("Create")
        _ = try shown("macOS live watch")
        try capture("macos-watch-saved")
    case "schedule":
        try press("New automation")
        // The dialog exposes its controls before its opening transition settles.
        _ = try shown("Daily at ")
        try press("Daily", native: true)
        try press("Once", native: true)
        let format = DateFormatter()
        format.locale = Locale(identifier: "en_US_POSIX")
        format.dateFormat = "yyyy-MM-dd HH:mm"
        try set("Run at", format.string(from: Date.now.addingTimeInterval(105)))
        try set("Automation prompt", "macOS live schedule")
        try capture("macos-schedule-editor")
        try press("Create")
        _ = try shown("macOS live schedule")
        try capture("macos-schedule-saved")
    case "pause":
        try watchMenu()
        try press("Pause", native: true)
    case "verify-pause":
        try watchMenu()
        _ = try control("Resume")
        try capture("macos-paused-actions")
    case "reply":
        try watchMenu()
        try press("Open conversation", native: true)
        _ = try shown("Automation fixture answer")
        try capture("macos-delivered-reply")
    default:
        throw Failure("Unknown scenario " + args[2])
    }
} catch {
    try capture("macos-failed-" + args[2])
    FileHandle.standardError.write(Data((String(describing: error) + "\n").utf8))
    exit(1)
}
