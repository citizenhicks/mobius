import AppKit
import CoreGraphics
import CoreML
import CryptoKit
import Foundation
import Vision

#if canImport(FoundationModels)
    import FoundationModels
#endif

/// Bounded local grounding engine combining deterministic AX ranking, Apple `Vision` OCR, and
/// Apple Intelligence (`SystemLanguageModel`) with shuffled-order consistency verification.
/// Never loads external weights or keeps a permanent model session in memory.
@MainActor
final class DesktopLocalGrounder {
    enum GroundedMatch {
        case ax(DesktopNode, source: String)
        case point(CGPoint, label: String, source: String)
    }

    struct OCRBox: Sendable {
        let text: String
        /// Pixel rectangle in top-left image coordinates.
        let rect: CGRect
    }

    private struct CacheEntry {
        let key: String
        let point: CGPoint
        let label: String
        let source: String
    }

    private static let maxCacheEntries = 16
    private static let maxModelCandidates = 32
    private var cache: [CacheEntry] = []

    func clearCache() {
        cache.removeAll()
    }

    /// Grounding cascade:
    /// 1) Deterministic AX match + twin disambiguation (<5 ms, 0 model calls)
    /// 2) Apple Intelligence AX disambiguation with shuffle consistency (macOS 26+)
    /// 3) Apple Vision OCR + Apple Intelligence box picking (macOS 26+)
    /// 4) Set-of-Mark multimodal box picking via `FoundationModels` (macOS 27+)
    func locate(
        query: String,
        role: String? = nil,
        near: String? = nil,
        nodes: [DesktopNode],
        allowVisual: Bool,
        capture: (() async throws -> (image: CGImage, png: Data, frame: CGRect))?
    ) async -> GroundedMatch? {
        let ranked = DesktopSemantics.rankNodes(nodes, query: query, role: role)
        if let first = ranked.first {
            let confident = DesktopSemantics.isConfidentMatch(
                nodes[first.index].label, query: query, score: first.score)
            let clearLead = confident
                && (ranked.count == 1 || first.score >= 100 || first.score > ranked[1].score)
            if clearLead,
                case .unique(let resolved) = DesktopSemantics.settleTwin(
                    nodes, picked: first.index, near: near)
            {
                return .ax(nodes[resolved], source: "ax_rule")
            }
        }

        // Stage 2: Apple Intelligence AX disambiguation (only when AX has enabled controls).
        let candidateIndices = Self.shortlistIndices(nodes: nodes, ranked: ranked, role: role)
        if !candidateIndices.isEmpty,
            let chosen = await pickWithShuffleCheck(
                query: near.map { "\(query) (near \($0))" } ?? query,
                candidates: candidateIndices.map { index in
                    let n = nodes[index]
                    return "\(n.role.replacingOccurrences(of: "AX", with: "")) \"\(n.label)\""
                })
        {
            let nodeIndex = candidateIndices[chosen]
            if case .unique(let resolved) = DesktopSemantics.settleTwin(
                nodes, picked: nodeIndex, near: near)
            {
                return .ax(nodes[resolved], source: "apple_intelligence_ax")
            }
        }

        // Stage 3 & 4: Visual grounding via Vision OCR + Apple Intelligence (opt-in / fallback).
        guard allowVisual, let capture, let shot = try? await capture() else { return nil }
        return await locateVisual(
            query: query, near: near, nodes: nodes, image: shot.image, png: shot.png,
            displayFrame: shot.frame)
    }

