import Carbon
import CoreGraphics
import Foundation

/// Resolves key names to virtual keycodes using the active macOS keyboard layout
/// (`TISCopyCurrentKeyboardLayoutInputSource` + `UCKeyTranslate`), avoiding hardcoded US-ANSI
/// character positions so shortcuts work on AZERTY, QWERTZ, Dvorak, and non-Latin layouts.
@MainActor
final class DesktopKeyboardLayout {
    struct ResolvedKey: Equatable {
        let code: CGKeyCode
        let shift: Bool
    }

    static let shared = DesktopKeyboardLayout()

    private var cache: [String: ResolvedKey] = [:]
    private var observing = false

    private static let keyAliases: [String: String] = [
        "enter": "return",
        "backspace": "delete",
        "esc": "escape",
        "del": "forwarddelete",
        "pgup": "pageup",
        "pgdn": "pagedown",
        "arrowleft": "left",
        "arrowright": "right",
        "arrowup": "up",
        "arrowdown": "down",
    ]

    /// Fixed hardware virtual keycodes for non-character keys (layout-independent).
    private static let namedKeyCodes: [String: Int] = [
        "return": kVK_Return, "tab": kVK_Tab, "space": kVK_Space, "escape": kVK_Escape,
        "delete": kVK_Delete, "forwarddelete": kVK_ForwardDelete,
        "left": kVK_LeftArrow, "right": kVK_RightArrow, "up": kVK_UpArrow, "down": kVK_DownArrow,
        "home": kVK_Home, "end": kVK_End, "pageup": kVK_PageUp, "pagedown": kVK_PageDown,
        "f1": kVK_F1, "f2": kVK_F2, "f3": kVK_F3, "f4": kVK_F4, "f5": kVK_F5, "f6": kVK_F6,
        "f7": kVK_F7, "f8": kVK_F8, "f9": kVK_F9, "f10": kVK_F10, "f11": kVK_F11, "f12": kVK_F12,
    ]

    /// Fallback ANSI table used only if Carbon provides no `kTISPropertyUnicodeKeyLayoutData`.
    private static let fallbackASCII: [String: ResolvedKey] = [
        "a": .init(code: CGKeyCode(kVK_ANSI_A), shift: false),
        "b": .init(code: CGKeyCode(kVK_ANSI_B), shift: false),
        "c": .init(code: CGKeyCode(kVK_ANSI_C), shift: false),
        "d": .init(code: CGKeyCode(kVK_ANSI_D), shift: false),
        "e": .init(code: CGKeyCode(kVK_ANSI_E), shift: false),
        "f": .init(code: CGKeyCode(kVK_ANSI_F), shift: false),
        "g": .init(code: CGKeyCode(kVK_ANSI_G), shift: false),
        "h": .init(code: CGKeyCode(kVK_ANSI_H), shift: false),
        "i": .init(code: CGKeyCode(kVK_ANSI_I), shift: false),
        "j": .init(code: CGKeyCode(kVK_ANSI_J), shift: false),
        "k": .init(code: CGKeyCode(kVK_ANSI_K), shift: false),
        "l": .init(code: CGKeyCode(kVK_ANSI_L), shift: false),
        "m": .init(code: CGKeyCode(kVK_ANSI_M), shift: false),
        "n": .init(code: CGKeyCode(kVK_ANSI_N), shift: false),
        "o": .init(code: CGKeyCode(kVK_ANSI_O), shift: false),
        "p": .init(code: CGKeyCode(kVK_ANSI_P), shift: false),
        "q": .init(code: CGKeyCode(kVK_ANSI_Q), shift: false),
        "r": .init(code: CGKeyCode(kVK_ANSI_R), shift: false),
        "s": .init(code: CGKeyCode(kVK_ANSI_S), shift: false),
        "t": .init(code: CGKeyCode(kVK_ANSI_T), shift: false),
        "u": .init(code: CGKeyCode(kVK_ANSI_U), shift: false),
        "v": .init(code: CGKeyCode(kVK_ANSI_V), shift: false),
        "w": .init(code: CGKeyCode(kVK_ANSI_W), shift: false),
        "x": .init(code: CGKeyCode(kVK_ANSI_X), shift: false),
        "y": .init(code: CGKeyCode(kVK_ANSI_Y), shift: false),
        "z": .init(code: CGKeyCode(kVK_ANSI_Z), shift: false),
        "0": .init(code: CGKeyCode(kVK_ANSI_0), shift: false),
        "1": .init(code: CGKeyCode(kVK_ANSI_1), shift: false),
        "2": .init(code: CGKeyCode(kVK_ANSI_2), shift: false),
        "3": .init(code: CGKeyCode(kVK_ANSI_3), shift: false),
        "4": .init(code: CGKeyCode(kVK_ANSI_4), shift: false),
        "5": .init(code: CGKeyCode(kVK_ANSI_5), shift: false),
        "6": .init(code: CGKeyCode(kVK_ANSI_6), shift: false),
        "7": .init(code: CGKeyCode(kVK_ANSI_7), shift: false),
        "8": .init(code: CGKeyCode(kVK_ANSI_8), shift: false),
        "9": .init(code: CGKeyCode(kVK_ANSI_9), shift: false),
        "-": .init(code: CGKeyCode(kVK_ANSI_Minus), shift: false),
        "=": .init(code: CGKeyCode(kVK_ANSI_Equal), shift: false),
        "[": .init(code: CGKeyCode(kVK_ANSI_LeftBracket), shift: false),
        "]": .init(code: CGKeyCode(kVK_ANSI_RightBracket), shift: false),
        ";": .init(code: CGKeyCode(kVK_ANSI_Semicolon), shift: false),
        "'": .init(code: CGKeyCode(kVK_ANSI_Quote), shift: false),
        ",": .init(code: CGKeyCode(kVK_ANSI_Comma), shift: false),
        ".": .init(code: CGKeyCode(kVK_ANSI_Period), shift: false),
        "/": .init(code: CGKeyCode(kVK_ANSI_Slash), shift: false),
        "\\": .init(code: CGKeyCode(kVK_ANSI_Backslash), shift: false),
        "`": .init(code: CGKeyCode(kVK_ANSI_Grave), shift: false),
        "+": .init(code: CGKeyCode(kVK_ANSI_Equal), shift: true),
        "_": .init(code: CGKeyCode(kVK_ANSI_Minus), shift: true),
    ]

