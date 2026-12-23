import ApplicationServices
import CoreGraphics
import Foundation

/// One normalized UI element extracted from macOS Accessibility for outline rendering and semantic matching.
struct DesktopNode {
    var id: String
    let role: String
    let subrole: String?
    let label: String
    let value: String?
    let enabled: Bool
    let toggle: Bool?
    let depth: Int
    let frame: CGRect?
    let actions: [String]
    let dialog: String?
    let element: AXUIElement?

    var center: CGPoint? {
        guard let frame, frame.width > 0, frame.height > 0 else { return nil }
        return CGPoint(x: frame.midX, y: frame.midY)
    }

    var isTextInput: Bool {
        role == "AXTextField" || role == "AXTextArea" || role == "AXSearchField"
            || role == "AXComboBox" || subrole == "AXSearchField"
    }

    var isToggle: Bool {
        toggle != nil || role == "AXCheckBox" || role == "AXSwitch" || role == "AXRadioButton"
    }

    var outlineText: String {
        var line = role.hasPrefix("AX") ? String(role.dropFirst(2)).lowercased() : role.lowercased()
        if !label.isEmpty { line += " \"\(label.prefix(120))\"" }
        if let value, !value.isEmpty, value != label { line += " = \"\(value.prefix(200))\"" }
        if let toggle { line += toggle ? " [on]" : " [off]" }
        if !enabled { line += " disabled" }
        if !actions.isEmpty { line += " (\(actions.joined(separator: ", ")))" }
        return line
    }
}

/// Pure, side-effect-free semantic ranking, spatial twin disambiguation, relocation, and outline diffing.
enum DesktopSemantics {
    enum TwinResolution: Equatable {
        case unique(Int)
        case ambiguous(Int)
    }

    enum Relocation {
        case found(DesktopNode)
        case ambiguous
        case missing
    }

    private static let stopWords: Set<String> = [
        "the", "a", "an", "my", "to", "of", "in", "on", "for", "and", "it", "this", "that",
        "with", "is", "at", "button", "link", "field", "tab", "click", "press", "tap",
    ]

    private static let synonymGroups: [Set<String>] = [
        ["sign", "log", "login", "logout", "signin", "signout"],
        ["delete", "remove", "trash", "discard", "erase", "bin"],
        ["settings", "preferences", "options", "configuration"],
        ["search", "find", "lookup"],
        ["send", "submit"],
        ["new", "create", "add", "compose"],
        ["close", "dismiss"],
        ["edit", "modify", "change", "rename"],
        ["mail", "email", "message", "messages"],
        ["reload", "refresh"],
        ["next", "continue", "proceed", "forward"],
        ["previous", "back"],
        ["ok", "accept", "agree", "allow", "confirm"],
        ["cancel", "decline", "reject", "deny"],
        ["save", "download", "export"],
        ["play", "resume"],
        ["pause", "stop"],
        ["help", "support"],
    ]

    private static let synonymIndex: [String: Set<Int>] = {
        var map: [String: Set<Int>] = [:]
        for (index, group) in synonymGroups.enumerated() {
            for word in group { map[word, default: []].insert(index) }
        }
        return map
    }()

    private static let addressBarLabels: Set<String> = [
        "smart search field", "address and search bar", "search or enter address",
        "search google or enter address", "search with google or enter address",
        "address bar", "search or type a url", "search or type url",
    ]

    private static let dialogRiskTerms: [String] = [
        "permanently", "cannot be undone", "can't be undone", "erase", "delete", "trash",
        "uninstall", "overwrite", "format", "shut down", "restart", "sign out", "log out",
    ]

    static func words(_ text: String) -> [String] {
        text.lowercased().split { !$0.isLetter && !$0.isNumber }.map(String.init)
    }

    private static func contentWords(_ text: String) -> Set<String> {
        Set(words(text)).subtracting(stopWords)
    }

