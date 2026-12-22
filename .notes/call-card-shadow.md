# Floating call card shadow and glass

## What

The floating call card's incoming and ongoing banners use a clear (transparent) edge instead of
an opaque outline, and draw with Liquid Glass on macOS 26+ (ultra-thin material on older macOS).

The floating call card (incoming and ongoing call panel at the top of the screen) no longer has a
hard black outline around its rounded corners.

## How

`macapp/SmartConnectApp.swift`: `CallCardBackground` dropped its SwiftUI
`.shadow(color: .black.opacity(0.18), radius: 10, y: 3)`. The panel keeps `hasShadow = true`, so
macOS draws the single native window shadow around the card's rounded alpha shape.
`CallCardBackground` now applies `.glassEffect(.regular, in:)` on macOS 26+ and keeps the
`.ultraThinMaterial` fallback on macOS 13–15; both use a clear `strokeBorder`, so the green and
secondary outlines are gone.

## Why

The call panel is a transparent, borderless `NSPanel` (`CallPanelController`) hosting SwiftUI.
With `panel.hasShadow = true`, macOS derives the window shadow from the content's alpha mask. The
SwiftUI shadow painted semi-transparent black pixels outside the rounded rectangle inside the
panel bounds; the window server treated those pixels as part of the window shape and rendered a
second, hard black edge/outline around the card. Reproduced with a probe panel over a light
background: both shadows together showed the jagged black outline, while either the panel shadow
alone or the SwiftUI shadow alone rendered cleanly. Keeping only the system panel shadow also
avoids clipping the SwiftUI shadow at the panel's 372×78 frame.
