import SwiftUI

/// The icon build writes this tint alongside its assets. Production has no tint.
struct ChannelRing: View {
    static let tint: Color? = {
        guard let url = Bundle.main.url(forResource: "ChannelAppearance", withExtension: "plist"),
            let data = try? Data(contentsOf: url),
            let rgb = (try? PropertyListDecoder().decode(Appearance.self, from: data))?.rgb
        else { return nil }
        return Color(
            .sRGB, red: Double(rgb >> 16) / 255, green: Double(rgb >> 8 & 255) / 255,
            blue: Double(rgb & 255) / 255)
    }()

    private struct Appearance: Decodable { var rgb: Int? }
    let color: Color

    var body: some View {
        let outline = ConcentricRectangle()
        let light = LinearGradient(
            stops: [
                .init(color: color, location: 0), .init(color: .clear, location: 0.3),
                .init(color: .clear, location: 0.7), .init(color: color, location: 1),
            ], startPoint: .topLeading, endPoint: .bottomTrailing)
        ZStack {
            outline.stroke(color.opacity(0.4), lineWidth: 1)
            outline.stroke(light, lineWidth: 2).shadow(color: color.opacity(0.45), radius: 2)
        }
        .padding(2)
        .ignoresSafeArea()
        .allowsHitTesting(false)
        .accessibilityHidden(true)
    }

    /// The view draws once. The render server breathes its layer at a low frame rate, so the
    /// app never wakes for it and the window is not recomposited at the display's rate.
    @MainActor
    static func breathe(_ layer: CALayer, active: Bool, reduceMotion: Bool) {
        layer.removeAnimation(forKey: "breathe")
        layer.opacity = 0.6
        guard active, !reduceMotion else { return }
        let pulse = CABasicAnimation(keyPath: "opacity")
        pulse.fromValue = 0.32
        pulse.toValue = 1
        pulse.duration = 2.4
        pulse.autoreverses = true
        pulse.repeatCount = .infinity
        pulse.timingFunction = CAMediaTimingFunction(name: .easeInEaseOut)
        pulse.preferredFrameRateRange = CAFrameRateRange(minimum: 10, maximum: 20, preferred: 15)
        layer.add(pulse, forKey: "breathe")
    }
}

/// Only GPUI windows receive a ring. Leave sheets, system panels and event routing to AppKit.
@MainActor
final class ChannelWindows: NSObject {
    static let shared = ChannelWindows()

    private final class Overlay: NSHostingView<ChannelRing> {
        override func hitTest(_ point: NSPoint) -> NSView? { nil }
        override var acceptsFirstResponder: Bool { false }
    }

    func install() {
        guard ChannelRing.tint != nil else { return }
        for name in [NSWindow.didBecomeKeyNotification, NSWindow.didResignKeyNotification] {
            NotificationCenter.default.addObserver(
                self, selector: #selector(windowChanged), name: name, object: nil)
        }
        for window in NSApp.windows { update(window, active: window.isKeyWindow) }
    }

    @objc private func windowChanged(_ notification: Notification) {
        guard let window = notification.object as? NSWindow else { return }
        update(window, active: notification.name == NSWindow.didBecomeKeyNotification)
    }

    private func update(_ window: NSWindow, active: Bool) {
        guard let color = ChannelRing.tint, let content = window.contentView,
            appView(in: window) != nil
        else { return }
        var overlay = content.subviews.first { $0 is Overlay }
        if overlay == nil {
            let created = Overlay(rootView: ChannelRing(color: color))
            created.frame = content.bounds
            created.autoresizingMask = [.width, .height]
            created.sizingOptions = []
            created.wantsLayer = true
            created.layer?.zPosition = 1
            content.addSubview(created, positioned: .above, relativeTo: nil)
            overlay = created
        }
        guard let layer = overlay?.layer else { return }
        ChannelRing.breathe(
            layer, active: active,
            reduceMotion: NSWorkspace.shared.accessibilityDisplayShouldReduceMotion)
    }
}