    static func labelScore(_ label: String, query: String) -> Int {
        let trimmedLabel = label.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        let trimmedQuery = query.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        guard !trimmedQuery.isEmpty else { return 0 }
        if trimmedLabel == trimmedQuery { return 100 }
        let queryWords = contentWords(trimmedQuery)
        guard !queryWords.isEmpty else { return 0 }
        var score = 0
        for word in contentWords(trimmedLabel) {
            if queryWords.contains(word) {
                score += 10
            } else if let groups = synonymIndex[word],
                queryWords.contains(where: { !(synonymIndex[$0]?.isDisjoint(with: groups) ?? true) })
            {
                score += 6
            } else if word.count >= 4,
                queryWords.contains(where: {
                    $0.count >= 4 && ($0.hasPrefix(word) || word.hasPrefix($0))
                })
            {
                score += 3
            }
        }
        return score
    }

    /// True when `score` covers enough of `query`'s content words to trust a deterministic match
    /// without invoking Apple Intelligence (prevents 1-word partial matches on multi-word queries).
    static func isConfidentMatch(_ label: String, query: String, score: Int) -> Bool {
        if score >= 100 { return true }
        let queryWords = contentWords(query)
        guard !queryWords.isEmpty else { return false }
        let minimum = queryWords.count <= 2 ? queryWords.count * 6 : max(18, queryWords.count * 6)
        return score >= minimum
    }

    static func rankNodes(
        _ nodes: [DesktopNode], query: String, role: String? = nil, includeDisabled: Bool = false
    ) -> [(index: Int, score: Int)] {
        let needle = query.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        let roleNeedle = role?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        return nodes.enumerated().compactMap { index, node -> (Int, Int)? in
            if !includeDisabled && !node.enabled { return nil }
            if let roleNeedle, !roleNeedle.isEmpty,
                !node.role.lowercased().contains(roleNeedle)
            {
                return nil
            }
            var score = labelScore(node.label, query: query)
            if score == 0, !needle.isEmpty, node.outlineText.lowercased().contains(needle) {
                score = 2
            }
            return score > 0 ? (index, score) : nil
        }.sorted { lhs, rhs in
            if lhs.score != rhs.score { return lhs.score > rhs.score }
            return lhs.index < rhs.index
        }
    }

