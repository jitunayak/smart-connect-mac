// Generates macapp/AppIcon.iconset and macapp/AppIcon.icns from the official Smart Connect
// (Windows / Microsoft Store) artwork in macapp/AppIconSource.png, masked into the standard
// macOS rounded-square app-icon shape with transparent margins and a subtle drop shadow.
// Run from the repository root: swift macapp/make-icon.swift
import AppKit
import Foundation

let sourceURL = URL(fileURLWithPath: "macapp/AppIconSource.png")
guard let source = NSImage(contentsOf: sourceURL), source.size.width > 0, source.size.height > 0 else {
    FileHandle.standardError.write(Data("failed to load \(sourceURL.path)\n".utf8))
    exit(1)
}

let outDir = URL(fileURLWithPath: "macapp/AppIcon.iconset", isDirectory: true)
try? FileManager.default.removeItem(at: outDir)
try FileManager.default.createDirectory(at: outDir, withIntermediateDirectories: true)

func render(_ px: Int) -> Data? {
    let size = CGFloat(px)
    guard let rep = NSBitmapImageRep(
        bitmapDataPlanes: nil,
        pixelsWide: px,
        pixelsHigh: px,
        bitsPerSample: 8,
        samplesPerPixel: 4,
        hasAlpha: true,
        isPlanar: false,
        colorSpaceName: .deviceRGB,
        bytesPerRow: 0,
        bitsPerPixel: 0
    ) else { return nil }
    rep.size = NSSize(width: size, height: size)

    guard let ctx = NSGraphicsContext(bitmapImageRep: rep) else { return nil }
    NSGraphicsContext.saveGraphicsState()
    NSGraphicsContext.current = ctx
    ctx.imageInterpolation = .high

    // Standard macOS icon grid: the rounded tile fills ~82% of the canvas, leaving transparent
    // margin for the shadow (same proportions as Apple's Big Sur+ app icon template).
    let tileSide = size * 0.824
    let tile = NSRect(x: (size - tileSide) / 2, y: (size - tileSide) / 2,
                      width: tileSide, height: tileSide)
    let radius = tileSide * 0.225
    let shape = NSBezierPath(roundedRect: tile, xRadius: radius, yRadius: radius)

    // Soft drop shadow behind the tile.
    let shadow = NSShadow()
    shadow.shadowOffset = NSSize(width: 0, height: -size * 0.012)
    shadow.shadowBlurRadius = size * 0.024
    shadow.shadowColor = NSColor.black.withAlphaComponent(0.30)
    NSGraphicsContext.saveGraphicsState()
    shadow.set()
    NSColor(calibratedRed: 0.086, green: 0.110, blue: 0.153, alpha: 1).setFill()
    shape.fill()
    NSGraphicsContext.restoreGraphicsState()

    // The official artwork is a full-bleed square; clip it to the macOS tile shape.
    NSGraphicsContext.saveGraphicsState()
    shape.addClip()
    let sourceSize = source.size
    let scale = max(tile.width / sourceSize.width, tile.height / sourceSize.height)
    let drawSize = NSSize(width: sourceSize.width * scale, height: sourceSize.height * scale)
    let drawRect = NSRect(x: tile.midX - drawSize.width / 2,
                          y: tile.midY - drawSize.height / 2,
                          width: drawSize.width, height: drawSize.height)
    source.draw(in: drawRect, from: .zero, operation: .sourceOver, fraction: 1)
    NSGraphicsContext.restoreGraphicsState()

    // Hairline edge highlight so the dark tile reads clearly on dark backgrounds.
    let stroke = NSBezierPath(roundedRect: tile.insetBy(dx: max(0.5, size * 0.002),
                                                        dy: max(0.5, size * 0.002)),
                              xRadius: radius, yRadius: radius)
    NSColor.white.withAlphaComponent(0.12).setStroke()
    stroke.lineWidth = max(0.5, size * 0.003)
    stroke.stroke()

    NSGraphicsContext.restoreGraphicsState()
    return rep.representation(using: .png, properties: [:])
}

let variants: [(String, Int)] = [
    ("icon_16x16.png", 16), ("icon_16x16@2x.png", 32),
    ("icon_32x32.png", 32), ("icon_32x32@2x.png", 64),
    ("icon_128x128.png", 128), ("icon_128x128@2x.png", 256),
    ("icon_256x256.png", 256), ("icon_256x256@2x.png", 512),
    ("icon_512x512.png", 512), ("icon_512x512@2x.png", 1024),
]

for (name, px) in variants {
    guard let data = render(px) else {
        FileHandle.standardError.write(Data("failed to render \(name)\n".utf8))
        exit(1)
    }
    try data.write(to: outDir.appendingPathComponent(name))
}
print("wrote \(outDir.path)")