    /// Runs Vision OCR + Apple Intelligence + macOS 27 Set-of-Mark on a captured `CGImage`.
    func locateVisual(
        query: String,
        near: String?,
        nodes: [DesktopNode],
        image: CGImage,
        png: Data,
        displayFrame: CGRect
    ) async -> GroundedMatch? {
        let cacheKey = Self.cacheKey(imageBytes: png, query: query, near: near)
        if let cached = cache.first(where: { $0.key == cacheKey }) {
            return .point(cached.point, label: cached.label, source: "\(cached.source)_cached")
        }

        let imageSize = CGSize(width: image.width, height: image.height)
        // Fast low-memory OCR first (~12-40ms, ~32MB RSS); escalate to CPU-pinned accurate OCR
        // (~70-160ms, 0 GPU, avoids macOS 27's 26s ANE cold-compile stall) only if fast has no confident hit.
        let fastBoxes = await Self.recognizeText(in: image, level: .fast)
        if let fastHit = Self.pickDeterministicOCRBox(
            query: query, boxes: fastBoxes, imageSize: imageSize, displayFrame: displayFrame)
        {
            remember(key: cacheKey, point: fastHit.point, label: fastHit.label, source: fastHit.source)
            return .point(fastHit.point, label: fastHit.label, source: fastHit.source)
        }
        let accurateBoxes = await Self.recognizeText(in: image, level: .accurate)
        let boxes = accurateBoxes.isEmpty ? fastBoxes : accurateBoxes
        if let ocrMatch = await pickOCRBox(
            query: query, near: near, boxes: boxes, imageSize: imageSize, displayFrame: displayFrame)
        {
            remember(key: cacheKey, point: ocrMatch.point, label: ocrMatch.label, source: ocrMatch.source)
            return .point(ocrMatch.point, label: ocrMatch.label, source: ocrMatch.source)
        }

        #if canImport(FoundationModels) && compiler(>=6.4)
            if #available(macOS 27.0, *),
                let somMatch = await locateSetOfMark(
                    query: query, near: near, nodes: nodes, image: image, displayFrame: displayFrame)
            {
                remember(
                    key: cacheKey, point: somMatch.point, label: somMatch.label,
                    source: "apple_intelligence_som")
                return .point(somMatch.point, label: somMatch.label, source: "apple_intelligence_som")
            }
        #endif
        return nil
    }

    private static func scoreOCRBoxes(query: String, boxes: [OCRBox]) -> [(Int, Int)] {
        boxes.enumerated().compactMap { index, box -> (Int, Int)? in
            let score = DesktopSemantics.labelScore(box.text, query: query)
            return score > 0 ? (index, score) : nil
        }.sorted { $0.1 != $1.1 ? $0.1 > $1.1 : $0.0 < $1.0 }
    }

    private static func pickDeterministicOCRBox(
        query: String,
        boxes: [OCRBox],
        imageSize: CGSize,
        displayFrame: CGRect
    ) -> (point: CGPoint, label: String, source: String)? {
        guard !boxes.isEmpty else { return nil }
        let scored = scoreOCRBoxes(query: query, boxes: boxes)
        guard let best = scored.first else { return nil }
        let box = boxes[best.0]
        let confident = DesktopSemantics.isConfidentMatch(box.text, query: query, score: best.1)
        guard confident && (scored.count == 1 || best.1 >= 100 || best.1 > scored[1].1) else {
            return nil
        }
        let pt = mapToDisplay(box.rect.centerPoint, imageSize: imageSize, displayFrame: displayFrame)
        return (pt, box.text, "vision_ocr")
    }

    private func pickOCRBox(
        query: String,
        near: String?,
        boxes: [OCRBox],
        imageSize: CGSize,
        displayFrame: CGRect
    ) async -> (point: CGPoint, label: String, source: String)? {
        guard !boxes.isEmpty else { return nil }
        if let exact = Self.pickDeterministicOCRBox(
            query: query, boxes: boxes, imageSize: imageSize, displayFrame: displayFrame)
        {
            return exact
        }
        let scored = Self.scoreOCRBoxes(query: query, boxes: boxes)
        // Keep all readable boxes when the query is paraphrased (few lexical overlaps) so
        // Apple Intelligence sees the true target alongside partial-word distractors.
        var shortlistIndices = scored.map(\.0)
        for index in boxes.indices where shortlistIndices.count < Self.maxModelCandidates {
            if !shortlistIndices.contains(index) { shortlistIndices.append(index) }
        }
        let shortlist = Array(shortlistIndices.prefix(Self.maxModelCandidates))
        let promptQuery = near.map { "\(query) (near \($0))" } ?? query
        guard let picked = await pickWithShuffleCheck(
            query: promptQuery,
            candidates: shortlist.map { "\"\(boxes[$0].text)\"" })
        else { return nil }
        let box = boxes[shortlist[picked]]
        let pt = Self.mapToDisplay(box.rect.centerPoint, imageSize: imageSize, displayFrame: displayFrame)
        return (pt, box.text, "apple_intelligence_ocr")
    }