    /// Disambiguates duplicate sibling controls (e.g. multiple "Add" or "Delete" buttons) using
    /// spatial proximity and column alignment to an anchor row matching `near`.
    static func settleTwin(
        _ nodes: [DesktopNode], picked: Int, near: String?, margin: Double = 8.0
    ) -> TwinResolution {
        guard picked >= 0, picked < nodes.count else { return .ambiguous(0) }
        let target = nodes[picked]
        let twins = nodes.indices.filter {
            nodes[$0].enabled && nodes[$0].role == target.role && nodes[$0].label == target.label
        }
        guard twins.count > 1 else { return .unique(picked) }
        guard let near, !near.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            return .ambiguous(twins.count)
        }
        let anchor = nodes.enumerated().compactMap { index, node -> (Int, Int)? in
            guard node.label != target.label, node.frame != nil else { return nil }
            let score = labelScore(node.label, query: near)
            return score > 0 ? (index, score) : nil
        }.max { lhs, rhs in
            lhs.1 != rhs.1 ? lhs.1 < rhs.1 : lhs.0 > rhs.0
        }
        guard let anchorIndex = anchor?.0, let anchorFrame = nodes[anchorIndex].frame else {
            return .ambiguous(twins.count)
        }
        let scored = twins.compactMap { index -> (index: Int, distance: Double, frame: CGRect)? in
            guard let frame = nodes[index].frame else { return nil }
            return (index, gapDistance(frame, anchorFrame), frame)
        }.sorted { $0.distance < $1.distance }
        guard let best = scored.first else { return .unique(picked) }
        if scored.count > 1 {
            let second = scored[1]
            let onlyInColumn =
                overlapsColumn(best.frame, anchorFrame) && !overlapsColumn(second.frame, anchorFrame)
            if second.distance - best.distance < margin && !onlyInColumn {
                return .ambiguous(twins.count)
            }
        }
        return .unique(best.index)
    }

    /// Finds an element again on a refreshed walk by live AX identity, nearby frame, or unique role+label.
    static func relocate(
        _ target: DesktopNode, in nodes: [DesktopNode], tolerance: Double = 20.0
    ) -> Relocation {
        let matches = nodes.filter { $0.role == target.role && $0.label == target.label }
        guard !matches.isEmpty else { return .missing }
        if let ref = target.element,
            let exact = matches.first(where: { $0.element.map { CFEqual($0, ref) } == true })
        {
            return .found(exact)
        }
        if matches.count == 1 { return .found(matches[0]) }
        guard let oldCenter = target.center else { return .ambiguous }
        let nearest = matches.compactMap { node -> (DesktopNode, Double)? in
            guard let c = node.center else { return nil }
            return (node, Double(hypot(c.x - oldCenter.x, c.y - oldCenter.y)))
        }.min { $0.1 < $1.1 }
        if let nearest, nearest.1 <= tolerance { return .found(nearest.0) }
        return .ambiguous
    }

    static func selectField(_ nodes: [DesktopNode], query: String) -> Int? {
        let fields = nodes.enumerated().filter { $0.element.enabled && $0.element.isTextInput }
        guard !fields.isEmpty else { return nil }
        let best = fields.map { index, node -> (Int, Int) in
            let score = labelScore(node.label, query: query)
            let isAddressBar = addressBarLabels.contains(node.label.lowercased())
            let adjusted = score > 0 ? score : (isAddressBar ? -1 : 0)
            return (index, adjusted)
        }.max { lhs, rhs in
            lhs.1 != rhs.1 ? lhs.1 < rhs.1 : lhs.0 > rhs.0
        }
        return best?.0 ?? fields.first?.offset
    }

    static func formatOutline(_ nodes: [DesktopNode], query: String?) -> String {
        let filter = query?.trimmingCharacters(in: .whitespacesAndNewlines)
        let activeFilter = (filter?.isEmpty == false) ? filter : nil
        return nodes.compactMap { node -> String? in
            let text = node.outlineText
            if let needle = activeFilter,
                labelScore(node.label, query: needle) == 0,
                !text.lowercased().contains(needle.lowercased())
            {
                return nil
            }
            return String(repeating: "  ", count: min(node.depth, 8)) + "[\(node.id)] \(text)"
        }.joined(separator: "\n")
    }

    static func diffOutline(from previous: [String], to nodes: [DesktopNode]) -> String {
        var remaining = previous.reduce(into: [String: Int]()) { $0[$1, default: 0] += 1 }
        var added: [String] = []
        for node in nodes {
            let text = node.outlineText
            if let count = remaining[text], count > 0 {
                remaining[text] = count - 1
            } else {
                added.append("+ [\(node.id)] \(text)")
            }
        }
        let removed = remaining.flatMap { text, count in Array(repeating: "- \(text)", count: count) }
        let lines = added + removed.sorted()
        return lines.isEmpty ? "No change since the previous inspect." : lines.joined(separator: "\n")
    }

    static func isRiskyDialog(_ text: String?) -> Bool {
        guard let lowered = text?.lowercased(), !lowered.isEmpty else { return false }
        return dialogRiskTerms.contains { lowered.contains($0) }
    }

    private static func gapDistance(_ a: CGRect, _ b: CGRect) -> Double {
        let dx = max(0, max(a.minX - b.maxX, b.minX - a.maxX))
        let dy = max(0, max(a.minY - b.maxY, b.minY - a.maxY))
        return hypot(dx, dy) + abs(a.midY - b.midY) / 2.0
    }

    private static func overlapsColumn(_ a: CGRect, _ b: CGRect) -> Bool {
        a.minX < b.maxX && b.minX < a.maxX
    }
}
