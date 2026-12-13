// Draw the Finder background at both resolutions. The two draggable items
// and their labels come from Finder. Keep the geometry in sync with settings.py.
import AppKit

let size = NSSize(width: 600, height: 390)
let iconY: CGFloat = 144

func color(_ hex: UInt32, _ alpha: CGFloat = 1) -> NSColor {
    NSColor(srgbRed: CGFloat((hex >> 16) & 0xFF) / 255, green: CGFloat((hex >> 8) & 0xFF) / 255,
            blue: CGFloat(hex & 0xFF) / 255, alpha: alpha)
}

func drawSky() {
    let sky = NSGradient(colors: [color(0xFAFBF7), color(0xF4FAF8), color(0xA6E2EC)])!
    sky.draw(in: NSRect(origin: .zero, size: size), angle: 90)

    // The sun is at (192, 43) in the 300 × 80 pixel illustration.
    let sun = NSPoint(x: 384, y: 316)
    for (radius, tint, opacity) in [(152, 0xFFF1DB, 1), (85, 0xFFE1B0, 0.94)] as [(CGFloat, UInt32, CGFloat)] {
        let glow = NSGradient(colors: [color(tint, opacity), color(tint, 0)])!
        glow.draw(fromCenter: sun, radius: 0, toCenter: sun, radius: radius, options: [])
    }
}

/// Five rows of small cells resolve into a solid arrowhead.
func drawArrow() {
    let pitch: CGFloat = 4.5
    let rowStarts = [-8, -11, -9, -12, -7]
    for row in -5...5 {
        let shaft = abs(row) <= 2
        let start = shaft ? rowStarts[row + 2] : 7
        let end = 12 - abs(row)
        for column in start...end {
            let progress = CGFloat(column + 12) / 24
            let tint = color(0x1ABD94).blended(withFraction: progress, of: color(0x005B68))!
            tint.withAlphaComponent(min(1, progress * 1.6 + 0.22)).setFill()

            let growth = shaft ? min(1, 0.28 + 0.044 * CGFloat(column - start)) : 1
            let side = growth * 3.65
            let x = size.width / 2 + pitch * CGFloat(column)
            let y = iconY + pitch * CGFloat(row)
            let cell = NSRect(x: x - side / 2, y: y - side / 2, width: side, height: side)
            NSBezierPath(roundedRect: cell, xRadius: side * 0.24, yRadius: side * 0.24).fill()
        }
    }
}

func drawInstructions() {
    func drawCentered(_ line: NSAttributedString, at y: CGFloat) {
        let bounds = line.size()
        line.draw(at: NSPoint(x: (size.width - bounds.width) / 2, y: y - bounds.height / 2))
    }

    let instruction = NSMutableAttributedString()
    for (part, bold) in [("Drag ", false), ("TableMinus", true), (" to ", false), ("Applications", true), (" to install.", false)] {
        let font = NSFont.systemFont(ofSize: 17, weight: bold ? .semibold : .regular)
        instruction.append(NSAttributedString(string: part, attributes: [
            .font: font, .foregroundColor: color(bold ? 0x142F34 : 0x49605F)
        ]))
    }
    drawCentered(instruction, at: 36)

    let query = NSMutableAttributedString()
    let font = NSFont.monospacedSystemFont(ofSize: 11.5, weight: .medium)
    let keyword: UInt32 = 0x087469
    let punctuation: UInt32 = 0x526A70
    let tokens: [(String, UInt32)] = [
        ("INSERT INTO ", keyword), ("Applications", 0x36515B), (" VALUES ", keyword),
        ("(", punctuation), ("'TableMinus'", 0xAC522E), (");", punctuation)
    ]
    for (token, ink) in tokens {
        query.append(NSAttributedString(string: token, attributes: [.font: font, .foregroundColor: color(ink)]))
    }
    drawCentered(query, at: 61.5)
}

func render(_ shore: NSImage, scale: CGFloat, to url: URL) throws {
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
    defer { NSGraphicsContext.restoreGraphicsState() }

    drawSky()
    drawInstructions()
    drawArrow()

    // Keep each pixel exactly two points wide on both standard and Retina displays.
    NSGraphicsContext.current?.imageInterpolation = .none
    let strip = NSRect(x: 0, y: size.height - 160, width: size.width, height: 160)
    shore.draw(in: strip, from: .zero, operation: .sourceOver, fraction: 1, respectFlipped: true, hints: nil)
    try rep.representation(using: .png, properties: [:])!.write(to: url)
}

let source = URL(fileURLWithPath: #filePath).deletingLastPathComponent().appendingPathComponent("shoreline.png")
guard let shore = NSImage(contentsOf: source) else { throw CocoaError(.fileReadCorruptFile) }
let output = URL(fileURLWithPath: CommandLine.arguments.dropFirst().first ?? ".")
try render(shore, scale: 1, to: output.appendingPathComponent("background.png"))
try render(shore, scale: 2, to: output.appendingPathComponent("background@2x.png"))