let icnsURL = URL(fileURLWithPath: "macapp/AppIcon.icns")
let task = Process()
task.executableURL = URL(fileURLWithPath: "/usr/bin/iconutil")
task.arguments = ["-c", "icns", outDir.path, "-o", icnsURL.path]
try task.run()
task.waitUntilExit()
guard task.terminationStatus == 0 else {
    FileHandle.standardError.write(Data("iconutil failed with status \(task.terminationStatus)\n".utf8))
    exit(task.terminationStatus)
}
print("wrote \(icnsURL.path)")

// Menu-bar status item: a monochrome template of the same interlocking-link mark. The bright
// strokes of the official artwork become an alpha mask on a transparent canvas, so macOS tints
// it black in a light menu bar and white in a dark one (no tile background at 18 pt).
guard let sourceRep = NSBitmapImageRep(data: try Data(contentsOf: sourceURL)),
      let sourceCG = sourceRep.cgImage else {
    FileHandle.standardError.write(Data("failed to read pixel data from \(sourceURL.path)\n".utf8))
    exit(1)
}
let sw = sourceCG.width, sh = sourceCG.height
var sourceRGBA = [UInt8](repeating: 0, count: sw * sh * 4)
let sourceColorSpace = CGColorSpaceCreateDeviceRGB()
let sourceContext = CGContext(data: &sourceRGBA, width: sw, height: sh, bitsPerComponent: 8,
                              bytesPerRow: sw * 4, space: sourceColorSpace,
                              bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue)!
sourceContext.draw(sourceCG, in: CGRect(x: 0, y: 0, width: sw, height: sh))

// The background is flat dark navy; bright logo strokes separate cleanly into coverage alpha.
var mask = [UInt8](repeating: 0, count: sw * sh)
var minX = sw, minY = sh, maxX = -1, maxY = -1
for y in 0..<sh {
    for x in 0..<sw {
        let i = (y * sw + x) * 4
        let brightest = max(sourceRGBA[i], max(sourceRGBA[i + 1], sourceRGBA[i + 2]))
        let coverage = max(0.0, min(1.0, (Double(brightest) - 45.0) / 70.0))
        let value = UInt8((coverage * 255.0).rounded())
        mask[y * sw + x] = value
        if value > 8 {
            minX = min(minX, x); maxX = max(maxX, x)
            minY = min(minY, y); maxY = max(maxY, y)
        }
    }
}
let maskProvider = CGDataProvider(data: Data(mask) as CFData)!
let maskImage = CGImage(width: sw, height: sh, bitsPerComponent: 8, bitsPerPixel: 8, bytesPerRow: sw,
                        space: CGColorSpaceCreateDeviceGray(), bitmapInfo: CGBitmapInfo(rawValue: 0),
                        provider: maskProvider, decode: nil, shouldInterpolate: true,
                        intent: .defaultIntent)!
let cropW = maxX - minX + 1, cropH = maxY - minY + 1
let cropped = maskImage.cropping(to: CGRect(x: minX, y: minY, width: cropW, height: cropH))!

func renderMenuBarIcon(px: Int) -> Data {
    let side = CGFloat(px)
    let glyphH = side * 17.0 / 18.0
    let glyphW = glyphH * CGFloat(cropW) / CGFloat(cropH)
    let drawRect = CGRect(x: (side - glyphW) / 2, y: (side - glyphH) / 2, width: glyphW, height: glyphH)
    var gray = [UInt8](repeating: 0, count: px * px)
    let grayContext = CGContext(data: &gray, width: px, height: px, bitsPerComponent: 8, bytesPerRow: px,
                                space: CGColorSpaceCreateDeviceGray(),
                                bitmapInfo: CGBitmapInfo(rawValue: 0))!
    grayContext.interpolationQuality = .high
    grayContext.draw(cropped, in: drawRect)
    var rgba = [UInt8](repeating: 0, count: px * px * 4)
    for i in 0..<(px * px) {
        let alpha = gray[i]
        rgba[i * 4] = alpha
        rgba[i * 4 + 1] = alpha
        rgba[i * 4 + 2] = alpha
        rgba[i * 4 + 3] = alpha
    }
    let provider = CGDataProvider(data: Data(rgba) as CFData)!
    let image = CGImage(width: px, height: px, bitsPerComponent: 8, bitsPerPixel: 32, bytesPerRow: px * 4,
                        space: sourceColorSpace,
                        bitmapInfo: CGBitmapInfo(rawValue: CGImageAlphaInfo.premultipliedLast.rawValue),
                        provider: provider, decode: nil, shouldInterpolate: true,
                        intent: .defaultIntent)!
    return NSBitmapImageRep(cgImage: image).representation(using: .png, properties: [:])!
}

for (name, px) in [("MenuBarIcon.png", 18), ("MenuBarIcon@2x.png", 36)] {
    let url = URL(fileURLWithPath: "macapp/\(name)")
    try renderMenuBarIcon(px: px).write(to: url)
    print("wrote \(url.path)")
}
