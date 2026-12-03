// Draws the app icon: a table on a blue tile, with a minus badge.
// Usage: swift scripts/make-icon.swift out.png   (1024 × 1024)
import AppKit

let size: CGFloat = 1024
let out = CommandLine.arguments.count > 1 ? CommandLine.arguments[1] : "icon-1024.png"

let rep = NSBitmapImageRep(
    bitmapDataPlanes: nil, pixelsWide: Int(size), pixelsHigh: Int(size), bitsPerSample: 8,
    samplesPerPixel: 4, hasAlpha: true, isPlanar: false, colorSpaceName: .deviceRGB,
    bytesPerRow: 0, bitsPerPixel: 0)!
NSGraphicsContext.saveGraphicsState()
NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: rep)

// The tile, inset as macOS icons are (824 of 1024), with a soft shadow.
let tile = NSRect(x: 100, y: 100, width: 824, height: 824)
let tilePath = NSBezierPath(roundedRect: tile, xRadius: 185, yRadius: 185)
let shadow = NSShadow()
shadow.shadowColor = NSColor.black.withAlphaComponent(0.28)
shadow.shadowBlurRadius = 28
shadow.shadowOffset = NSSize(width: 0, height: -12)
NSGraphicsContext.saveGraphicsState()
shadow.set()
NSColor(srgbRed: 0.16, green: 0.42, blue: 0.95, alpha: 1).setFill()
tilePath.fill()
NSGraphicsContext.restoreGraphicsState()
NSGradient(colors: [
    NSColor(srgbRed: 0.27, green: 0.60, blue: 1.00, alpha: 1),
    NSColor(srgbRed: 0.10, green: 0.30, blue: 0.85, alpha: 1),
])!.draw(in: tilePath, angle: -90)

// The table: a white card with a header band and row lines.
let card = NSRect(x: 230, y: 270, width: 564, height: 470)
let cardPath = NSBezierPath(roundedRect: card, xRadius: 46, yRadius: 46)
NSColor.white.withAlphaComponent(0.96).setFill()
cardPath.fill()
NSGraphicsContext.saveGraphicsState()
cardPath.addClip()
NSColor(srgbRed: 0.83, green: 0.90, blue: 1.0, alpha: 1).setFill()
NSRect(x: card.minX, y: card.maxY - 118, width: card.width, height: 118).fill()
NSGraphicsContext.restoreGraphicsState()
NSColor(srgbRed: 0.10, green: 0.30, blue: 0.85, alpha: 0.35).setFill()
for row in 1...3 {
    let y = card.maxY - 118 - CGFloat(row) * 88
    NSRect(x: card.minX + 36, y: y, width: card.width - 72, height: 10).fill()
}
NSRect(x: card.minX + 200, y: card.minY + 36, width: 10, height: card.height - 72 - 118 + 36).fill()

// The minus badge.
let badge = NSRect(x: 640, y: 170, width: 250, height: 250)
NSGraphicsContext.saveGraphicsState()
shadow.shadowBlurRadius = 18
shadow.set()
NSColor(srgbRed: 1.0, green: 0.52, blue: 0.20, alpha: 1).setFill()
NSBezierPath(ovalIn: badge).fill()
NSGraphicsContext.restoreGraphicsState()
NSColor.white.setFill()
NSBezierPath(roundedRect: NSRect(x: badge.minX + 58, y: badge.midY - 20, width: badge.width - 116, height: 40),
             xRadius: 20, yRadius: 20).fill()

NSGraphicsContext.restoreGraphicsState()
try! rep.representation(using: .png, properties: [:])!.write(to: URL(fileURLWithPath: out))
print("wrote \(out)")