    private func remember(key: String, point: CGPoint, label: String, source: String) {
        cache.removeAll { $0.key == key }
        cache.append(CacheEntry(key: key, point: point, label: label, source: source))
        if cache.count > Self.maxCacheEntries { cache.removeFirst(cache.count - Self.maxCacheEntries) }
    }

    private static func shortlistIndices(
        nodes: [DesktopNode], ranked: [(index: Int, score: Int)], role: String?
    ) -> [Int] {
        var indices = ranked.prefix(maxModelCandidates).map(\.index)
        if indices.isEmpty {
            let roleNeedle = role?.lowercased()
            indices = nodes.enumerated().compactMap { index, node in
                guard node.enabled, !node.label.isEmpty else { return nil }
                if let roleNeedle, !node.role.lowercased().contains(roleNeedle) { return nil }
                return index
            }.prefix(maxModelCandidates).map { $0 }
        }
        return indices
    }

    /// Runs Apple Vision OCR off the main actor, returning pixel boxes in top-left coordinates.
    /// Accurate mode pins to CPU compute to avoid multi-second ANE shader compilation stalls.
    nonisolated static func recognizeText(
        in image: CGImage, level: VNRequestTextRecognitionLevel = .fast
    ) async -> [OCRBox] {
        await Task.detached(priority: .userInitiated) {
            let cpu = MLComputeDevice.allComputeDevices.first(where: {
                if case .cpu = $0 { return true }
                return false
            })
            let request = VNRecognizeTextRequest()
            request.recognitionLevel = level
            request.usesLanguageCorrection = true
            if level == .accurate, let cpu {
                request.setComputeDevice(cpu, for: .main)
            }
            let handler = VNImageRequestHandler(cgImage: image, options: [:])
            if (try? handler.perform([request])) == nil {
                guard level != .accurate, let cpu else { return [] }
                request.setComputeDevice(cpu, for: .main)
                guard (try? handler.perform([request])) != nil else { return [] }
            }
            guard let observations = request.results else { return [] }
            let width = Double(image.width), height = Double(image.height)
            return observations.compactMap { observation -> OCRBox? in
                guard let candidate = observation.topCandidates(1).first,
                    candidate.confidence >= 0.5
                else { return nil }
                let text = candidate.string.trimmingCharacters(in: .whitespacesAndNewlines)
                guard !text.isEmpty else { return nil }
                let words = text.split(whereSeparator: \.isWhitespace)
                if words.count > 1 && words.allSatisfy({ $0.count == 1 }) { return nil }
                let box = observation.boundingBox
                let rect = CGRect(
                    x: box.minX * width,
                    y: (1.0 - box.maxY) * height,
                    width: box.width * width,
                    height: box.height * height)
                return OCRBox(text: text, rect: rect)
            }
        }.value
    }

    /// Deterministic Fisher-Yates shuffle (splitmix64 seeded with FNV-1a over candidate labels).
    static func shuffleOrder(count: Int, seedText: String) -> [Int] {
        var perm = Array(0..<count)
        guard count > 1 else { return perm }
        var state: UInt64 = 0xCBF29CE484222325
        for byte in seedText.utf8 { state = (state ^ UInt64(byte)) &* 0x100000001B3 }
        for index in stride(from: count - 1, through: 1, by: -1) {
            state = state &+ 0x9E3779B97F4A7C15
            var z = state
            z = (z ^ (z >> 30)) &* 0xBF58476D1CE4E5B9
            z = (z ^ (z >> 27)) &* 0x94D049BB133111EB
            let swap = Int((z ^ (z >> 31)) % UInt64(index + 1))
            perm.swapAt(index, swap)
        }
        return perm
    }

