// Build-host tool shared with iOS. Source icons stay untouched in the checkout.
import AppKit
import SwiftUI

let args = CommandLine.arguments
guard args.count == 4 else { fatalError("Expected icon directory, output directory and branch") }
let source = URL(fileURLWithPath: args[1])
let output = URL(fileURLWithPath: args[2])
let branch = args[3]
guard ["dev", "nightly", "main"].contains(branch) else { fatalError("Unknown release branch") }
let label = branch == "main" ? "" : branch.uppercased()
let rgb = label == "DEV" ? 0xDCAD52 : 0x9972DC
let ink = NSColor(
  srgbRed: CGFloat(rgb >> 16) / 255, green: CGFloat((rgb >> 8) & 255) / 255,
  blue: CGFloat(rgb & 255) / 255, alpha: 1)
let fm = FileManager.default
try fm.createDirectory(at: output, withIntermediateDirectories: true)

func overlay() throws -> Data {
  let image = NSBitmapImageRep(
    bitmapDataPlanes: nil, pixelsWide: 1024, pixelsHigh: 1024,
    bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true, isPlanar: false,
    colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0)!
  NSGraphicsContext.saveGraphicsState()
  defer { NSGraphicsContext.restoreGraphicsState() }
  NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: image)
  let context = NSGraphicsContext.current!.cgContext
  context.setFillColor(ink.cgColor)
  // The system mask cuts the outer edge, so the ring runs off the canvas and only its
  // inner edge is drawn: 30 wide, concentric with the mask's measured 236 continuous corner.
  let canvas = CGRect(x: 0, y: 0, width: 1024, height: 1024)
  context.addRect(canvas)
  context.addPath(
    RoundedRectangle(cornerRadius: 206, style: .continuous)
      .path(in: canvas.insetBy(dx: 30, dy: 30)).cgPath)
  context.fillPath(using: .evenOdd)
  context.move(to: CGPoint(x: 594, y: 1024))
  context.addLine(to: CGPoint(x: 1024, y: 594))
  context.addLine(to: CGPoint(x: 1024, y: 1024))
  context.fillPath()
  let line = CTLineCreateWithAttributedString(
    NSAttributedString(
      string: label,
      attributes: [
        .font: NSFont.systemFont(ofSize: label == "NIGHTLY" ? 56 : 80, weight: .heavy),
        .foregroundColor: label == "DEV" ? NSColor(white: 0.08, alpha: 1) : NSColor.white,
        .kern: 4,
      ]))
  // Centre the ink, not the line box, on the earmark.
  let bounds = CTLineGetBoundsWithOptions(line, .useGlyphPathBounds)
  context.translateBy(x: 881, y: 881)
  context.rotate(by: -.pi / 4)
  context.textPosition = CGPoint(x: -bounds.midX, y: -bounds.midY)
  CTLineDraw(line, context)
  return image.representation(using: .png, properties: [:])!
}

let mark = label.isEmpty ? nil : try overlay()
let icons = try fm.contentsOfDirectory(at: source, includingPropertiesForKeys: nil)
  .filter { $0.pathExtension == "icon" && $0.lastPathComponent.hasPrefix("AppIcon") }
guard icons.contains(where: { $0.lastPathComponent == "AppIcon.icon" }) else {
  fatalError("Missing primary icon")
}
for icon in icons {
  let target = output.appendingPathComponent(icon.lastPathComponent)
  if fm.fileExists(atPath: target.path) { try fm.removeItem(at: target) }
  try fm.copyItem(at: icon, to: target)
  guard let mark else { continue }
  try mark.write(to: target.appendingPathComponent("Assets/ReleaseMark.png"))
  let manifest = target.appendingPathComponent("icon.json")
  var spec = try JSONSerialization.jsonObject(with: Data(contentsOf: manifest)) as! [String: Any]
  var groups = spec["groups"] as! [[String: Any]]
  // The first group is the topmost; the mark casts no shadow on the artwork.
  groups.insert(
    [
      "layers": [["name": "Release mark", "glass": false, "image-name": "ReleaseMark.png"]],
      "lighting": "combined", "shadow": ["kind": "none", "opacity": 0],
      "translucency": ["enabled": false, "value": 0],
    ], at: 0)
  spec["groups"] = groups
  try JSONSerialization.data(withJSONObject: spec, options: [.sortedKeys]).write(to: manifest)
}
let appearance: [String: Any] = label.isEmpty ? [:] : ["label": label, "rgb": rgb]
try PropertyListSerialization.data(fromPropertyList: appearance, format: .xml, options: 0)
  .write(to: output.appendingPathComponent("ChannelAppearance.plist"), options: .atomic)
