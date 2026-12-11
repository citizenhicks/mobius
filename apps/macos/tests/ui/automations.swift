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

/// Opens the watch's card: its form's bar holds what can be done with it.
func openWatch() throws {
    try press("macOS live watch")
    _ = try control("Run now")
}

/// The watch card's own switch: the card answers to the same name, so look inside it.
func watchSwitch() throws -> AXUIElement {
    let card = try control("macOS live watch")
    return try awaitState("the watch's switch") {
        (attribute(card, "AXChildren") as? [AXUIElement] ?? [])
            .flatMap { named("macOS live watch", within: $0) }.last
    }
}

/// The toolbar's plus asks which kind of automation to add.
func newAutomation(_ kind: String) throws {
    try press("New automation")
    try press(kind)
}

do {
    switch args[2] {
    case "overview":
        _ = try control("Bots")
        if let skip = try visible("Skip") { try click(skip) }
        try press("Bots")
        _ = try control("New automation")
    case "sources":
        try newAutomation("Watch")
        // Each source is a card that opens its page; Back returns to the cards.
        for (index, source) in ["GitHub", "AgentMail", "Custom webhook", "Local script"].enumerated() {
            try press(source)
            _ = try control("Connect")
            _ = try shown("Security")
            try capture("macos-source-" + String(index + 1))
            try press("Back")
        }
        try press("Close")
    case "prepare":
        try newAutomation("Watch")
        try press("Local script")
        try press("Connect")
        try set("Event name", "macos-before-rename")
        _ = try control("Copy command")
        try set("Event name", "macos-tests-finished")
        _ = try control("Copy command")
        try press("Next")
        try press("Test gateway")
        _ = try shown("Gateway test passed")
        try capture("macos-unsaved-hook")
    case "save-received-watch":
        _ = try shown("Received ")
        try capture("macos-sender-received")
        try press("Next")
        try set("Instructions", "macOS live watch")
        try press("Create")
        _ = try shown("macOS live watch")
        try capture("macos-watch-saved")
    case "schedule":
        try newAutomation("Schedule")
        // The dialog exposes its controls before its opening transition settles.
        _ = try shown("Repeat")
        try press("Daily", native: true)
        try press("Once", native: true)
        let format = DateFormatter()
        format.locale = Locale(identifier: "en_US_POSIX")
        format.dateFormat = "yyyy-MM-dd HH:mm"
        try set("Run at", format.string(from: Date.now.addingTimeInterval(105)))
        try set("Instructions", "macOS live schedule")
        try capture("macos-schedule-editor")
        try press("Create")
        _ = try shown("macOS live schedule")
        try capture("macos-schedule-saved")
    case "pause":
        guard AXUIElementPerformAction(try watchSwitch(), "AXPress" as CFString) == .success else {
            throw Failure("Couldn't toggle the watch's switch")
        }
    case "verify-pause":
        _ = try awaitState("the watch's switch off") {
            (attribute(try watchSwitch(), "AXValue") as? NSNumber)?.boolValue == false ? true : nil
        }
        try capture("macos-paused-actions")
    case "reply":
        try openWatch()
        try press("Open chat")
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