    static func mapToDisplay(_ point: CGPoint, imageSize: CGSize, displayFrame: CGRect) -> CGPoint {
        guard imageSize.width > 0, imageSize.height > 0 else { return displayFrame.origin }
        return CGPoint(
            x: displayFrame.minX + point.x * displayFrame.width / imageSize.width,
            y: displayFrame.minY + point.y * displayFrame.height / imageSize.height)
    }

    private static func cacheKey(imageBytes: Data, query: String, near: String?) -> String {
        let digest = SHA256.hash(data: imageBytes).prefix(12).map { String(format: "%02x", $0) }
            .joined()
        return "\(digest)|\(query.lowercased())|\(near?.lowercased() ?? "")"
    }

    // MARK: - Apple Intelligence (`FoundationModels`)

    #if canImport(FoundationModels)
        @Generable
        struct LocalElementChoice {
            @Guide(
                description:
                    "The 1-based item number that directly matches the requested UI target, or nil if none match."
            )
            var id: Int?
        }

        private func pickWithShuffleCheck(query: String, candidates: [String]) async -> Int? {
            guard !candidates.isEmpty, SystemLanguageModel.default.availability == .available
            else { return nil }
            let first = await pickSingle(query: query, candidates: candidates)
            guard let first, first >= 0, first < candidates.count else { return nil }
            if candidates.count == 1 { return first }
            let permutation = Self.shuffleOrder(
                count: candidates.count, seedText: candidates.joined(separator: "\n"))
            let shuffled = permutation.map { candidates[$0] }
            guard let secondShuffled = await pickSingle(query: query, candidates: shuffled),
                secondShuffled >= 0, secondShuffled < permutation.count
            else { return nil }
            return permutation[secondShuffled] == first ? first : nil
        }

        private func pickSingle(query: String, candidates: [String]) async -> Int? {
            let instructions = """
                Select the single numbered UI candidate that directly matches the requested target. \
                Return nil if no candidate clearly matches or if candidates are unrelated or gibberish. Never guess.
                """
            let list = candidates.enumerated().map { "\($0.offset + 1). \($0.element)" }.joined(
                separator: "\n")
            let budget = max(256, SystemLanguageModel.default.contextSize / 2)
            let fitted = await OnDeviceModel.fitted(list, tokens: budget)
            let prompt = "Target: \(query)\nCandidates:\n\(fitted.text)"
            let session = LanguageModelSession(instructions: instructions)
            do {
                let response = try await session.respond(
                    to: prompt,
                    generating: LocalElementChoice.self,
                    options: GenerationOptions(temperature: 0.0))
                guard let id = response.content.id, id >= 1, id <= candidates.count else {
                    return nil
                }
                return id - 1
            } catch {
                // Gracefully absorb `.guardrailViolation` or transient errors so the main LLM handles it.
                return nil
            }
        }