    init() {}

    static func canonicalName(_ raw: String) -> String {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmed.count == 1 { return trimmed }
        let lower = trimmed.lowercased()
        return keyAliases[lower] ?? lower
    }

    func resolve(_ raw: String) -> ResolvedKey? {
        let key = Self.canonicalName(raw)
        if let fixed = Self.namedKeyCodes[key.lowercased()] {
            return ResolvedKey(code: CGKeyCode(fixed), shift: false)
        }
        guard key.count == 1 else { return nil }
        ensureLoaded()
        if let direct = cache[key] { return direct }
        let lower = key.lowercased()
        if let mapped = cache[lower] {
            let needsShift = mapped.shift || (key != lower)
            return ResolvedKey(code: mapped.code, shift: needsShift)
        }
        if let fallback = Self.fallbackASCII[lower] {
            return ResolvedKey(code: fallback.code, shift: fallback.shift || key != lower)
        }
        return nil
    }

    /// Injects a deterministic layout table for unit tests without touching system input sources.
    func replaceCache(_ entries: [String: ResolvedKey]) {
        cache = entries
    }

    func refresh() {
        let current = TISCopyCurrentKeyboardLayoutInputSource()?.takeRetainedValue()
        let ascii = TISCopyCurrentASCIICapableKeyboardLayoutInputSource()?.takeRetainedValue()
        var merged = current.map(Self.buildTable(for:)) ?? [:]
        if let ascii {
            for (symbol, resolved) in Self.buildTable(for: ascii) where merged[symbol] == nil {
                merged[symbol] = resolved
            }
        }
        cache = merged
    }

    private func ensureLoaded() {
        if !observing {
            observing = true
            DistributedNotificationCenter.default().addObserver(
                forName: NSNotification.Name(kTISNotifySelectedKeyboardInputSourceChanged as String),
                object: nil, queue: .main
            ) { [weak self] _ in
                MainActor.assumeIsolated { self?.refresh() }
            }
        }
        if cache.isEmpty { refresh() }
    }

    private static func buildTable(for source: TISInputSource) -> [String: ResolvedKey] {
        guard let raw = TISGetInputSourceProperty(source, kTISPropertyUnicodeKeyLayoutData) else {
            return [:]
        }
        let data = Unmanaged<CFData>.fromOpaque(raw).takeUnretainedValue() as Data
        var table: [String: ResolvedKey] = [:]
        let modifierLevels: [(UInt32, Bool)] = [(0, false), (UInt32(shiftKey >> 8), true)]
        data.withUnsafeBytes { bytes in
            guard let layout = bytes.baseAddress?.assumingMemoryBound(to: UCKeyboardLayout.self)
            else { return }
            let keyboardType = UInt32(LMGetKbdType())
            for (modifierFlags, shifted) in modifierLevels {
                for code in UInt16(0)..<UInt16(128) {
                    var deadState: UInt32 = 0
                    var chars = [UniChar](repeating: 0, count: 4)
                    var length = 0
                    let status = UCKeyTranslate(
                        layout, code, UInt16(kUCKeyActionDown), modifierFlags, keyboardType,
                        OptionBits(kUCKeyTranslateNoDeadKeysMask), &deadState, chars.count,
                        &length, &chars)
                    guard status == noErr, length == 1 else { continue }
                    let symbol = String(utf16CodeUnits: chars, count: length)
                    guard let scalar = symbol.unicodeScalars.first, scalar.value >= 0x20 else {
                        continue
                    }
                    if table[symbol] == nil {
                        table[symbol] = ResolvedKey(code: CGKeyCode(code), shift: shifted)
                    }
                }
            }
        }
        return table
    }
}
