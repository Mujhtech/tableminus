// Draws the disk image window's background at 1x and 2x.
//   swift scripts/dmg/background.swift <output-folder>
// The layout must match scripts/dmg/settings.py: a 640×420 window, 128 pt
// icons centred at (170, 196) and (470, 196). Nothing that matters goes
// below y = 350, where Finder may show its path bar.
import AppKit

let size = NSSize(width: 640, height: 420)
let appCenter = NSPoint(x: 170, y: 196)
let applicationsCenter = NSPoint(x: 470, y: 196)

func color(_ hex: UInt32, _ alpha: CGFloat = 1) -> NSColor {
    NSColor(srgbRed: CGFloat((hex >> 16) & 0xFF) / 255, green: CGFloat((hex >> 8) & 0xFF) / 255,
            blue: CGFloat(hex & 0xFF) / 255, alpha: alpha)
}

func centered(_ text: String, font: NSFont, color: NSColor, y: CGFloat, tracking: CGFloat = 0) {
    let style = NSMutableParagraphStyle()
    style.alignment = .center
    let string = NSAttributedString(string: text, attributes: [.font: font, .foregroundColor: color,
                                                              .paragraphStyle: style, .kern: tracking])
    let height = string.size().height
    string.draw(in: NSRect(x: 0, y: y - height / 2, width: size.width, height: height))
}

func draw() {
    // The icon's pale tile, cooler towards the bottom.
    NSGradient(colors: [color(0xF8F9F5), color(0xE7EFEB)])!.draw(in: NSRect(origin: .zero, size: size), angle: 90)
    // Light behind each icon, so they sit on the page.
    for center in [appCenter, applicationsCenter] {
        let glow = NSGradient(colors: [color(0xFFFFFF, 0.9), color(0xFFFFFF, 0)])!
        glow.draw(fromCenter: center, radius: 0, toCenter: center, radius: 110, options: [])
    }

    centered("TABLEMINUS", font: .systemFont(ofSize: 11, weight: .semibold), color: color(0x107070), y: 42, tracking: 2.4)
    centered("Drag to Applications to install", font: .systemFont(ofSize: 22, weight: .semibold),
             color: color(0x0A3F4C), y: 72)

    // A dotted arc in the icon's mint, from TableMinus to Applications.
    let start = NSPoint(x: appCenter.x + 84, y: appCenter.y - 6)
    let end = NSPoint(x: applicationsCenter.x - 88, y: applicationsCenter.y - 6)
    let control = NSPoint(x: (start.x + end.x) / 2, y: appCenter.y - 44)
    let arc = NSBezierPath()
    arc.move(to: start)
    arc.curve(to: end, controlPoint1: control, controlPoint2: control)
    arc.lineWidth = 2.5
    arc.lineCapStyle = .round
    arc.setLineDash([0.5, 7], count: 2, phase: 0)
    color(0x1F9E8A).setStroke()
    arc.stroke()

    // The arrowhead, along the curve's last direction.
    let angle = atan2(end.y - control.y, end.x - control.x)
    let head = NSBezierPath()
    for side in [-1.0, 1.0] {
        let wing = angle + .pi - side * 0.5
        head.move(to: end)
        head.line(to: NSPoint(x: end.x + 11 * cos(wing), y: end.y + 11 * sin(wing)))
    }
    head.lineWidth = 2.5
    head.lineCapStyle = .round
    head.lineJoinStyle = .round
    head.stroke()

    centered("A database client for the keyboard.", font: .systemFont(ofSize: 12), color: color(0x667A76), y: 334)
}

func render(scale: CGFloat, to url: URL) throws {
    guard let rep = NSBitmapImageRep(bitmapDataPlanes: nil, pixelsWide: Int(size.width * scale),
                                     pixelsHigh: Int(size.height * scale), bitsPerSample: 8, samplesPerPixel: 4,
                                     hasAlpha: true, isPlanar: false, colorSpaceName: .deviceRGB,
                                     bytesPerRow: 0, bitsPerPixel: 0) else { throw CocoaError(.fileWriteUnknown) }
    rep.size = size
    NSGraphicsContext.saveGraphicsState()
    let context = NSGraphicsContext(bitmapImageRep: rep)!
    // Top-left origin, so points match Finder's icon positions.
    context.cgContext.translateBy(x: 0, y: size.height)
    context.cgContext.scaleBy(x: 1, y: -1)
    NSGraphicsContext.current = NSGraphicsContext(cgContext: context.cgContext, flipped: true)
    draw()
    NSGraphicsContext.restoreGraphicsState()
    try rep.representation(using: .png, properties: [:])!.write(to: url)
}

let output = URL(fileURLWithPath: CommandLine.arguments.dropFirst().first ?? ".")
try render(scale: 1, to: output.appendingPathComponent("background.png"))
try render(scale: 2, to: output.appendingPathComponent("background@2x.png"))
