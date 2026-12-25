# Phone wallpaper thumbnails

## What

- The phone silhouette in the **Home header**, the menu-bar panel's **device card** and the
  **Phone** pane now shows the phone's real wallpaper inside a rounded phone-screen thumbnail.
- Until the phone has sent its wallpaper (or while the saved file is unavailable) the same spot
  keeps the existing outline phone glyph as a placeholder, tinted blue when connected and grey
  otherwise. The thumbnail switches to the wallpaper as soon as `PhoneStatus.wallpaper` appears.

## How

- `macapp/SmartConnectApp.swift`:
  - `PhoneWallpaper.image(from:)` strips the daemon's `?<md5>` suffix to load the saved file and
    caches the `NSImage` in an `NSCache` keyed by the full `wallpaper` value, so a new wallpaper
    hash reloads while repeated SwiftUI body evaluations stay cheap.
  - `PhoneWallpaperThumbnail` renders the cached image with `scaledToFill()` inside a rounded,
    subtly outlined frame; with no image it scales `PhoneOutlineGlyph` to fit. It is used by
    `HomeHeader`, `MenuContent.deviceCard`, `PhoneView` and the existing `Edge70PhoneView`.

## Why

- The outline glyph was only a stand-in for the phone; showing the real wallpaper makes the
  device header feel like the paired phone while keeping the menu-bar panel compact.
- A cached loader avoids hitting disk on every status tick, and keeping the outline until the
  image is present avoids an empty box during connect or when the phone has not sent wallpaper.
