# Monochrome menu-bar app icon

## What

- The macOS menu-bar status item now shows the real Smart Connect mark (the interlocking links
  from `AppIconSource.png`) instead of the generic iPhone SF Symbol.
- The mark is a monochrome template glyph, not the colourful app tile: transparent background with
  only the link strokes as alpha, tinted black in a light menu bar and white in a dark one.
- It is bundled at 18 pt and @2x (`MenuBarIcon.png`, `MenuBarIcon@2x.png`) and set `isTemplate = true`.
  Both representations are added explicitly to one 18 pt `NSImage`, and the `MenuBarExtra` label is
  rendered with a 2× display scale so Retina menu bars use the 36 px glyph instead of upscaling the
  18 px bitmap (which looked pixelated).
- Connected state uses full opacity; disconnected dims to 55%, replacing the old slash symbol
  without adding a second glyph.

## How

- `macapp/make-icon.swift` derives the menu-bar assets from `AppIconSource.png`: bright logo strokes
  are converted to coverage alpha, cropped to the mark, fitted to 17/18 of an 18 pt canvas and
  centred, then rendered to 18 px and 36 px RGBA PNGs.
- `macapp/build.sh` copies both PNGs into `SmartConnect.app/Contents/Resources/`.
- `macapp/SmartConnectApp.swift`: `Paths.menuBarIcon` builds one 18 pt `NSImage` from both
  `MenuBarIcon.png` (18 px, 1×) and `MenuBarIcon@2x.png` (36 px, 2×) reps and sets
  `isTemplate = true`; the `MenuBarExtra` label uses `Image(nsImage:)` with template rendering and
  `.environment(\.displayScale, 2.0)` so SwiftUI does not snapshot the label at 1×.

## Why

- A custom app icon in the macOS menu bar should follow platform convention: monochrome template
  artwork with no background tile, automatically matching the menu bar appearance. The full app
  icon tile would look like a pasted icon at 18 pt and lose contrast in dark mode.
- The two interlocking links remain recognisable at small sizes and match the Dock/app icon.
- Keeping the artwork derived from the source PNG in `make-icon.swift` makes the menu-bar glyph
  reproducible when the app icon changes.
