// Build-host tool shared with iOS. Source icons stay untouched in the checkout.
import AppKit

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
  let ring = NSBezierPath(
    roundedRect: NSRect(x: 22, y: 22, width: 980, height: 980),
    xRadius: 211, yRadius: 211)
  ink.setStroke()
  ring.lineWidth = 15
  ring.stroke()
  let fold = NSBezierPath()
  fold.move(to: NSPoint(x: 542, y: 1024))
  fold.line(to: NSPoint(x: 1024, y: 542))
  fold.line(to: NSPoint(x: 1024, y: 1024))
  fold.close()
  ink.setFill()
  fold.fill()
  let attributes: [NSAttributedString.Key: Any] = [
    .font: NSFont.systemFont(ofSize: label == "NIGHTLY" ? 58 : 76, weight: .bold),
    .foregroundColor: label == "DEV" ? NSColor.black : NSColor.white,
  ]
  let text = NSAttributedString(string: label, attributes: attributes)
  let transform = NSAffineTransform()
  transform.translateX(by: 840, yBy: 840)
  transform.rotate(byDegrees: -45)
  transform.concat()
  text.draw(at: NSPoint(x: -text.size().width / 2, y: -text.size().height / 2))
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
  groups.append([
    "layers": [["name": "Release mark", "glass": false, "image-name": "ReleaseMark.png"]],
    "lighting": "combined", "translucency": ["enabled": false, "value": 0],
  ])
  spec["groups"] = groups
  try JSONSerialization.data(withJSONObject: spec, options: [.sortedKeys]).write(to: manifest)
}
let appearance: [String: Any] = label.isEmpty ? [:] : ["label": label, "rgb": rgb]
try PropertyListSerialization.data(fromPropertyList: appearance, format: .xml, options: 0)
  .write(to: output.appendingPathComponent("ChannelAppearance.plist"), options: .atomic)