        #if compiler(>=6.4)
            @available(macOS 27.0, *)
            private func locateSetOfMark(
                query: String,
                near: String?,
                nodes: [DesktopNode],
                image: CGImage,
                displayFrame: CGRect
            ) async -> (point: CGPoint, label: String)? {
                guard SystemLanguageModel.default.availability == .available else { return nil }
                let boxes = Self.collectMarkBoxes(
                    nodes: nodes, image: image, displayFrame: displayFrame)
                guard !boxes.isEmpty, let annotated = Self.drawSetOfMark(on: image, boxes: boxes)
                else { return nil }
                let target = near.map { "\(query) (near \($0))" } ?? query
                let session = LanguageModelSession(
                    instructions:
                        "A screenshot has numbered red boxes [1]..[N]. Return the box number for the requested UI control, or nil if unsure."
                )
                do {
                    let response = try await session.respond(
                        generating: LocalElementChoice.self,
                        options: GenerationOptions(temperature: 0.0)
                    ) {
                        Attachment(annotated)
                        "Return the box number (1 to \(boxes.count)) for: \(target)"
                    }
                    guard let id = response.content.id, id >= 1, id <= boxes.count else {
                        return nil
                    }
                    let chosen = boxes[id - 1]
                    let pt = Self.mapToDisplay(
                        chosen.centerPoint,
                        imageSize: CGSize(width: image.width, height: image.height),
                        displayFrame: displayFrame)
                    return (pt, "box[\(id)]")
                } catch {
                    return nil
                }
            }

            private static func collectMarkBoxes(
                nodes: [DesktopNode], image: CGImage, displayFrame: CGRect
            ) -> [CGRect] {
                let sx = Double(image.width) / max(displayFrame.width, 1)
                let sy = Double(image.height) / max(displayFrame.height, 1)
                var boxes: [CGRect] = []
                for node in nodes where node.enabled && boxes.count < 24 {
                    guard let frame = node.frame, frame.width >= 10, frame.height >= 10,
                        frame.width < displayFrame.width * 0.6,
                        frame.height < displayFrame.height * 0.4
                    else { continue }
                    let local = CGRect(
                        x: (frame.minX - displayFrame.minX) * sx,
                        y: (frame.minY - displayFrame.minY) * sy,
                        width: frame.width * sx,
                        height: frame.height * sy)
                    if local.minX >= 0, local.minY >= 0,
                        local.maxX <= Double(image.width), local.maxY <= Double(image.height)
                    {
                        boxes.append(local)
                    }
                }
                return boxes
            }

            private static func drawSetOfMark(on image: CGImage, boxes: [CGRect]) -> CGImage? {
                let width = image.width, height = image.height
                guard let space = CGColorSpace(name: CGColorSpace.sRGB),
                    let ctx = CGContext(
                        data: nil, width: width, height: height, bitsPerComponent: 8,
                        bytesPerRow: 0,
                        space: space, bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue)
                else { return nil }
                ctx.draw(image, in: CGRect(x: 0, y: 0, width: width, height: height))
                ctx.setStrokeColor(red: 0.9, green: 0.15, blue: 0.15, alpha: 0.95)
                ctx.setLineWidth(2)
                for (index, box) in boxes.enumerated() {
                    let flippedY = Double(height) - box.maxY
                    let rect = CGRect(
                        x: box.minX, y: flippedY, width: box.width, height: box.height)
                    ctx.stroke(rect)
                    let badge = CGRect(
                        x: rect.minX, y: min(Double(height) - 16, rect.maxY - 16), width: 22,
                        height: 16)
                    ctx.setFillColor(red: 0.9, green: 0.15, blue: 0.15, alpha: 0.92)
                    ctx.fill(badge)
                    let label = "\(index + 1)" as NSString
                    let attrs: [NSAttributedString.Key: Any] = [
                        .font: NSFont.boldSystemFont(ofSize: 11),
                        .foregroundColor: NSColor.white,
                    ]
                    NSGraphicsContext.saveGraphicsState()
                    NSGraphicsContext.current = NSGraphicsContext(cgContext: ctx, flipped: false)
                    label.draw(
                        at: NSPoint(x: badge.minX + 3, y: badge.minY + 1), withAttributes: attrs)
                    NSGraphicsContext.restoreGraphicsState()
                }
                return ctx.makeImage()
            }
        #endif
    #else
        private func pickWithShuffleCheck(query: String, candidates: [String]) async -> Int? { nil }
    #endif
}

private extension CGRect {
    var centerPoint: CGPoint { CGPoint(x: midX, y: midY) }
}
